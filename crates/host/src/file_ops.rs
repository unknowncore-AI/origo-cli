//! UI/CLI mutations use the same workspace and durable command receipts as tools.
use crate::{
    error::{execution_blocking, execution_json, ApiError},
    files::selected_workspace,
    Host,
};
use aros_execution::Workspace;
use aros_protocol::{
    AssetRef, FileDeleteRequest, FileMoveRequest, FileOperationReceipt,
    WorkspaceSessionAssetsPurgeReceipt, WorkspaceSessionAssetsPurgeRequest,
};
use axum::{
    extract::{Extension, Query, State},
    response::Response,
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;

pub(crate) fn routes() -> Router<Host> {
    Router::new()
        .route("/v1/files/move", post(move_file))
        .route("/v1/files/delete", post(delete_file))
        .route(
            "/v1/workspace/session-assets/purge",
            post(purge_session_assets),
        )
        .route("/v1/files/asset", get(asset))
        .route("/v1/files/pdf", post(pdf))
        .route("/v1/files/document", post(document))
}

impl Host {
    pub fn with_pdf_renderer(
        self,
        config: aros_execution::PdfRendererConfig,
    ) -> aros_execution::Result<Self> {
        self.executor.bind_pdf_renderer(config)?;
        Ok(self)
    }
}

struct CancelRead(std::sync::Arc<std::sync::atomic::AtomicBool>);
impl Drop for CancelRead {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::Release);
    }
}

async fn pdf(
    State(host): State<Host>,
    scope: Option<Extension<Workspace>>,
    Json(request): Json<aros_protocol::PdfReadRequest>,
) -> Result<Response, ApiError> {
    let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let _guard = CancelRead(cancelled.clone());
    execution_json(move || {
        host.executor.read_pdf_in_workspace_with_cancel(
            &selected_workspace(&host, scope),
            &request,
            None,
            None,
            || cancelled.load(std::sync::atomic::Ordering::Acquire),
        )
    })
    .await
}

async fn document(
    State(host): State<Host>,
    scope: Option<Extension<Workspace>>,
    Json(request): Json<aros_protocol::DocumentReadRequest>,
) -> Result<Response, ApiError> {
    let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let _guard = CancelRead(cancelled.clone());
    execution_json(move || {
        host.executor.read_document_in_workspace_with_cancel(
            &selected_workspace(&host, scope),
            &request,
            None,
            None,
            || cancelled.load(std::sync::atomic::Ordering::Acquire),
        )
    })
    .await
}

async fn move_file(
    State(host): State<Host>,
    scope: Option<Extension<Workspace>>,
    Json(request): Json<FileMoveRequest>,
) -> Result<Json<FileOperationReceipt>, ApiError> {
    execution_blocking(move || {
        host.executor
            .move_file_in_workspace(&selected_workspace(&host, scope), &request)
    })
    .await
    .map(Json)
}

async fn delete_file(
    State(host): State<Host>,
    scope: Option<Extension<Workspace>>,
    Json(request): Json<FileDeleteRequest>,
) -> Result<Json<FileOperationReceipt>, ApiError> {
    execution_blocking(move || {
        host.executor
            .delete_file_in_workspace(&selected_workspace(&host, scope), &request)
    })
    .await
    .map(Json)
}

#[derive(Deserialize)]
struct AssetQuery {
    path: String,
}

async fn asset(
    State(host): State<Host>,
    scope: Option<Extension<Workspace>>,
    Query(query): Query<AssetQuery>,
) -> Result<Json<AssetRef>, ApiError> {
    execution_blocking(move || selected_workspace(&host, scope).file_asset(&query.path))
        .await
        .map(Json)
}

async fn purge_session_assets(
    State(host): State<Host>,
    scope: Option<Extension<Workspace>>,
    Json(request): Json<WorkspaceSessionAssetsPurgeRequest>,
) -> Result<Json<WorkspaceSessionAssetsPurgeReceipt>, ApiError> {
    execution_blocking(move || {
        host.executor
            .purge_session_assets_in_workspace(&selected_workspace(&host, scope), &request)
    })
    .await
    .map(Json)
}
