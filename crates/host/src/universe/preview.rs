//! Stream a fixed authorized knowledge version through ordinary file previews.
use super::*;
use crate::{
    file_preview::{self, UniverseSource},
    ProjectAccessContext, ResearchActor,
};
use aros_protocol::{FilePreviewLink, UniversePreviewRequest};
use axum::extract::Extension;

pub(super) async fn create(
    State(host): State<Host>,
    actor: Option<Extension<ResearchActor>>,
    project: Option<Extension<ProjectAccessContext>>,
    Json(request): Json<UniversePreviewRequest>,
) -> Result<Json<FilePreviewLink>, ApiError> {
    let exchange = exchange(&host)?;
    let project = project.map(|Extension(context)| context);
    let exact = project.is_some();
    let scope = if let Some(context) = &project {
        let access = &context.access;
        if access.owner_user_id != exchange.scope.user_id
            || access.workspace_id != exchange.scope.workspace_id
            || request
                .project_id
                .as_ref()
                .is_some_and(|id| id != &access.project_id)
        {
            return Err(error(
                StatusCode::FORBIDDEN,
                "scope_mismatch",
                "The selected material belongs to another project",
            ));
        }
        discovery::scope(&exchange, Some(&access.project_id))?
    } else {
        discovery::scope(&exchange, request.project_id.as_deref())?
    };
    let source = UniverseSource {
        exchange,
        reference: discovery::reference(request.r#ref),
        scope,
        exact_scope: exact,
    };
    let selected = source.clone();
    let object = blocking(move || {
        selected
            .exchange
            .open_content(&selected.reference, &selected.scope, selected.exact_scope)
            .map(|(record, _)| record)
    })
    .await?;
    file_preview::universe_link(
        &host,
        source,
        object,
        request.filename.as_deref(),
        actor.map(|Extension(actor)| actor),
        project,
    )
    .map(Json)
}

pub(super) async fn close(
    State(host): State<Host>,
    Path(id): Path<String>,
    project: Option<Extension<ProjectAccessContext>>,
) -> Result<StatusCode, ApiError> {
    file_preview::close_universe_link(
        &host,
        &id,
        project.as_ref().map(|Extension(context)| context),
    )
}
