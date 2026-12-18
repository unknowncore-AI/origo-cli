use crate::{
    error::{json_response, ApiError},
    Host,
};
use aros_protocol::EmbeddingRequest;
use axum::{extract::State, response::Response, Json};

pub async fn execute(
    State(host): State<Host>,
    Json(request): Json<EmbeddingRequest>,
) -> Result<Response, ApiError> {
    host.validate_user(&request.scope.user_id)?;
    let response = host.harness.embeddings(request).await?;
    json_response(response).await
}
