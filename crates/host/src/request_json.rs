//! Decode large native messages on blocking workers without changing JSON HTTP semantics.
use crate::error::ApiError;
use axum::{
    body::Bytes,
    extract::{rejection::MissingJsonContentType, FromRequest, Request},
    http::header,
    response::{IntoResponse, Response},
    Json,
};
use serde::de::DeserializeOwned;

pub struct RequestJson<T>(pub T);

impl<S, T> FromRequest<S> for RequestJson<T>
where
    S: Send + Sync,
    T: DeserializeOwned + Send + 'static,
{
    type Rejection = Response;

    async fn from_request(request: Request, state: &S) -> Result<Self, Self::Rejection> {
        let is_json = request
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<mime_guess::Mime>().ok())
            .is_some_and(|mime| {
                mime.type_() == "application"
                    && (mime.subtype() == "json"
                        || mime.suffix().is_some_and(|suffix| suffix == "json"))
            });
        if !is_json {
            return Err(MissingJsonContentType::default().into_response());
        }
        // Bytes uses the existing route/body limit and yields while receiving.
        // Json::from_bytes preserves Axum's syntax, data-path and trailing-data
        // errors, while the actual decoding no longer occupies the HTTP worker.
        let bytes = Bytes::from_request(request, state)
            .await
            .map_err(IntoResponse::into_response)?;
        tokio::task::spawn_blocking(move || Json::<T>::from_bytes(&bytes))
            .await
            .map_err(|error| {
                ApiError::from(aros_harness::HarnessError::Io(std::io::Error::other(error)))
                    .into_response()
            })?
            .map(|Json(value)| Self(value))
            .map_err(IntoResponse::into_response)
    }
}
