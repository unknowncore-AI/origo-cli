use super::*;
use crate::{error::execution_blocking, request_json::RequestJson, ProjectAccessContext};
use aros_protocol::ExecutionReceipt;
use axum::extract::Extension;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ParseRequest {
    execution_id: String,
    source_ref: ObjectRef,
    scope: aros_universe::Scope,
    parser: Value,
    limits: Value,
    #[serde(default)]
    text_state: Option<Value>,
}

pub(super) async fn create(
    State(host): State<Host>,
    project: Option<Extension<ProjectAccessContext>>,
    RequestJson(request): RequestJson<ParseRequest>,
) -> Result<Json<ExecutionReceipt>, ApiError> {
    let exchange = exchange(&host)?;
    let scope = &request.scope;
    host.validate_user(&scope.user_id)?;
    if scope.user_id != exchange.scope.user_id
        || scope.workspace_id != exchange.scope.workspace_id
        || exchange
            .scope
            .project_id
            .as_ref()
            .is_some_and(|id| scope.project_id.as_ref() != Some(id))
        || project.as_ref().is_some_and(|Extension(context)| {
            scope.user_id != context.access.owner_user_id
                || scope.workspace_id != context.access.workspace_id
                || scope.project_id.as_ref() != Some(&context.access.project_id)
        })
    {
        return Err(error(
            StatusCode::FORBIDDEN,
            "scope_mismatch",
            "The selected source is outside this research workspace",
        ));
    }
    let (object, path) = blocking(move || {
        exchange
            .store()?
            .content_path(&request.source_ref, request.scope.read_scope(true))
    })
    .await?;
    if request.parser.get("source_sha256") != object.get("sha256") {
        return Err(ApiError::invalid(
            "Parser source does not match the selected material version",
        ));
    }
    if request
        .text_state
        .as_ref()
        .is_some_and(|state| state.get("size_bytes") != object.get("size_bytes"))
    {
        return Err(ApiError::invalid(
            "Text checkpoint does not match the selected material size",
        ));
    }
    let receipt = host
        .executor
        .receipt_snapshot(&request.execution_id)
        .map_err(ApiError::from)?;
    if receipt.is_none() {
    }
    execution_blocking(move || {
        host.executor
            .prepare_knowledge_parse(
                request.execution_id,
                path,
                request.parser,
                request.limits,
                request.text_state,
            )?
            .launch()
    })
    .await
    .map(Json)
}
