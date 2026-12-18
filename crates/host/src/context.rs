use crate::request_json::RequestJson;
use crate::{
    error::{blocking_json, ApiError},
    Host,
};
use aros_protocol::{ContextPolicyUpdateRequest, ContextUpdateRequest};
use axum::{
    extract::{Path, State},
    response::Response,
};

pub async fn update(
    State(host): State<Host>,
    Path(id): Path<String>,
    RequestJson(request): RequestJson<ContextUpdateRequest>,
) -> Result<Response, ApiError> {
    blocking_json(move || host.harness.update_context_command(&id, request)).await
}

pub async fn archive(
    State(host): State<Host>,
    Path((id, version)): Path<(String, u64)>,
) -> Result<Response, ApiError> {
    blocking_json(move || host.harness.context_archive(&id, version)).await
}

pub async fn policy(
    State(host): State<Host>,
    Path(id): Path<String>,
    RequestJson(request): RequestJson<ContextPolicyUpdateRequest>,
) -> Result<Response, ApiError> {
    blocking_json(move || host.harness.update_context_policy_command(&id, request)).await
}
