use crate::{
    error::{execution_json, ApiError},
    Host,
};
use axum::{
    extract::{Query, State},
    response::Response,
};
use serde::Deserialize;
#[derive(Deserialize)]
pub struct GitQuery {
    cwd: Option<String>,
    path: Option<String>,
    staged: Option<bool>,
    max_entries: Option<usize>,
    max_bytes: Option<usize>,
}
pub async fn status(
    State(host): State<Host>,
    Query(q): Query<GitQuery>,
) -> Result<Response, ApiError> {
    execution_json(move || {
        host.executor.workspace().git_status(
            q.cwd.as_deref().unwrap_or("."),
            q.max_entries.unwrap_or(200).min(10_000),
        )
    })
    .await
}
pub async fn diff(
    State(host): State<Host>,
    Query(q): Query<GitQuery>,
) -> Result<Response, ApiError> {
    execution_json(move || {
        host.executor.workspace().git_diff(
            q.cwd.as_deref().unwrap_or("."),
            q.staged.unwrap_or(false),
            q.path.as_deref(),
            q.max_bytes.unwrap_or(65536).min(4 * 1024 * 1024),
        )
    })
    .await
}
pub async fn log(
    State(host): State<Host>,
    Query(q): Query<GitQuery>,
) -> Result<Response, ApiError> {
    execution_json(move || {
        host.executor.workspace().git_log(
            q.cwd.as_deref().unwrap_or("."),
            q.max_entries.unwrap_or(20).min(1_000),
        )
    })
    .await
}
