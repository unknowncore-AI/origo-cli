//! MCP protected-resource/issuer discovery. This client never carries MCP
//! credentials and never follows redirects to another endpoint.
use crate::{ConnectionPolicy, McpError, Result};
use reqwest::{header::HeaderMap, Client, Url};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub(crate) fn invalid(message: &str) -> McpError {
    McpError::OAuth(message.into())
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct Challenge {
    pub resource_metadata: Option<String>,
    pub scopes: Vec<String>,
    pub error: Option<String>,
}

/// Split auth parameters outside quoted strings, including multiple schemes.
/// Only the Bearer challenge is relevant; untrusted descriptions are discarded.
pub(crate) fn challenge(headers: &HeaderMap) -> Result<Challenge> {
    let mut found = Challenge::default();
    for header in headers.get_all("www-authenticate") {
        let raw = header
            .to_str()
            .map_err(|_| invalid("Invalid WWW-Authenticate header"))?;
        let mut quoted = false;
        let mut escaped = false;
        let mut start = 0;
        let mut pieces = Vec::new();
        for (i, c) in raw.char_indices() {
            if escaped {
                escaped = false;
                continue;
            }
            if quoted && c == '\\' {
                escaped = true;
                continue;
            }
            if c == '"' {
                quoted = !quoted;
            }
            if c == ',' && !quoted {
                pieces.push(&raw[start..i]);
                start = i + 1;
            }
        }
        if quoted || escaped {
            return Err(invalid("Malformed WWW-Authenticate quoted value"));
        }
        pieces.push(&raw[start..]);
        let mut bearer = false;
        for piece in pieces {
            let mut part = piece.trim();
            if let Some((scheme, rest)) = part.split_once(char::is_whitespace) {
                if !scheme.contains('=') && !rest.trim_start().starts_with('=') {
                    bearer = scheme.eq_ignore_ascii_case("bearer");
                    part = rest.trim();
                }
            } else if !part.contains('=') {
                bearer = part.eq_ignore_ascii_case("bearer");
                continue;
            }
            if !bearer {
                continue;
            }
            let Some((key, value)) = part.split_once('=') else {
                continue;
            };
            let value = value.trim();
            let value = if value.starts_with('"') && value.ends_with('"') && value.len() >= 2 {
                let mut text = String::new();
                let mut escape = false;
                for c in value[1..value.len() - 1].chars() {
                    if escape {
                        text.push(c);
                        escape = false;
                    } else if c == '\\' {
                        escape = true;
                    } else {
                        text.push(c);
                    }
                }
                text
            } else {
                value.to_owned()
            };
            match key.trim().to_ascii_lowercase().as_str() {
                "resource_metadata" => found.resource_metadata = Some(value),
                "scope" => found.scopes = scopes(&value),
                "error" if matches!(value.as_str(), "invalid_token" | "insufficient_scope") => {
                    found.error = Some(value)
                }
                _ => (),
            }
        }
    }
    Ok(found)
}
pub(crate) fn scopes(value: &str) -> Vec<String> {
    value.split_ascii_whitespace().map(str::to_owned).collect()
}
pub(crate) fn union_scopes(groups: impl IntoIterator<Item = Vec<String>>) -> Vec<String> {
    groups
        .into_iter()
        .flatten()
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect()
}

pub(crate) fn secure_url(value: &str) -> Result<Url> {
    let url = Url::parse(value).map_err(|_| invalid("OAuth endpoint is not a valid URL"))?;
    let loopback = url.host_str().is_some_and(|host| {
        host.eq_ignore_ascii_case("localhost")
            || host
                .trim_matches(['[', ']'])
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
    });
    if (url.scheme() != "https" && !(url.scheme() == "http" && loopback))
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err(invalid("OAuth URLs require HTTPS without inline credentials or fragments; HTTP is allowed only for loopback development"));
    }
    Ok(url)
}
pub(crate) fn resource_uri(value: &str) -> Result<String> {
    let mut url = secure_url(value)?;
    if url.query().is_some() {
        return Err(invalid("MCP OAuth resource cannot contain a query"));
    }
    if url.path() == "/" {
        url.set_path("");
        return Ok(url.to_string().trim_end_matches('/').into());
    }
    Ok(url.into())
}
pub(crate) fn client(policy: &ConnectionPolicy) -> Result<Client> {
    policy.http_client(Client::builder().timeout(std::time::Duration::from_secs(20)))
}
pub(crate) async fn body(mut response: reqwest::Response) -> Result<Value> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| invalid("OAuth response disconnected"))?
    {
        if bytes.len() + chunk.len() > 256 * 1024 {
            return Err(invalid("OAuth metadata/token response exceeds 256 KiB"));
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(|_| invalid("OAuth response is not valid JSON"))
}
async fn metadata(client: &Client, policy: &ConnectionPolicy, url: Url) -> Result<Option<Value>> {
    let response = policy.send(client, client.get(url)).await?;
    if matches!(response.status().as_u16(), 404 | 405) {
        return Ok(None);
    }
    if !response.status().is_success() {
        return Err(invalid("OAuth metadata endpoint rejected the request"));
    }
    body(response).await.map(Some)
}
fn well_known(issuer: &Url, suffix: &str, append: bool) -> Url {
    let mut url = issuer.clone();
    let path = issuer.path().trim_end_matches('/');
    url.set_path(&if append {
        format!("{path}/.well-known/{suffix}")
    } else {
        format!("/.well-known/{suffix}{path}")
    });
    url.set_query(None);
    url
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Discovery {
    pub resource: String,
    pub issuer: String,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    pub registration_endpoint: Option<String>,
    pub client_metadata_supported: bool,
    pub issuer_in_response: bool,
    pub auth_methods: Vec<String>,
    pub scopes: Vec<String>,
}
pub(crate) async fn discover(
    client: &Client,
    policy: &ConnectionPolicy,
    endpoint: &str,
    selected_issuer: Option<&str>,
    saved_challenge: Option<&Challenge>,
) -> Result<Discovery> {
    let endpoint = secure_url(endpoint)?;
    let response = policy.send(client, client.get(endpoint.clone())).await?;
    let mut challenged = challenge(response.headers())?;
    if let Some(saved) = saved_challenge {
        if challenged.resource_metadata.is_none() {
            challenged.resource_metadata = saved.resource_metadata.clone();
        }
        challenged.scopes = union_scopes([challenged.scopes, saved.scopes.clone()]);
    }
    drop(response);
    let candidates = if let Some(url) = &challenged.resource_metadata {
        vec![secure_url(url)?]
    } else {
        let mut values = vec![well_known(&endpoint, "oauth-protected-resource", false)];
        if endpoint.path() != "/" {
            let mut root = endpoint.clone();
            root.set_path("/");
            values.push(well_known(&root, "oauth-protected-resource", false));
        }
        values
    };
    let mut protected = None;
    for url in candidates {
        if let Some(value) = metadata(client, policy, url).await? {
            protected = Some(value);
            break;
        }
    }
    let protected=protected.ok_or_else(||invalid("MCP server publishes no protected resource metadata; configure a server with OAuth discovery"))?;
    let resource = resource_uri(
        protected["resource"]
            .as_str()
            .ok_or_else(|| invalid("Protected resource metadata omitted resource"))?,
    )?;
    let target = Url::parse(&resource).unwrap();
    let prefix = target.path().trim_end_matches('/');
    if target.origin() != endpoint.origin()
        || !(endpoint.path() == target.path()
            || prefix.is_empty()
            || endpoint.path().starts_with(&format!("{prefix}/")))
    {
        return Err(invalid(
            "Protected resource metadata belongs to a different MCP resource",
        ));
    }
    let issuers = protected["authorization_servers"]
        .as_array()
        .ok_or_else(|| invalid("Protected resource metadata omitted authorization_servers"))?;
    let issuer = selected_issuer
        .or_else(|| issuers.first().and_then(Value::as_str))
        .ok_or_else(|| invalid("Protected resource metadata has no authorization server"))?;
    if !issuers.iter().any(|v| v.as_str() == Some(issuer)) {
        return Err(invalid(
            "Configured issuer is not advertised by this MCP resource",
        ));
    }
    let issuer_url = secure_url(issuer)?;
    if issuer_url.query().is_some() {
        return Err(invalid("OAuth issuer cannot contain a query"));
    }
    let mut candidates = vec![
        well_known(&issuer_url, "oauth-authorization-server", false),
        well_known(&issuer_url, "openid-configuration", false),
    ];
    if issuer_url.path() != "/" {
        candidates.push(well_known(&issuer_url, "openid-configuration", true));
    }
    let mut authorization = None;
    for url in candidates {
        if let Some(value) = metadata(client, policy, url).await? {
            authorization = Some(value);
            break;
        }
    }
    let metadata = authorization
        .ok_or_else(|| invalid("Authorization server publishes no OAuth/OIDC metadata"))?;
    if metadata["issuer"].as_str() != Some(issuer) {
        return Err(invalid(
            "Authorization server metadata issuer does not match its discovery identifier",
        ));
    }
    if !metadata["code_challenge_methods_supported"]
        .as_array()
        .is_some_and(|values| values.iter().any(|v| v == "S256"))
    {
        return Err(invalid(
            "Authorization server must advertise S256 PKCE support",
        ));
    }
    if metadata
        .get("response_types_supported")
        .is_some_and(|v| !v.as_array().is_some_and(|a| a.iter().any(|v| v == "code")))
    {
        return Err(invalid(
            "Authorization server does not support authorization-code responses",
        ));
    }
    let field = |name| -> Result<String> {
        let value = metadata[name]
            .as_str()
            .ok_or_else(|| invalid("Authorization server metadata omitted an endpoint"))?;
        secure_url(value)?;
        Ok(value.into())
    };
    let registration_endpoint = metadata
        .get("registration_endpoint")
        .map(|_| field("registration_endpoint"))
        .transpose()?;
    let supported = |name| {
        metadata[name]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    };
    Ok(Discovery {
        resource,
        issuer: issuer.into(),
        authorization_endpoint: field("authorization_endpoint")?,
        token_endpoint: field("token_endpoint")?,
        registration_endpoint,
        client_metadata_supported: metadata["client_id_metadata_document_supported"] == true,
        issuer_in_response: metadata["authorization_response_iss_parameter_supported"] == true,
        auth_methods: {
            let methods = supported("token_endpoint_auth_methods_supported");
            // RFC 8414 section 2: omission defaults to client_secret_basic.
            if methods.is_empty() {
                vec!["client_secret_basic".into()]
            } else {
                methods
            }
        },
        scopes: if challenged.scopes.is_empty() {
            protected["scopes_supported"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default()
        } else {
            challenged.scopes
        },
    })
}
