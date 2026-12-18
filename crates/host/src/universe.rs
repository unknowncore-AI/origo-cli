//! Explicit version exchange and selected-peer discovery over the Research store.
mod discovery;
mod peers;
mod remote;
mod preview;
mod parse;
use crate::{error::ApiError, Host};
use aros_protocol::{ErrorInfo, Scope, UniverseBundleRefsRequest};
use aros_universe::{ExportRequest, ImportRequest, ObjectRef, Store};
use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{path::PathBuf, sync::Arc};
use tokio::io::AsyncWriteExt;

const MAX_BYTES: u64 = 10 * 1024 * 1024 * 1024;
const MEDIA: &str = "application/vnd.aros.universe-bundle+tar";

pub(crate) struct Exchange {
    root: PathBuf,
    staging: PathBuf,
    scope: aros_universe::Scope,
    storage: aros_storage::StoreConfig,
    peers: peers::PeerRegistry,
    client: reqwest::Client,
    direct_client: reqwest::Client,
    connection_policy: aros_harness::aros_mcp::ConnectionPolicy,
}
impl Exchange {
    pub(crate) fn new(
        root: &std::path::Path,
        scope: Scope,
        storage: aros_storage::StoreConfig,
        connection_policy: aros_harness::aros_mcp::ConnectionPolicy,
    ) -> Result<Self, String> {
        if scope.user_id.is_empty() || scope.workspace_id.is_empty() {
            return Err("Universe exchange needs a bound user and workspace".into());
        }
        Store::open_with_storage(root, None, &storage).map_err(|e| e.to_string())?;
        let scope: aros_universe::Scope =
            serde_json::from_value(json!(scope)).map_err(|e| e.to_string())?;
        let identity = format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(&scope).map_err(|e| e.to_string())?)
        );
        let staging = root.join("exchange").join(identity);
        std::fs::create_dir_all(&staging).map_err(|e| e.to_string())?;
        let peers = peers::PeerRegistry::new(&staging.join("peers"))?;
        let client = |direct| {
            let mut builder = reqwest::Client::builder()
                .connect_timeout(std::time::Duration::from_secs(5))
                .redirect(reqwest::redirect::Policy::none());
            if direct {
                builder = builder.no_proxy();
            }
            connection_policy.http_client(builder).map_err(|e| e.to_string())
        };
        Ok(Self {
            peers,
            client: client(false)?,
            direct_client: client(true)?,
            connection_policy,
            root: root.to_owned(),
            staging,
            scope,
            storage,
        })
    }

    fn store(&self) -> aros_universe::Result<Store> {
        Store::open_with_storage(&self.root, None, &self.storage)
    }

    pub(crate) fn open_content(
        &self,
        reference: &ObjectRef,
        scope: &aros_universe::Scope,
        exact_scope: bool,
    ) -> aros_universe::Result<(Value, std::fs::File)> {
        self.store()?.open_content(reference, scope.read_scope(exact_scope))
    }
}
pub(crate) fn routes() -> Router<Host> {
    Router::new()
        .merge(discovery::routes())
        .merge(peers::routes())
        .route("/v1/knowledge/parse", post(parse::create))
        .route("/v1/universe/preview", post(preview::create))
        .route("/v1/universe/preview/{id}", axum::routing::delete(preview::close))
        .route("/v1/universe/bundles/export", post(export))
        .route("/v1/universe/bundles/import", post(import))
        .route("/v1/universe/bundles/refs", post(bundle_refs))
        .route(
            "/v1/universe/bundles/{sha256}",
            get(download).delete(remove),
        )
}
fn exchange(host: &Host) -> Result<Arc<Exchange>, ApiError> {
    host.universe.clone().ok_or_else(|| {
        error(
            StatusCode::NOT_FOUND,
            "universe_unconfigured",
            "No Universe exchange is configured for this host",
        )
    })
}
fn error(status: StatusCode, code: &str, message: impl Into<String>) -> ApiError {
    ApiError(
        status,
        ErrorInfo {
            code: code.into(),
            message: message.into(),
            ..Default::default()
        },
    )
}
pub(crate) fn domain_error(e: aros_universe::Error) -> ApiError {
    let status = match &e {
        aros_universe::Error::NotFound => StatusCode::NOT_FOUND,
        aros_universe::Error::Conflict(_) => StatusCode::CONFLICT,
        aros_universe::Error::Invalid(_)
        | aros_universe::Error::Integrity(_)
        | aros_universe::Error::Json(_) => StatusCode::BAD_REQUEST,
        aros_universe::Error::Io(e) if e.kind() == std::io::ErrorKind::NotFound => {
            StatusCode::NOT_FOUND
        }
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    if status.is_server_error() {
        tracing::error!(error=%e, "Universe exchange failed");
        error(
            status,
            e.code(),
            "Universe exchange failed; see the host log",
        )
    } else {
        error(status, e.code(), e.to_string())
    }
}
async fn blocking<T: Send + 'static>(
    action: impl FnOnce() -> aros_universe::Result<T> + Send + 'static,
) -> Result<T, ApiError> {
    tokio::task::spawn_blocking(action)
        .await
        .map_err(|e| {
            error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "exchange_worker",
                e.to_string(),
            )
        })?
        .map_err(domain_error)
}
fn digest(value: &str) -> Result<(), ApiError> {
    if value.len() != 64
        || !value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(ApiError::invalid(
            "Bundle SHA-256 must contain 64 lowercase hexadecimal characters",
        ));
    }
    Ok(())
}

