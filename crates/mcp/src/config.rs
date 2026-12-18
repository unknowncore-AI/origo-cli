use crate::{ConnectionPolicy, McpError, McpSecretRef, McpServerConfig, Result};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::Arc,
};

pub type CredentialResolver = Arc<dyn Fn(&str) -> Result<String> + Send + Sync>;
pub(crate) struct Resolved {
    pub cwd: PathBuf,
    pub env: BTreeMap<String, String>,
    pub headers: HeaderMap,
    pub secrets: Vec<String>,
    pub oauth: Option<crate::oauth::Session>,
}
impl Resolved {
    pub(crate) fn credential_fingerprint(&self) -> String {
        let material = match &self.oauth {
            Some(session) => serde_json::to_vec(&(&self.secrets, &session.identity)),
            None => serde_json::to_vec(&self.secrets),
        }
        .expect("credential identity serializes");
        format!("{:x}", Sha256::digest(material))
    }
}

pub(crate) fn validate(config: &McpServerConfig, workspace: &Path) -> Result<()> {
    if config.server_id.is_empty()
        || config.server_id.len() > 128
        || !config
            .server_id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
    {
        return Err(McpError::Configuration(
            "server_id uses letters, digits, dot, underscore or dash".into(),
        ));
    }
    if config.timeout_ms == 0 {
        return Err(McpError::Configuration(
            "timeout_ms must be positive".into(),
        ));
    }
    if config.protocol_version.as_deref().is_some_and(|v| {
        !matches!(
            v,
            "2026-07-28" | "2025-11-25" | "2025-06-18" | "2025-03-26" | "2024-11-05"
        )
    }) {
        return Err(McpError::Configuration(
            "unsupported protocol_version".into(),
        ));
    }
    if config.transport == "stdio" {
        if config.oauth.is_some() {
            return Err(McpError::Configuration(
                "OAuth is for HTTP MCP; stdio uses env_refs".into(),
            ));
        }
        if config.command.as_ref().is_none_or(|c| c.is_empty())
            || config.url.is_some()
            || !config.headers.is_empty()
            || config.static_headers.as_ref().is_some_and(|headers| !headers.is_empty())
        {
            return Err(McpError::Configuration(
                "stdio requires command and no HTTP URL/headers".into(),
            ));
        }
        cwd(config, workspace)?;
        if config
            .command
            .iter()
            .chain(config.args.iter())
            .any(|v| v.contains('\0'))
        {
            return Err(McpError::Configuration("command/args contain NUL".into()));
        }
    } else if matches!(
        config.transport.as_str(),
        "streamable_http" | "streamable-http"
    ) {
        let url = reqwest::Url::parse(config.url.as_deref().unwrap_or(""))
            .map_err(|_| McpError::Configuration("HTTP transport requires a URL".into()))?;
        if !matches!(url.scheme(), "http" | "https")
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(McpError::Configuration(
                "HTTP URL must have no embedded credentials, query or fragment".into(),
            ));
        }
        if config.command.is_some()
            || !config.args.is_empty()
            || !config.env.is_empty()
            || !config.env_refs.is_empty()
        {
            return Err(McpError::Configuration(
                "HTTP transport cannot include stdio fields".into(),
            ));
        }
    } else {
        return Err(McpError::Configuration(
            "transport must be stdio or streamable_http".into(),
        ));
    }
    for (key, value) in &config.env {
        validate_env(key)?;
        let upper = key.to_ascii_uppercase();
        if [
            "TOKEN",
            "SECRET",
            "PASSWORD",
            "PRIVATE_KEY",
            "API_KEY",
            "CREDENTIAL",
        ]
        .iter()
        .any(|word| upper.contains(word))
        {
            return Err(McpError::Configuration(format!(
                "use env_refs for credential variable {key}"
            )));
        }
        if value.contains('\0') {
            return Err(McpError::Configuration(
                "environment value contains NUL".into(),
            ));
        }
    }
    for (name, reference) in &config.env_refs {
        validate_env(name)?;
        validate_ref(reference)?;
    }
    let mut header_names = BTreeSet::new();
    for name in config.headers.keys().chain(
        config
            .static_headers
            .iter()
            .flat_map(|headers| headers.keys()),
    ) {
        HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| McpError::Configuration("invalid header name".into()))?;
        let lower = name.to_ascii_lowercase();
        if !header_names.insert(lower.clone()) {
            return Err(McpError::Configuration("duplicate HTTP header name".into()));
        }
        if config.oauth.is_some() && lower == "authorization" {
            return Err(McpError::Configuration(
                "OAuth cannot be combined with a static Authorization header".into(),
            ));
        }
        if lower.starts_with("mcp-")
            || matches!(
                lower.as_str(),
                "host"
                    | "accept"
                    | "content-type"
                    | "content-length"
                    | "connection"
                    | "last-event-id"
            )
        {
            return Err(McpError::Configuration(
                "reserved MCP transport header".into(),
            ));
        }
    }
    for reference in config.headers.values() {
        validate_ref(reference)?;
    }
    for value in config.static_headers.iter().flat_map(|headers| headers.values()) {
        HeaderValue::from_str(value)
            .map_err(|_| McpError::Configuration("invalid HTTP header value".into()))?;
    }
    if let Some(oauth) = &config.oauth {
        for url in [
            oauth.issuer.as_deref(),
            oauth.client_metadata_url.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            crate::oauth_discovery::secure_url(url)?;
        }
        if oauth
            .client_id
            .as_ref()
            .is_some_and(|id| id.trim().is_empty())
        {
            return Err(McpError::Configuration(
                "OAuth client_id must not be empty".into(),
            ));
        }
        if oauth.scopes.iter().any(|s| {
            s.is_empty() || s.chars().any(char::is_whitespace) || s.chars().any(char::is_control)
        }) {
            return Err(McpError::Configuration(
                "OAuth scopes are individual nonempty scope names".into(),
            ));
        }
        if let Some(reference) = &oauth.client_secret_ref {
            validate_ref(reference)?;
            if !reference.prefix.is_empty() || oauth.client_id.is_none() {
                return Err(McpError::Configuration("OAuth client_secret_ref requires a pre-registered client_id and an empty prefix".into()));
            }
        }
        if oauth
            .token_endpoint_auth_method
            .as_deref()
            .is_some_and(|method| {
                !matches!(
                    method,
                    "none" | "client_secret_basic" | "client_secret_post"
                )
            })
        {
            return Err(McpError::Configuration(
                "Unsupported OAuth token endpoint authentication method".into(),
            ));
        }
    }
    Ok(())
}

