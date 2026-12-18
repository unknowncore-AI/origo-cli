//! Explicit results for genuinely unknown tool outcomes, on the original Run.
use crate::request_json::RequestJson;
use crate::{
    error::{blocking, blocking_json, ApiError},
    Host,
};
use aros_protocol::{RunStatus, ToolResultRequest};
use axum::{
    extract::{Path, Query, State},
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use serde::Deserialize;

pub(crate) fn routes() -> Router<Host> {
    Router::new().route("/v1/runs/{id}/tool-reconciliations", get(list).post(record))
}

#[derive(Deserialize)]
struct Page {
    after: Option<u64>,
    limit: Option<usize>,
}

async fn list(
    State(host): State<Host>,
    Path(id): Path<String>,
    Query(page): Query<Page>,
) -> Result<Response, ApiError> {
    blocking_json(move || {
        host.harness
            .tool_reconciliations(&id, page.after.unwrap_or(0), page.limit.unwrap_or(64))
    })
    .await
}

async fn record(
    State(host): State<Host>,
    Path(id): Path<String>,
    RequestJson(request): RequestJson<ToolResultRequest>,
) -> Result<Response, ApiError> {
    record_result(host, id, request, true).await
}

pub(crate) async fn record_result(
    host: Host,
    id: String,
    request: ToolResultRequest,
    uncertain_only: bool,
) -> Result<Response, ApiError> {
    blocking(move || {
        let result = if uncertain_only {
            host.harness.reconcile_tool_command(&id, request)
        } else {
            host.harness.complete_tool_command(&id, request)
        };
        let ready = match &result {
            Ok(snapshot) => snapshot.status == RunStatus::Ready,
            // A real receipt may reattach the original operation and reject
            // the submitted replacement. Its continuation still needs driving.
            Err(aros_harness::HarnessError::Conflict(_)) => {
                host.harness.run_control_state(&id)?.status == RunStatus::Ready
            }
            Err(_) => false,
        };
        if ready {
            host.drive(id);
        }
        result.map(|snapshot| Json(snapshot).into_response())
    }).await
}