async fn bundle_refs(
    State(host): State<Host>,
    Json(request): Json<UniverseBundleRefsRequest>,
) -> Result<Json<Value>, ApiError> {
    let exchange = exchange(&host)?;
    let scope = discovery::scope(&exchange, request.project_id.as_deref())?;
    Ok(Json(blocking(move || {
        exchange.store()?.bundle_refs(
            &scope,
            &request.command_id,
            request.cursor.as_deref(),
            request.limit.unwrap_or(100) as usize,
        )
    }).await?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    refs: Vec<ObjectRef>,
    #[serde(default)]
    project_id: Option<String>,
}
async fn export(
    State(host): State<Host>,
    Json(selection): Json<Selection>,
) -> Result<Response, ApiError> {
    let exchange = exchange(&host)?;
    let scope = discovery::scope(&exchange, selection.project_id.as_deref())?;
    blocking(move || {
        let stage = tempfile::tempdir_in(&exchange.staging)?;
        let archive = stage.path().join("bundle.tar");
        let store = exchange.store()?;
        let mut receipt = store.export_bundle(ExportRequest {
            scope,
            refs: selection.refs,
            destination: archive.to_string_lossy().into_owned(),
        })?;
        let hash = receipt["bundle_sha256"]
            .as_str()
            .ok_or_else(|| aros_universe::Error::Invalid("Export omitted bundle digest".into()))?;
        let target = exchange.staging.join(format!("{hash}.tar"));
        match std::fs::hard_link(&archive, &target) {
            Ok(()) => (),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
            Err(e) => return Err(e.into()),
        }
        receipt.as_object_mut().unwrap().remove("destination");
        receipt["repository_origin"] = json!(store.origin());
        Ok(Json(json!({"ok":true,"result":receipt})).into_response())
    })
    .await
}
async fn download(
    State(host): State<Host>,
    Path(hash): Path<String>,
) -> Result<Response, ApiError> {
    digest(&hash)?;
    let exchange = exchange(&host)?;
    let file = tokio::fs::File::open(exchange.staging.join(format!("{hash}.tar")))
        .await
        .map_err(|e| domain_error(e.into()))?;
    let size = file
        .metadata()
        .await
        .map_err(|e| domain_error(e.into()))?
        .len();
    let mut response = Body::from_stream(tokio_util::io::ReaderStream::new(file)).into_response();
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, MEDIA.parse().unwrap());
    response
        .headers_mut()
        .insert(header::CONTENT_LENGTH, size.into());
    response
        .headers_mut()
        .insert("x-universe-bundle-sha256", hash.parse().unwrap());
    Ok(response)
}
async fn remove(
    State(host): State<Host>,
    Path(hash): Path<String>,
) -> Result<Json<Value>, ApiError> {
    digest(&hash)?;
    let exchange = exchange(&host)?;
    match tokio::fs::remove_file(exchange.staging.join(format!("{hash}.tar"))).await {
        Ok(()) => (),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
        Err(e) => return Err(domain_error(e.into())),
    }
    Ok(Json(
        json!({"ok":true,"result":{"bundle_sha256":hash,"released":true}}),
    ))
}
async fn import(State(host): State<Host>, request: Request) -> Result<Response, ApiError> {
    let exchange = exchange(&host)?;
    let (parts, body) = request.into_parts();
    let text = |key: &str| {
        parts
            .headers
            .get(key)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
            .ok_or_else(|| ApiError::invalid(format!("Missing {key}")))
    };
    let hash = text("x-universe-bundle-sha256")?;
    digest(&hash)?;
    let command = text("x-universe-command-id")?;
    if command.is_empty()
        || command.len() > 512
        || !command.bytes().all(|b| (32..=126).contains(&b))
    {
        return Err(ApiError::invalid(
            "Command ID needs 1..512 printable ASCII characters",
        ));
    }
    let length: u64 = text("content-length")?
        .parse()
        .map_err(|_| ApiError::invalid("Invalid Content-Length"))?;
    if length > MAX_BYTES {
        return Err(error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "bundle_size",
            "Bundle exceeds 10 GiB",
        ));
    }
    let staging =
        tempfile::NamedTempFile::new_in(&exchange.staging).map_err(|e| domain_error(e.into()))?;
    let mut file = tokio::fs::File::from_std(staging.reopen().map_err(|e| domain_error(e.into()))?);
    let mut stream = body.into_data_stream();
    let mut received = 0u64;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| ApiError::invalid("Incomplete bundle upload"))?;
        received += chunk.len() as u64;
        if received > length {
            return Err(ApiError::invalid("Upload exceeds declared Content-Length"));
        }
        file.write_all(&chunk)
            .await
            .map_err(|e| domain_error(e.into()))?;
    }
    if received != length {
        return Err(ApiError::invalid("Incomplete bundle upload"));
    }
    file.sync_all().await.map_err(|e| domain_error(e.into()))?;
    drop(file);
    blocking(move || {
        let receipt = exchange.store()?.import_bundle(ImportRequest {
            scope: exchange.scope.clone(),
            command_id: command,
            bundle_sha256: hash,
            source_path: staging.path().to_string_lossy().into_owned(),
        })?;
        Ok(Json(json!({"ok":true,"result":receipt})).into_response())
    })
    .await
}
