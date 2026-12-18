use crate::request_json::RequestJson;
use crate::{
    error::{blocking_json, ApiError},
    Host,
};
use aros_protocol::RunImportRequest;
use axum::{extract::State, response::Response, routing::post, Router};

pub(crate) fn routes() -> Router<Host> {
    Router::new().route("/v1/runs/import", post(import))
}

async fn import(
    State(host): State<Host>,
    RequestJson(request): RequestJson<RunImportRequest>,
) -> Result<Response, ApiError> {
    host.validate_user(&request.spec.scope.user_id)?;
    // There is deliberately no drive here. Activation is a separate command
    // after the source owner and research-domain import have both committed.
    blocking_json(move || host.harness.import_run(request)).await
}
