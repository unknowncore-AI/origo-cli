use crate::{error::ApiError, Host};
use aros_protocol::ErrorInfo;
use axum::{
    body::Body,
    extract::{Request, State},
    http::{HeaderMap, Method, StatusCode},
    response::Response,
};
use std::time::Duration;

#[derive(serde::Deserialize)]
struct SessionProjectMove {
    session_id: String,
    previous_project_id: Option<String>,
    project_id: Option<String>,
}

fn session_project_request(method: &Method, path: &str) -> Option<String> {
    if method != Method::POST {
        return None;
    }
    let path = path
        .strip_prefix("/api/")
        .unwrap_or(path.trim_start_matches('/'));
    let session = path
        .strip_prefix("v1/research/sessions/")?
        .strip_suffix("/project")?;
    if session.is_empty() || session.contains('/') {
        return None;
    }
    percent_encoding::percent_decode_str(session)
        .decode_utf8()
        .ok()
        .map(|id| id.into_owned())
}

/// Populated by the authenticated server, never deserialized from HTTP input.
#[derive(Clone)]
pub struct ResearchActor(pub String);

/// One authenticated human's access to the existing research owner's project.
/// It changes routing and attribution, not the Run/Session state owner.
#[derive(Clone)]
pub struct ProjectAccessContext {
    pub actor_user_id: String,
    pub access: aros_protocol::SharedProjectAccess,
}

pub fn remove_research_identity_headers(headers: &mut HeaderMap) {
    for name in [
        "x-aros-actor-user-id",
        "x-aros-owner-user-id",
        "x-aros-workspace-id",
        "x-aros-project-id",
        "x-aros-project-role",
    ] {
        headers.remove(name);
    }
}

#[derive(Clone)]
pub struct ResearchProxy {
    base: reqwest::Url,
    client: reqwest::Client,
    pub(crate) readiness: Option<tokio::sync::watch::Receiver<ResearchStatus>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResearchStatus {
    Starting,
    Ready,
    Quiescing,
    Quiescent,
    Stopping,
    Stopped,
}

impl ResearchProxy {
    pub fn new(base: &str) -> Result<Self, String> {
        let mut base = reqwest::Url::parse(base).map_err(|error| error.to_string())?;
        let hostname = base.host_str().unwrap_or_default();
        let local = hostname.eq_ignore_ascii_case("localhost")
            || hostname
                .trim_start_matches('[')
                .trim_end_matches(']')
                .parse::<std::net::IpAddr>()
                .is_ok_and(|address| address.is_loopback());
        if !local
            || !matches!(base.scheme(), "http" | "https")
            || !base.username().is_empty()
            || base.password().is_some()
        {
            return Err(
                "research URL must be a loopback HTTP(S) endpoint without inline credentials"
                    .into(),
            );
        }
        if base.query().is_some() || base.fragment().is_some() {
            return Err("research URL must not contain a query or fragment".into());
        }
        base.set_path(&format!("{}/", base.path().trim_end_matches('/')));
        let client = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| error.to_string())?;
        Ok(Self { base, client, readiness: None })
    }

    async fn ready(&self) -> Result<(), ApiError> {
        let Some(mut readiness) = self.readiness.clone() else { return Ok(()) };
        if tokio::time::timeout(Duration::from_secs(10), readiness.wait_for(|status| *status != ResearchStatus::Starting))
            .await.is_ok_and(|status| status.is_ok_and(|status|
                !matches!(*status, ResearchStatus::Stopping | ResearchStatus::Stopped))) {
            return Ok(());
        }
        let stopped = matches!(*readiness.borrow(), ResearchStatus::Stopping | ResearchStatus::Stopped);
        Err(ApiError(StatusCode::SERVICE_UNAVAILABLE, ErrorInfo {
            code: if stopped { "research_draining" } else { "research_starting" }.into(),
            message: if stopped { "The Research service is stopping; retry after restart" }
                else { "The Research service is not ready yet; retry shortly" }.into(),
            retryable: true,
            ..Default::default()
        }))
    }
}

