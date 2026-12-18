use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TlsMode {
    #[serde(rename = "disable")]
    Disable,
    #[serde(rename = "verify-full", alias = "verify_full")]
    VerifyFull,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PostgresConfig {
    /// An environment variable name. Its value never belongs in public state.
    pub connection_ref: String,
    pub tls_mode: TlsMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls_ca_file: Option<PathBuf>,
    #[serde(default = "connect_timeout")]
    pub connect_timeout_ms: u64,
    #[serde(default = "operation_timeout")]
    pub operation_timeout_ms: u64,
}
fn connect_timeout() -> u64 {
    5000
}
fn operation_timeout() -> u64 {
    30000
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BackendConfig {
    #[default]
    Sqlite,
    Postgres(PostgresConfig),
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreConfig {
    #[serde(flatten)]
    pub backend: BackendConfig,
    /// Derived by the deployment from its authenticated tenant identity. Each
    /// domain appends its fixed suffix before opening a database connection.
    #[serde(default)]
    pub namespace: String,
}

impl StoreConfig {
    pub fn domain(&self, suffix: &str) -> Self {
        let mut config = self.clone();
        config.namespace = format!("{}_{}", self.namespace, suffix);
        config
    }
}