fn validate_env(name: &str) -> Result<()> {
    if name.is_empty()
        || !name
            .bytes()
            .enumerate()
            .all(|(i, c)| c == b'_' || c.is_ascii_alphabetic() || (i > 0 && c.is_ascii_digit()))
    {
        return Err(McpError::Configuration(
            "invalid environment variable name".into(),
        ));
    }
    Ok(())
}
fn validate_ref(reference: &McpSecretRef) -> Result<()> {
    if let Some(name) = reference.reference.strip_prefix("env:") {
        validate_env(name)?;
    } else if !reference.reference.starts_with("connection:") && !reference.reference.starts_with("secret:") {
        return Err(McpError::Configuration(
            "credential reference must be env:NAME, connection:ID or secret:ID".into(),
        ));
    }
    if reference.prefix.contains(['\r', '\n', '\0']) {
        return Err(McpError::Configuration("invalid credential prefix".into()));
    }
    Ok(())
}
fn cwd(config: &McpServerConfig, workspace: &Path) -> Result<PathBuf> {
    let relative = Path::new(&config.cwd);
    if relative.is_absolute() {
        return Err(McpError::Configuration(
            "MCP cwd is relative to the selected workspace".into(),
        ));
    }
    let path = workspace.join(relative).canonicalize()?;
    if !path.starts_with(workspace) || !path.is_dir() {
        return Err(McpError::Configuration(
            "MCP cwd must stay inside the selected workspace".into(),
        ));
    }
    Ok(path)
}
pub(crate) fn resolve_secret(
    reference: &McpSecretRef,
    resolver: &CredentialResolver,
    policy: &ConnectionPolicy,
) -> Result<String> {
    let value = if let Some(name) = reference.reference.strip_prefix("env:") {
        policy.environment_credential(name)?
    } else {
        resolver(&reference.reference)?
    };
    if value.is_empty() {
        return Err(McpError::Configuration(
            "credential reference resolved to an empty value".into(),
        ));
    }
    Ok(value)
}
pub(crate) fn resolve(
    config: &McpServerConfig,
    workspace: &Path,
    resolver: &CredentialResolver,
    policy: &ConnectionPolicy,
) -> Result<Resolved> {
    let mut resolved = Resolved {
        cwd: if config.transport == "stdio" {
            cwd(config, workspace)?
        } else {
            workspace.into()
        },
        env: config.env.clone(),
        headers: HeaderMap::new(),
        secrets: vec![],
        oauth: None,
    };
    for (key, value) in config
        .static_headers
        .iter()
        .flat_map(|headers| headers.iter())
    {
        resolved.headers.insert(
            HeaderName::from_bytes(key.as_bytes()).unwrap(),
            HeaderValue::from_str(value)
                .map_err(|_| McpError::Configuration("invalid HTTP header value".into()))?,
        );
    }
    let mut secret = |reference: &McpSecretRef| -> Result<String> {
        let value = resolve_secret(reference, resolver, policy)?;
        resolved.secrets.push(value.clone());
        Ok(format!("{}{}", reference.prefix, value))
    };
    for (key, reference) in &config.env_refs {
        resolved.env.insert(key.clone(), secret(reference)?);
    }
    for (key, reference) in &config.headers {
        let mut value = HeaderValue::from_str(&secret(reference)?).map_err(|_| {
            McpError::Configuration("resolved credential is not a valid HTTP header".into())
        })?;
        value.set_sensitive(true);
        resolved
            .headers
            .insert(HeaderName::from_bytes(key.as_bytes()).unwrap(), value);
    }
    Ok(resolved)
}
pub(crate) fn fingerprint(config: &McpServerConfig) -> Result<String> {
    let mut binding = config.clone();
    binding.enabled = true;
    binding.label = None;
    binding.timeout_ms = 0;
    binding.package_ref = None;
    Ok(format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&binding)?)
    ))
}
pub(crate) fn redact(value: &mut serde_json::Value, secrets: &[String]) {
    match value {
        serde_json::Value::String(text) => {
            for secret in secrets {
                if !secret.is_empty() {
                    *text = text.replace(secret, "[redacted]");
                }
            }
        }
        serde_json::Value::Array(values) => {
            for value in values {
                redact(value, secrets);
            }
        }
        serde_json::Value::Object(values) => {
            for value in values.values_mut() {
                redact(value, secrets);
            }
        }
        _ => {}
    }
}
