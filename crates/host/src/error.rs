use aros_execution::ExecutionError;
use aros_harness::HarnessError;
use aros_protocol::ErrorInfo;
use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};

pub struct ApiError(pub StatusCode, pub ErrorInfo);

impl ApiError {
    pub fn invalid(message: impl Into<String>) -> Self {
        Self(
            StatusCode::BAD_REQUEST,
            ErrorInfo {
                code: "invalid_request".into(),
                message: message.into(),
                retryable: false,
                details: Default::default(),
            },
        )
    }
}

impl From<HarnessError> for ApiError {
    fn from(error: HarnessError) -> Self {
        if matches!(error, HarnessError::Draining) {
            return Self(
                StatusCode::SERVICE_UNAVAILABLE,
                ErrorInfo {
                    code: "draining".into(),
                    message: error.to_string(),
                    retryable: true,
                    details: Default::default(),
                },
            );
        }
        if let HarnessError::Model {
            code,
            message,
            retryable,
            retry_after_ms,
            mut details,
        } = error
        {
            let status = match code.as_str() {
                "authentication" | "permission_denied" | "quota_exhausted" => {
                    StatusCode::FAILED_DEPENDENCY
                }
                "rate_limited" => StatusCode::TOO_MANY_REQUESTS,
                "timeout" => StatusCode::GATEWAY_TIMEOUT,
                _ => StatusCode::BAD_GATEWAY,
            };
            if let Some(delay) = retry_after_ms {
                details.insert("retry_after_ms".into(), serde_json::json!(delay));
            }
            return Self(
                status,
                ErrorInfo {
                    code,
                    message,
                    retryable,
                    details,
                },
            );
        }
        let (status, code) = match &error {
            HarnessError::NotFound(_) | HarnessError::McpNotFound(_) => {
                (StatusCode::NOT_FOUND, "not_found")
            }
            HarnessError::Conflict(_) => (StatusCode::CONFLICT, "conflict"),
            HarnessError::Configuration(_)
            | HarnessError::InvalidRequest(_)
            | HarnessError::UnsupportedContent(_) => (StatusCode::BAD_REQUEST, "invalid_request"),
            _ => (StatusCode::INTERNAL_SERVER_ERROR, "host_error"),
        };
        let message = if status.is_server_error() {
            tracing::error!(error = %error, "host operation failed");
            "Host operation failed; see the host log".into()
        } else {
            error.to_string()
        };
        Self(
            status,
            ErrorInfo {
                code: code.into(),
                message,
                retryable: false,
                details: Default::default(),
            },
        )
    }
}

impl From<ExecutionError> for ApiError {
    fn from(error: ExecutionError) -> Self {
        if let ExecutionError::SnapshotSourceChanged { path } = &error {
            return Self(
                StatusCode::CONFLICT,
                ErrorInfo {
                    code: "snapshot_source_changed".into(),
                    message: error.to_string(),
                    retryable: true,
                    details: [("path".into(), serde_json::json!(path))].into(),
                },
            );
        }
        let (status, code) = match &error {
            ExecutionError::NotFound(_) => (StatusCode::NOT_FOUND, "not_found"),
            ExecutionError::ParserBusy(_) => (StatusCode::CONFLICT, "parser_busy"),
            ExecutionError::InvalidPath(_)
            | ExecutionError::InvalidExecutionId
            | ExecutionError::EmptyCommand => (StatusCode::BAD_REQUEST, "invalid_request"),
            ExecutionError::ExecutionConflict(_)
            | ExecutionError::FileOperationConflict(_)
            | ExecutionError::VersionConflict { .. }
            | ExecutionError::Unsupervised(_) => (StatusCode::CONFLICT, "conflict"),
            ExecutionError::Unsupported(_) => (StatusCode::NOT_IMPLEMENTED, "unsupported"),
            ExecutionError::Io(e) if e.kind() == std::io::ErrorKind::NotFound => {
                (StatusCode::NOT_FOUND, "not_found")
            }
            ExecutionError::Io(e) if matches!(e.kind(), std::io::ErrorKind::AlreadyExists | std::io::ErrorKind::DirectoryNotEmpty) => {
                (StatusCode::CONFLICT, "conflict")
            }
            ExecutionError::Io(e) if e.kind() == std::io::ErrorKind::InvalidInput => {
                (StatusCode::BAD_REQUEST, "invalid_request")
            }
            ExecutionError::Io(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                (StatusCode::FORBIDDEN, "permission_denied")
            }
            _ => (StatusCode::INTERNAL_SERVER_ERROR, "execution_error"),
        };
        let message = if status.is_server_error() && status != StatusCode::NOT_IMPLEMENTED {
            tracing::error!(error = %error, "execution operation failed");
            "Execution operation failed; see the host log".into()
        } else {
            error.to_string()
        };
        Self(
            status,
            ErrorInfo {
                code: code.into(),
                message,
                retryable: matches!(error, ExecutionError::ParserBusy(_)),
                ..Default::default()
            },
        )
    }
}

pub async fn execution_blocking<T: Send + 'static>(
    work: impl FnOnce() -> aros_execution::Result<T> + Send + 'static,
) -> Result<T, ApiError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| ApiError::from(ExecutionError::Io(std::io::Error::other(error))))?
        .map_err(ApiError::from)
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(self.1)).into_response()
    }
}

pub async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> aros_harness::Result<T> + Send + 'static,
) -> Result<T, ApiError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| ApiError::from(HarnessError::Io(std::io::Error::other(error))))?
        .map_err(ApiError::from)
}

/// Encode potentially large retained context away from the HTTP executor.
/// Commands are already committed before this transport-only conversion.
pub async fn json_response<T: serde::Serialize + Send + 'static>(
    value: T,
) -> Result<Response, ApiError> {
    blocking(move || Ok(Json(value).into_response())).await
}

/// Keep database decoding and response encoding in one blocking task when the
/// caller does not need to act on the domain result before sending it.
pub async fn blocking_json<T: serde::Serialize + 'static>(
    work: impl FnOnce() -> aros_harness::Result<T> + Send + 'static,
) -> Result<Response, ApiError> {
    blocking(move || work().map(|value| Json(value).into_response())).await
}

pub async fn execution_json<T: serde::Serialize + 'static>(
    work: impl FnOnce() -> aros_execution::Result<T> + Send + 'static,
) -> Result<Response, ApiError> {
    execution_blocking(move || work().map(|value| Json(value).into_response())).await
}
