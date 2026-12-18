//! Native layout previews are scoped, durable Execution jobs.
use crate::{
    error::{execution_blocking, ApiError},
    executions,
    files::selected_workspace,
    Host,
};
use aros_execution::{FileRenderRequest, Workspace};
use axum::{
    extract::{Extension, Path, Query, State},
    http::HeaderMap,
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde_json::Value;

pub(crate) fn routes() -> Router<Host> {
    Router::new()
        .route("/v1/files/render", post(start))
        .route("/v1/files/render/{id}", get(status))
        .route("/v1/files/render/{id}/cancel", post(cancel))
        .route("/v1/files/render/{id}/output", get(output))
        .route("/v1/files/render/{id}/events", get(events))
}

async fn start(
    State(host): State<Host>,
    scope: Option<Extension<Workspace>>,
    Json(request): Json<FileRenderRequest>,
) -> Result<Json<Value>, ApiError> {
    execution_blocking(move || {
        host.executor
            .render_file(&selected_workspace(&host, scope), request)
    })
    .await
    .map(Json)
}
async fn status(
    State(host): State<Host>,
    scope: Option<Extension<Workspace>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    execution_blocking(move || {
        host.executor
            .file_render_status(&selected_workspace(&host, scope), &id)
    })
    .await
    .map(Json)
}
async fn cancel(
    State(host): State<Host>,
    scope: Option<Extension<Workspace>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    execution_blocking(move || {
        host.executor
            .cancel_file_render(&selected_workspace(&host, scope), &id)
    })
    .await
    .map(Json)
}
async fn output(
    State(host): State<Host>,
    scope: Option<Extension<Workspace>>,
    Path(id): Path<String>,
    query: Query<executions::OutputQuery>,
) -> Result<Response, ApiError> {
    let executor = host.executor.clone();
    let workspace = selected_workspace(&host, scope);
    let target = id.clone();
    execution_blocking(move || executor.file_render_status(&workspace, &target)).await?;
    executions::output(State(host), Path(id), query).await
}
async fn events(
    State(host): State<Host>,
    scope: Option<Extension<Workspace>>,
    Path(id): Path<String>,
    query: Query<executions::OutputQuery>,
    headers: HeaderMap,
) -> Result<impl IntoResponse, ApiError> {
    let executor = host.executor.clone();
    let workspace = selected_workspace(&host, scope);
    let target = id.clone();
    execution_blocking(move || executor.file_render_status(&workspace, &target)).await?;
    executions::stream(State(host), Path(id), query, headers).await
}
