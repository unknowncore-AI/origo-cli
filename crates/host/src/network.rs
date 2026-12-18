use crate::{request_json::RequestJson, ApiError, Host};
use aros_harness::aros_mcp::ConnectionPolicy;
use aros_protocol::ErrorInfo;
use axum::{body::Body, extract::State, http::{HeaderName, HeaderValue, StatusCode}, response::Response};
use base64::{engine::general_purpose::STANDARD, Engine};
use futures_util::StreamExt;
use serde::Deserialize;
use std::{collections::BTreeMap, time::Duration};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NetworkRequest {
    url: String,
    method: String,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    #[serde(default)]
    body_base64: Option<String>,
    timeout_seconds: f64,
}

pub(crate) async fn request(
    State(host): State<Host>,
    RequestJson(input): RequestJson<NetworkRequest>,
) -> Result<Response, ApiError> {
    let url = reqwest::Url::parse(&input.url).map_err(|_| ApiError::invalid("Invalid HTTP URL"))?;
    let policy = host.harness.connection_policy();
    policy.check_url(&url).map_err(|_| denied())?;
    let method = reqwest::Method::from_bytes(input.method.as_bytes())
        .map_err(|_| ApiError::invalid("Invalid HTTP method"))?;
    if method == reqwest::Method::CONNECT || method == reqwest::Method::TRACE {
        return Err(ApiError::invalid("HTTP tunneling and tracing are not research requests"));
    }
    let timeout = Duration::try_from_secs_f64(input.timeout_seconds)
        .ok().filter(|value| !value.is_zero())
        .ok_or_else(|| ApiError::invalid("HTTP timeout must be positive and finite"))?;
    if host.network_client.get().is_none() {
        let client = policy.http_client(reqwest::Client::builder())
            .map_err(|error| ApiError::invalid(error.to_string()))?;
        let _ = host.network_client.set(client);
    }
    let client = host.network_client.get().unwrap();
    let mut request = client.request(method, url);
    for (name, value) in input.headers {
        if hop_header(&name) || name.eq_ignore_ascii_case("host") || name.eq_ignore_ascii_case("content-length") {
            continue;
        }
        let name = HeaderName::try_from(name).map_err(|_| ApiError::invalid("Invalid HTTP header name"))?;
        let value = HeaderValue::try_from(value).map_err(|_| ApiError::invalid("Invalid HTTP header value"))?;
        request = request.header(name, value);
    }
    if let Some(body) = input.body_base64 {
        request = request.body(STANDARD.decode(body).map_err(|_| ApiError::invalid("Invalid HTTP body encoding"))?);
    }
    let mut upstream = tokio::time::timeout(timeout, request.send()).await
        .map_err(|_| timed_out())?
        .map_err(|error| if ConnectionPolicy::denied_destination(&error) { denied() } else { disconnected() })?;
    let mut response = Response::builder().header("content-type", "application/octet-stream")
        .header("cache-control", "no-store")
        .header("x-aros-status-code", upstream.status().as_u16());
    for (name, value) in upstream.headers() {
        if !hop_header(name.as_str()) {
            response = response.header(format!("x-aros-http-{}", name.as_str()), value);
        }
    }
    let body = async_stream::try_stream! {
        loop {
            let chunk = tokio::time::timeout(timeout, upstream.chunk()).await
                .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "Source transfer timed out"))?
                .map_err(|_| std::io::Error::new(std::io::ErrorKind::ConnectionAborted, "Source transfer disconnected"))?;
            let Some(chunk) = chunk else { break };
            yield chunk;
        }
    };
    let body = body.map(|chunk: Result<axum::body::Bytes, std::io::Error>| chunk);
    response.body(Body::from_stream(body)).map_err(|_| ApiError::invalid("Invalid source response headers"))
}

fn hop_header(name: &str) -> bool {
    matches!(name.to_ascii_lowercase().as_str(),
        "connection" | "keep-alive" | "proxy-authenticate" | "proxy-authorization" |
        "te" | "trailer" | "transfer-encoding" | "upgrade")
}

fn error(status: StatusCode, code: &str, message: &str) -> ApiError {
    ApiError(status, ErrorInfo { code: code.into(), message: message.into(), ..Default::default() })
}

fn denied() -> ApiError {
    error(StatusCode::FORBIDDEN, "network_destination_unassigned", "This network destination is not assigned to the research workspace")
}

fn timed_out() -> ApiError {
    error(StatusCode::GATEWAY_TIMEOUT, "source_timeout", "Source request timed out")
}

fn disconnected() -> ApiError {
    error(StatusCode::BAD_GATEWAY, "source_disconnected", "Source connection failed")
}
