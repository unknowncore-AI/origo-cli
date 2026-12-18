use crate::{
    error::{execution_json, ApiError},
    request_json::RequestJson,
    Host,
};
use aros_protocol::FileWriteRequest;
use axum::{
    extract::{Path, Query, State},
    response::Response,
};
use serde::Deserialize;

#[derive(Deserialize)]
pub(crate) struct ReadQuery {
    path: String,
    execution_id: Option<String>,
    offset: Option<u64>,
    max_bytes: Option<usize>,
}

#[derive(Deserialize)]
pub(crate) struct ListQuery {
    path: Option<String>,
    execution_id: Option<String>,
    cursor: Option<String>,
    max_entries: Option<usize>,
}

#[derive(Deserialize)]
pub(crate) struct TargetQuery {
    execution_id: Option<String>,
}

pub(crate) async fn stat(
    State(host): State<Host>,
    Path(target): Path<String>,
    Query(query): Query<ReadQuery>,
) -> Result<Response, ApiError> {
    execution_json(move || {
        host.executor
            .compute_workspace(&target, query.execution_id.as_deref())?
            .stat(&query.path)
    })
    .await
}

pub(crate) async fn list(
    State(host): State<Host>,
    Path(target): Path<String>,
    Query(query): Query<ListQuery>,
) -> Result<Response, ApiError> {
    execution_json(move || {
        host.executor
            .compute_workspace(&target, query.execution_id.as_deref())?
            .list(
                query.path.as_deref().unwrap_or("."),
                query.max_entries.unwrap_or(200),
                query.cursor.as_deref(),
            )
    })
    .await
}

pub(crate) async fn read(
    State(host): State<Host>,
    Path(target): Path<String>,
    Query(query): Query<ReadQuery>,
) -> Result<Response, ApiError> {
    execution_json(move || {
        host.executor
            .compute_workspace(&target, query.execution_id.as_deref())?
            .read(
                &query.path,
                query.offset.unwrap_or(0),
                query.max_bytes.unwrap_or(256 * 1024),
            )
    })
    .await
}

pub(crate) async fn write(
    State(host): State<Host>,
    Path(target): Path<String>,
    Query(query): Query<TargetQuery>,
    RequestJson(body): RequestJson<FileWriteRequest>,
) -> Result<Response, ApiError> {
    execution_json(move || {
        host.executor
            .compute_workspace(&target, query.execution_id.as_deref())?
            .write(&body.path, &body.data, body.expected_sha256.as_deref())
    })
    .await
}