fn headers(source: &HeaderMap) -> HeaderMap {
    let connection: Vec<_> = source
        .get_all("connection")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| {
            value
                .split(',')
                .map(|name| name.trim().to_ascii_lowercase())
        })
        .collect();
    source
        .iter()
        .filter(|(name, _)| {
            !matches!(
                name.as_str(),
                "host"
                    | "connection"
                    | "keep-alive"
                    | "proxy-authenticate"
                    | "proxy-authorization"
                    | "te"
                    | "trailer"
                    | "transfer-encoding"
                    | "upgrade"
            ) && !connection.iter().any(|value| value == name.as_str())
        })
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

pub async fn proxy(State(host): State<Host>, request: Request) -> Result<Response, ApiError> {
    let Some(proxy) = host.research.as_ref() else {
        return Err(ApiError(
            StatusCode::NOT_FOUND,
            ErrorInfo {
                code: "research_unconfigured".into(),
                message: "No research service is configured for this host".into(),
                ..Default::default()
            },
        ));
    };
    proxy.ready().await?;
    let (mut parts, body) = request.into_parts();
    let moved_session = session_project_request(&parts.method, parts.uri.path());
    remove_research_identity_headers(&mut parts.headers);
    if let Some(actor) = parts.extensions.get::<ResearchActor>() {
        parts.headers.insert(
            "x-aros-actor-user-id",
            actor
                .0
                .parse()
                .map_err(|_| ApiError::invalid("Invalid actor identity"))?,
        );
    }
    if let Some(context) = parts.extensions.get::<ProjectAccessContext>() {
        for (name, value) in [
            ("x-aros-actor-user-id", context.actor_user_id.as_str()),
            (
                "x-aros-owner-user-id",
                context.access.owner_user_id.as_str(),
            ),
            ("x-aros-workspace-id", context.access.workspace_id.as_str()),
            ("x-aros-project-id", context.access.project_id.as_str()),
            ("x-aros-project-role", context.access.role.as_str()),
        ] {
            parts.headers.insert(
                name,
                value
                    .parse()
                    .map_err(|_| ApiError::invalid("Invalid project access identity"))?,
            );
        }
    }
    let path = parts
        .uri
        .path_and_query()
        .map(|value| value.as_str())
        .unwrap_or("/");
    let path = path
        .strip_prefix("/api/")
        .unwrap_or(path.trim_start_matches('/'));
    let target = proxy
        .base
        .join(path)
        .map_err(|error| ApiError::invalid(error.to_string()))?;
    let upstream = proxy
        .client
        .request(parts.method, target)
        .headers(headers(&parts.headers))
        .body(reqwest::Body::wrap_stream(body.into_data_stream()))
        .send()
        .await
        .map_err(|error| {
            tracing::error!(%error, "research proxy connection failed");
            ApiError(
                StatusCode::BAD_GATEWAY,
                ErrorInfo {
                    code: "research_unavailable".into(),
                    message: "The configured research service is unavailable".into(),
                    retryable: true,
                    ..Default::default()
                },
            )
        })?;
    let status = upstream.status();
    let response_headers = headers(upstream.headers());
    let body = if let Some(session_id) = moved_session.filter(|_| status == StatusCode::OK) {
        // This endpoint returns a small domain receipt, including on replay.
        // Retire only the previous project's links; the returned scope need not
        // describe the Session's current location when an old command is replayed.
        let bytes = upstream.bytes().await.map_err(|error| {
            ApiError(
                StatusCode::BAD_GATEWAY,
                ErrorInfo {
                    code: "research_response".into(),
                    message: error.to_string(),
                    ..Default::default()
                },
            )
        })?;
        let result: SessionProjectMove = serde_json::from_slice(&bytes).map_err(|error| {
            ApiError(
                StatusCode::BAD_GATEWAY,
                ErrorInfo {
                    code: "research_response".into(),
                    message: error.to_string(),
                    ..Default::default()
                },
            )
        })?;
        if result.session_id == session_id && result.previous_project_id != result.project_id {
            if let Some(previous) = result.previous_project_id {
                host.revoke_session_project_file_previews(&session_id, &previous);
            }
        }
        Body::from(bytes)
    } else {
        Body::from_stream(upstream.bytes_stream())
    };
    let mut response = Response::new(body);
    *response.status_mut() = status;
    *response.headers_mut() = response_headers;
    Ok(response)
}
