use aros_protocol::ErrorInfo;

#[derive(Debug, thiserror::Error)]
pub enum HarnessError {
    #[error("database error: {0}")]
    Database(#[from] aros_storage::Error),
    #[error("invalid persisted data: {0}")]
    Json(#[from] serde_json::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("run not found: {0}")]
    NotFound(String),
    #[error("MCP object not found: {0}")]
    McpNotFound(String),
    #[error("conflict: {0}")]
    Conflict(String),
    #[error("Harness is draining")]
    Draining,
    #[error("configuration incomplete: {0}")]
    Configuration(String),
    #[error("invalid request: {0}")]
    InvalidRequest(String),
    #[error("provider request failed: {0}")]
    Provider(String),
    #[error("model request failed ({code}): {message}")]
    Model {
        code: String,
        message: String,
        retryable: bool,
        retry_after_ms: Option<u64>,
        details: std::collections::BTreeMap<String, serde_json::Value>,
    },
    #[error("unsupported provider content: {0}")]
    UnsupportedContent(String),
    #[error("execution error: {0}")]
    Execution(String),
    #[error("harness database is already owned by another process")]
    AlreadyOpen,
    #[error("harness lock was poisoned")]
    LockPoisoned,
}

pub type Result<T> = std::result::Result<T, HarnessError>;

impl From<rusqlite::Error> for HarnessError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Database(error.into())
    }
}

impl From<aros_execution::ExecutionError> for HarnessError {
    fn from(error: aros_execution::ExecutionError) -> Self {
        use aros_execution::ExecutionError;
        let message = error.to_string();
        match error {
            ExecutionError::NotFound(id) => Self::NotFound(id),
            ExecutionError::InvalidPath(_)
            | ExecutionError::InvalidExecutionId
            | ExecutionError::EmptyCommand => Self::InvalidRequest(message),
            ExecutionError::Io(error) if error.kind() == std::io::ErrorKind::InvalidInput => {
                Self::InvalidRequest(message)
            }
            ExecutionError::ExecutionConflict(_)
            | ExecutionError::FileOperationConflict(_)
            | ExecutionError::VersionConflict { .. }
            | ExecutionError::Unsupervised(_) => Self::Conflict(message),
            _ => Self::Execution(message),
        }
    }
}

impl HarnessError {
    pub(crate) fn info(&self) -> ErrorInfo {
        if let Self::Model {
            code,
            message,
            retryable,
            retry_after_ms,
            details,
        } = self
        {
            let mut details = details.clone();
            if let Some(delay) = retry_after_ms {
                details.insert("retry_after_ms".into(), serde_json::json!(delay));
            }
            return ErrorInfo {
                code: code.clone(),
                message: message.clone(),
                retryable: *retryable,
                details,
            };
        }
        let (code, retryable) = match self {
            Self::Draining => ("draining", true),
            Self::Configuration(_) => ("configuration_incomplete", true),
            Self::Provider(_) => ("model_request_failed", true),
            Self::UnsupportedContent(_) => ("unsupported_content", false),
            Self::InvalidRequest(_) => ("invalid_request", false),
            Self::McpNotFound(_) => ("mcp_not_found", false),
            Self::Execution(_) => ("execution_failed", true),
            _ => ("harness_error", true),
        };
        ErrorInfo {
            code: code.into(),
            message: self.to_string(),
            retryable,
            details: Default::default(),
        }
    }
}
