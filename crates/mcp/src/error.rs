use aros_protocol::ErrorInfo;
use serde_json::Value;

#[derive(Debug, thiserror::Error)]
pub enum McpError {
    #[error("invalid MCP configuration: {0}")]
    Configuration(String),
    #[error("MCP object not found: {0}")]
    NotFound(String),
    #[error("MCP conflict: {0}")]
    Conflict(String),
    #[error("MCP transport: {0}")]
    Transport(String),
    #[error("MCP protocol: {0}")]
    Protocol(String),
    #[error("MCP peer error {code}: {message}")]
    Rpc {
        code: i64,
        message: String,
        data: Value,
    },
    #[error("MCP HTTP status {status}")]
    Http { status: u16 },
    #[error("MCP server {server_id} requires OAuth authorization")]
    AuthorizationRequired { server_id: String },
    #[error("MCP OAuth: {0}")]
    OAuth(String),
    #[error("MCP store: {0}")]
    Database(#[from] rusqlite::Error),
    #[error("MCP I/O: {0}")]
    Io(#[from] std::io::Error),
    #[error("MCP JSON: {0}")]
    Json(#[from] serde_json::Error),
}
pub type Result<T> = std::result::Result<T, McpError>;
impl McpError {
    pub fn info(&self) -> ErrorInfo {
        let code = match self {
            Self::Configuration(_) => "mcp_configuration",
            Self::NotFound(_) => "mcp_not_found",
            Self::Conflict(_) => "mcp_conflict",
            Self::Transport(_) | Self::Http { .. } => "mcp_disconnected",
            Self::Rpc { .. } => "mcp_rpc_error",
            Self::AuthorizationRequired { .. } => "mcp_authorization_required",
            Self::OAuth(_) => "mcp_oauth_error",
            _ => "mcp_error",
        };
        ErrorInfo {
            code: code.into(),
            message: self.to_string(),
            retryable: false,
            details: match self {
                Self::AuthorizationRequired { server_id } => {
                    [("server_id".into(), serde_json::json!(server_id))].into()
                }
                _ => Default::default(),
            },
        }
    }
    pub(crate) fn modern(&self) -> bool {
        matches!(
            self,
            Self::Rpc {
                code: -32020..=-32017,
                ..
            } | Self::Rpc {
                code: -32022..=-32021,
                ..
            }
        )
    }
}
