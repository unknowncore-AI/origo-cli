//! One OAuth grant per tenant/server binding, in the existing private MCP store.
//! Exchange locks never span a human authorization or a remote tool operation.
use base64::{
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
    Engine,
};
use chrono::{SecondsFormat, Utc};
use reqwest::{
    header::{HeaderValue, AUTHORIZATION},
    Client, RequestBuilder, Response,
};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use crate::oauth_discovery::{self as discovery, invalid, Challenge, Discovery};
use crate::{
    config, store::Store, ConnectionPolicy, CredentialResolver, McpError, McpOAuthCallback,
    McpOAuthConfig, McpOAuthStatus, McpServerConfig, Result,
};

const PENDING_SECONDS: i64 = 600;
fn now() -> i64 {
    Utc::now().timestamp()
}
fn timestamp(seconds: i64) -> Option<String> {
    chrono::DateTime::from_timestamp(seconds, 0)
        .map(|t| t.to_rfc3339_opts(SecondsFormat::Secs, true))
}
fn required(id: &str) -> McpError {
    McpError::AuthorizationRequired {
        server_id: id.into(),
    }
}
fn random() -> Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|_| invalid("Secure OAuth randomness unavailable"))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}
pub(crate) fn digest(value: &str) -> String {
    format!("{:x}", Sha256::digest(value.as_bytes()))
}

#[derive(Clone, Serialize, Deserialize)]
struct Registration {
    id: String,
    secret: Option<String>,
    method: String,
    redirect_uri: String,
}
#[derive(Clone, Serialize, Deserialize)]
struct Token {
    access: String,
    refresh: Option<String>,
    expires_at: Option<i64>,
    scopes: Vec<String>,
}
#[derive(Clone, Serialize, Deserialize)]
struct Pending {
    state_hash: String,
    browser: String,
    verifier: String,
    redirect_uri: String,
    authorization_url: String,
    expires_at: i64,
    exchanging: bool,
    scopes: Vec<String>,
    #[serde(default)]
    launch_ticket: Option<String>,
    #[serde(default)]
    launched: bool,
}
#[derive(Clone, Serialize, Deserialize)]
struct Record {
    binding: String,
    grant_id: String,
    discovery: Option<Discovery>,
    client: Option<Registration>,
    token: Option<Token>,
    pending: Option<Pending>,
    challenge: Challenge,
    error: Option<aros_protocol::ErrorInfo>,
}
impl Record {
    fn new(binding: String) -> Self {
        Self {
            binding,
            grant_id: uuid::Uuid::new_v4().to_string(),
            discovery: None,
            client: None,
            token: None,
            pending: None,
            challenge: Challenge::default(),
            error: None,
        }
    }
}

pub(crate) struct Manager {
    store: Arc<Store>,
    resolver: CredentialResolver,
    client: Client,
    policy: ConnectionPolicy,
    locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}
#[derive(Clone)]
pub(crate) struct Session {
    manager: Arc<Manager>,
    config: McpServerConfig,
    pub identity: String,
}
impl Manager {
    pub fn new(
        store: Arc<Store>,
        resolver: CredentialResolver,
        policy: ConnectionPolicy,
    ) -> Result<Self> {
        Ok(Self {
            store,
            resolver,
            client: discovery::client(&policy)?,
            policy,
            locks: Mutex::new(HashMap::new()),
        })
    }
    fn lock(&self, id: &str) -> Result<Arc<tokio::sync::Mutex<()>>> {
        Ok(self
            .locks
            .lock()
            .map_err(|_| invalid("OAuth exchange lock poisoned"))?
            .entry(id.into())
            .or_default()
            .clone())
    }
    fn read(&self, config: &McpServerConfig) -> Result<Record> {
        let binding = config::fingerprint(config)?;
        let body: Option<String> = self
            .store
            .db()?
            .query_row(
                "SELECT body FROM mcp_oauth WHERE server_id=?1",
                [&config.server_id],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(body) = body {
            let row: Record = serde_json::from_str(&body)?;
            if row.binding == binding {
                return Ok(row);
            }
        }
        Ok(Record::new(binding))
    }
    fn save(&self, id: &str, row: &Record) -> Result<()> {
        self.store.db()?.execute("INSERT INTO mcp_oauth(server_id,body) VALUES (?1,?2) ON CONFLICT(server_id) DO UPDATE SET body=excluded.body",params![id,serde_json::to_string(row)?])?;
        Ok(())
    }
    pub fn status(&self, config: &McpServerConfig) -> Result<McpOAuthStatus> {
        if config.oauth.is_none() {
            return Ok(McpOAuthStatus {
                server_id: config.server_id.clone(),
                state: "disabled".into(),
                ..Default::default()
            });
        }
        let row = self.read(config)?;
        let pending = row
            .pending
            .as_ref()
            .filter(|p| p.expires_at > now() && !p.exchanging);
        let token = row.token.as_ref();
        let scopes = token.map(|t| t.scopes.clone()).unwrap_or_default();
        let state = if pending.is_some() {
            "authorizing"
        } else if row
            .error
            .as_ref()
            .is_some_and(|e| e.code == "mcp_authorization_required")
        {
            "authorization_required"
        } else if row.error.is_some() && token.is_some() {
            "refresh_failed"
        } else if token.is_some_and(|t| {
            t.expires_at.is_none_or(|expiry| expiry > now()) || t.refresh.is_some()
        }) && row.challenge.scopes.iter().all(|s| scopes.contains(s))
        {
            "authorized"
        } else {
            "authorization_required"
        };
        Ok(McpOAuthStatus {
            server_id: config.server_id.clone(),
            state: state.into(),
            issuer: row.discovery.as_ref().map(|d| d.issuer.clone()),
            resource: row.discovery.as_ref().map(|d| d.resource.clone()),
            scopes,
            expires_at: token.and_then(|t| t.expires_at).and_then(timestamp),
            authorization_url: pending.map(|p| p.authorization_url.clone()),
            authorization_expires_at: pending.and_then(|p| timestamp(p.expires_at)),
            error: row.error,
            ..Default::default()
        })
    }
    pub fn session(self: &Arc<Self>, config: &McpServerConfig) -> Result<Session> {
        let row = self.read(config)?;
        if row.token.is_none() {
            return Err(required(&config.server_id));
        }
        Ok(Session {
            manager: self.clone(),
            config: config.clone(),
            identity: format!("oauth:{}:{}", row.binding, row.grant_id),
        })
    }
    pub async fn clear(&self, config: &McpServerConfig) -> Result<McpOAuthStatus> {
        let lock = self.lock(&config.server_id)?;
        let _guard = lock.lock().await;
        let mut row = self.read(config)?;
        row.token = None;
        row.pending = None;
        row.error = None;
        // Keep the issuer/client binding and grant family. Re-authorizing this
        // same connection may restore remote Tasks; token values are not IDs.
        self.save(&config.server_id, &row)?;
        self.status(config)
    }
    pub async fn begin(
        &self,
        config: &McpServerConfig,
        redirect_uri: &str,
        browser: &str,
    ) -> Result<McpOAuthStatus> {
        let settings = config
            .oauth
            .as_ref()
            .ok_or_else(|| invalid("OAuth is not configured for this server"))?;
        discovery::secure_url(redirect_uri)?;
        let lock = self.lock(&config.server_id)?;
        let _guard = lock.lock().await;
        let mut row = self.read(config)?;
        if row.pending.as_ref().is_some_and(|p| {
            p.browser == browser
                && p.redirect_uri == redirect_uri
                && p.expires_at > now()
                && !p.exchanging
        }) {
            return self.status(config);
        }
        let discovered = discovery::discover(
            &self.client,
            &self.policy,
            config.url.as_deref().unwrap(),
            settings.issuer.as_deref(),
            Some(&row.challenge),
        )
        .await?;
        if row
            .discovery
            .as_ref()
            .is_some_and(|d| d.issuer != discovered.issuer)
        {
            if settings.client_id.is_some() {
                return Err(invalid("This pre-registered client belongs to another issuer; update its explicit configuration"));
            }
            row = Record::new(row.binding.clone());
        }
        let registration = self
            .register(settings, &discovered, row.client.as_ref(), redirect_uri)
            .await?;
        let scopes = discovery::union_scopes([
            discovered.scopes.clone(),
            settings.scopes.clone(),
            row.token
                .as_ref()
                .map(|t| t.scopes.clone())
                .unwrap_or_default(),
            row.challenge.scopes.clone(),
        ]);
        let state = random()?;
        let verifier = random()?;
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        let mut url = discovery::secure_url(&discovered.authorization_endpoint)?;
        let owned = [
            "client_id",
            "redirect_uri",
            "response_type",
            "state",
            "code_challenge",
            "code_challenge_method",
            "scope",
            "resource",
        ];
        let pairs: Vec<_> = url
            .query_pairs()
            .filter(|(k, _)| !owned.contains(&k.as_ref()))
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        url.set_query(None);
        url.query_pairs_mut()
            .extend_pairs(pairs)
            .append_pair("response_type", "code")
            .append_pair("client_id", &registration.id)
            .append_pair("redirect_uri", redirect_uri)
            .append_pair("state", &state)
            .append_pair("code_challenge", &challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("resource", &discovered.resource);
        if !scopes.is_empty() {
            url.query_pairs_mut()
                .append_pair("scope", &scopes.join(" "));
        }
        row.pending = Some(Pending {
            state_hash: digest(&state),
            browser: browser.into(),
            verifier,
            redirect_uri: redirect_uri.into(),
            authorization_url: url.into(),
            expires_at: now() + PENDING_SECONDS,
            exchanging: false,
            scopes,
            launch_ticket: Some(random()?),
            launched: false,
        });
        row.client = Some(registration);
        row.discovery = Some(discovered);
        row.error = None;
        self.save(&config.server_id, &row)?;
        self.status(config)
    }
    pub fn launch_ticket(&self, config: &McpServerConfig, browser: &str) -> Result<Option<String>> {
        Ok(self
            .read(config)?
            .pending
            .filter(|p| p.browser == browser && p.expires_at > now() && !p.exchanging)
            .and_then(|p| p.launch_ticket))
    }
    fn pending_owner(&self, value: &str, launch: bool) -> Result<Option<String>> {
        if value.len() > 256 {
            return Ok(None);
        }
        let (sql, value) = if launch {
            ("SELECT server_id FROM mcp_oauth WHERE json_extract(body,'$.pending.launch_ticket')=?1",value.to_owned())
        } else {
            ("SELECT server_id FROM mcp_oauth WHERE json_extract(body,'$.pending.state_hash')=?1",digest(value))
        };
        Ok(self
            .store
            .db()?
            .query_row(sql, [value], |row| row.get(0))
            .optional()?)
    }
    pub fn matches_launch(&self, ticket: &str) -> Result<bool> {
        let Some(id) = self.pending_owner(ticket, true)? else {
            return Ok(false);
        };
        let row = self.read(&self.store.config(&id)?)?;
        Ok(row.pending.is_some_and(|p| {
            p.launch_ticket.as_deref() == Some(ticket) && p.expires_at > now() && !p.exchanging
        }))
    }
    pub fn matches_external_callback(&self, state: &str, browser: &str) -> Result<bool> {
        let Some(id) = self.pending_owner(state, false)? else {
            return Ok(false);
        };
        let row = self.read(&self.store.config(&id)?)?;
        Ok(row.pending.is_some_and(|p| {
            p.launched && p.browser == browser && p.expires_at > now() && !p.exchanging
        }))
    }
    pub async fn launch(&self, ticket: &str, browser: &str) -> Result<String> {
        let id = self
            .pending_owner(ticket, true)?
            .ok_or_else(|| invalid("OAuth launch link is expired or already used"))?;
        let lock = self.lock(&id)?;
        let _guard = lock.lock().await;
        let config = self.store.config(&id)?;
        let mut row = self.read(&config)?;
        let pending = row
            .pending
            .as_mut()
            .filter(|p| {
                p.launch_ticket.as_deref() == Some(ticket) && p.expires_at > now() && !p.exchanging
            })
            .ok_or_else(|| invalid("OAuth launch link is expired or already used"))?;
        pending.browser = browser.into();
        pending.launch_ticket = None;
        pending.launched = true;
        let url = pending.authorization_url.clone();
        self.save(&id, &row)?;
        Ok(url)
    }
    async fn register(
        &self,
        settings: &McpOAuthConfig,
        discovery: &Discovery,
        saved: Option<&Registration>,
        redirect_uri: &str,
    ) -> Result<Registration> {
        if let Some(id) = &settings.client_id {
            let method = settings
                .token_endpoint_auth_method
                .clone()
                .unwrap_or_else(|| {
                    if settings.client_secret_ref.is_some() {
                        "client_secret_basic"
                    } else {
                        "none"
                    }
                    .into()
                });
            supported_method(discovery, &method)?;
            return Ok(Registration {
                id: id.clone(),
                secret: None,
                method,
                redirect_uri: redirect_uri.into(),
            });
        }
        if let Some(url) = settings
            .client_metadata_url
            .as_ref()
            .filter(|_| discovery.client_metadata_supported)
        {
            let url = discovery::secure_url(url)?;
            if url.scheme() != "https" || url.path() == "/" {
                return Err(invalid(
                    "Client metadata identifier must be an HTTPS URL with a path",
                ));
            }
            supported_method(discovery, "none")?;
            return Ok(Registration {
                id: url.into(),
                secret: None,
                method: "none".into(),
                redirect_uri: redirect_uri.into(),
            });
        }
        if let Some(saved) = saved.filter(|c| c.redirect_uri == redirect_uri) {
            return Ok(saved.clone());
        }
        let url=discovery.registration_endpoint.as_ref().ok_or_else(||invalid("Authorization server requires a pre-registered client_id or a supported client metadata URL"))?;
        let requested_method = ["none", "client_secret_basic", "client_secret_post"]
            .into_iter()
            .find(|method| supported_method(discovery, method).is_ok())
            .ok_or_else(|| {
                invalid("Dynamic registration has no supported token authentication method")
            })?;
        let redirect = discovery::secure_url(redirect_uri)?;
        let local = redirect.host_str().is_some_and(|h| {
            h.eq_ignore_ascii_case("localhost")
                || h.trim_matches(['[', ']'])
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
        });
        let request = self.client.post(url).json(&json!({"client_name":"Agentic Research OS","redirect_uris":[redirect_uri],"grant_types":["authorization_code","refresh_token"],"response_types":["code"],"token_endpoint_auth_method":requested_method,"application_type":if local {"native"}else{"web"}}));
        let response = self.policy.send(&self.client, request).await?;
        if !response.status().is_success() {
            return Err(invalid("Dynamic client registration was rejected; configure the server's pre-registered client information"));
        }
        let value = discovery::body(response).await?;
        let id = value["client_id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| invalid("Client registration omitted client_id"))?;
        let method = value["token_endpoint_auth_method"]
            .as_str()
            .unwrap_or(requested_method);
        supported_method(discovery, method)?;
        let secret = value["client_secret"].as_str().map(str::to_owned);
        if method != "none" && secret.is_none() {
            return Err(invalid("Client registration omitted its required secret"));
        }
        Ok(Registration {
            id: id.into(),
            secret,
            method: method.into(),
            redirect_uri: redirect_uri.into(),
        })
    }
    pub async fn complete(
        &self,
        callback: McpOAuthCallback,
        browser: &str,
    ) -> Result<McpOAuthStatus> {
        let state_hash = digest(&callback.state);
        let id:Option<String>=self.store.db()?.query_row("SELECT server_id FROM mcp_oauth WHERE json_extract(body,'$.pending.state_hash')=?1",[&state_hash],|r|r.get(0)).optional()?;
        let id = id.ok_or_else(|| {
            invalid("OAuth callback is expired or belongs to another browser/user")
        })?;
        let lock = self.lock(&id)?;
        let _guard = lock.lock().await;
        let config = self.store.config(&id)?;
        let mut row = self.read(&config)?;
        let pending = row
            .pending
            .as_ref()
            .filter(|p| {
                p.state_hash == state_hash
                    && p.browser == browser
                    && p.expires_at > now()
                    && !p.exchanging
            })
            .cloned()
            .ok_or_else(|| {
                invalid("OAuth callback is expired or belongs to another browser/user")
            })?;
        let discovery = row
            .discovery
            .as_ref()
            .ok_or_else(|| invalid("OAuth discovery state is unavailable"))?;
        if callback
            .iss
            .as_ref()
            .is_some_and(|issuer| issuer != &discovery.issuer)
            || (discovery.issuer_in_response && callback.iss.is_none())
        {
            return Err(invalid(
                "OAuth callback issuer does not match the recorded authorization server",
            ));
        }
        if callback.error.is_some() {
            row.pending = None;
            row.error =
                Some(invalid("Authorization was declined by the authorization server").info());
            self.save(&id, &row)?;
            return self.status(&config);
        }
        let code = callback
            .code
            .as_deref()
            .filter(|c| !c.is_empty())
            .ok_or_else(|| invalid("OAuth callback omitted authorization code"))?;
        row.pending.as_mut().unwrap().exchanging = true;
        self.save(&id, &row)?;
        let fields = vec![
            ("grant_type".into(), "authorization_code".into()),
            ("code".into(), code.into()),
            ("redirect_uri".into(), pending.redirect_uri),
            ("code_verifier".into(), pending.verifier),
        ];
        let result = self
            .exchange(&config, &row, fields)
            .await
            .and_then(|value| parse_token(value, None, &pending.scopes));
        row.pending = None;
        match result {
            Ok(token) => {
                row.token = Some(token);
                row.challenge = Challenge::default();
                row.error = None;
            }
            Err(error) => {
                row.error = Some(error.info());
                self.save(&id, &row)?;
                return Err(error);
            }
        }
        self.save(&id, &row)?;
        self.status(&config)
    }
    async fn exchange(
        &self,
        config: &McpServerConfig,
        row: &Record,
        mut fields: Vec<(String, String)>,
    ) -> Result<Value> {
        let discovery = row
            .discovery
            .as_ref()
            .ok_or_else(|| invalid("OAuth discovery is unavailable"))?;
        let registration = row
            .client
            .as_ref()
            .ok_or_else(|| invalid("OAuth client registration is unavailable"))?;
        fields.push(("resource".into(), discovery.resource.clone()));
        fields.push(("client_id".into(), registration.id.clone()));
        let mut request = self.client.post(&discovery.token_endpoint);
        if registration.method != "none" {
            let secret = if let Some(reference) = config
                .oauth
                .as_ref()
                .and_then(|o| o.client_secret_ref.as_ref())
            {
                config::resolve_secret(reference, &self.resolver, &self.policy)?
            } else {
                registration
                    .secret
                    .clone()
                    .ok_or_else(|| invalid("OAuth client secret is unavailable"))?
            };
            if registration.method == "client_secret_post" {
                fields.push(("client_secret".into(), secret));
            } else {
                // OAuth client_secret_basic percent-encodes both components.
                let encode = |value: &str| {
                    reqwest::Url::parse_with_params("https://local.invalid", [("", value)])
                        .unwrap()
                        .query()
                        .unwrap()
                        .trim_start_matches('=')
                        .to_owned()
                };
                let mut header = HeaderValue::from_str(&format!(
                    "Basic {}",
                    STANDARD.encode(format!("{}:{}", encode(&registration.id), encode(&secret)))
                ))
                .map_err(|_| invalid("Invalid OAuth client authentication"))?;
                header.set_sensitive(true);
                request = request.header(AUTHORIZATION, header);
            }
        }
        let response = self
            .policy
            .send(&self.client, request.form(&fields))
            .await?;
        let status = response.status();
        let value = discovery::body(response).await?;
        if !status.is_success() {
            if status.is_client_error()
                && matches!(
                    value["error"].as_str(),
                    Some("invalid_grant" | "invalid_token")
                )
            {
                return Err(required(&config.server_id));
            }
            return Err(invalid(
                "OAuth token exchange was rejected; existing grant retained",
            ));
        }
        Ok(value)
    }
    async fn token(&self, session: &Session, denied: Option<&str>) -> Result<String> {
        let lock = self.lock(&session.config.server_id)?;
        let _guard = lock.lock().await;
        let mut row = self.read(&session.config)?;
        if format!("oauth:{}:{}", row.binding, row.grant_id) != session.identity {
            return Err(McpError::Conflict(
                "OAuth authorization server binding changed".into(),
            ));
        }
        let token = row
            .token
            .as_ref()
            .ok_or_else(|| required(&session.config.server_id))?
            .clone();
        if denied.is_none() && token.expires_at.is_none_or(|t| t > now() + 30)
            || denied.is_some_and(|old| old != token.access)
        {
            return Ok(token.access);
        }
        let Some(refresh) = token.refresh.clone() else {
            row.token = None;
            self.save(&session.config.server_id, &row)?;
            return Err(required(&session.config.server_id));
        };
        let result = self
            .exchange(
                &session.config,
                &row,
                vec![
                    ("grant_type".into(), "refresh_token".into()),
                    ("refresh_token".into(), refresh),
                ],
            )
            .await
            .and_then(|value| parse_token(value, Some(&token), &token.scopes));
        match result {
            Ok(refreshed) => {
                let access = refreshed.access.clone();
                row.token = Some(refreshed);
                row.error = None;
                self.save(&session.config.server_id, &row)?;
                Ok(access)
            }
            Err(error) => {
                if matches!(error, McpError::AuthorizationRequired { .. }) {
                    row.token = None;
                }
                row.error = Some(error.info());
                self.save(&session.config.server_id, &row)?;
                Err(error)
            }
        }
    }
    async fn challenged(&self, session: &Session, challenge: Challenge) -> Result<()> {
        let lock = self.lock(&session.config.server_id)?;
        let _guard = lock.lock().await;
        let mut row = self.read(&session.config)?;
        row.challenge = Challenge {
            scopes: discovery::union_scopes([row.challenge.scopes, challenge.scopes]),
            ..challenge
        };
        row.error = Some(required(&session.config.server_id).info());
        self.save(&session.config.server_id, &row)
    }
}
fn supported_method(discovery: &Discovery, method: &str) -> Result<()> {
    if !matches!(
        method,
        "none" | "client_secret_basic" | "client_secret_post"
    ) || (!discovery.auth_methods.is_empty()
        && !discovery.auth_methods.iter().any(|m| m == method))
    {
        return Err(invalid(
            "Authorization server does not support the configured token authentication method",
        ));
    }
    Ok(())
}
fn parse_token(value: Value, previous: Option<&Token>, requested: &[String]) -> Result<Token> {
    if !value["token_type"]
        .as_str()
        .is_some_and(|t| t.eq_ignore_ascii_case("bearer"))
    {
        return Err(invalid(
            "OAuth token response must specify Bearer token_type",
        ));
    }
    let access = value["access_token"]
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 65536)
        .ok_or_else(|| invalid("OAuth token response omitted a usable access token"))?;
    HeaderValue::from_str(&format!("Bearer {access}"))
        .map_err(|_| invalid("OAuth access token is not a valid header value"))?;
    let expires_at = if value.get("expires_in").is_some() {
        Some(
            now()
                .checked_add(
                    value["expires_in"]
                        .as_u64()
                        .and_then(|t| i64::try_from(t).ok())
                        .ok_or_else(|| invalid("OAuth expires_in must be nonnegative seconds"))?,
                )
                .ok_or_else(|| invalid("OAuth expiry exceeds supported time"))?,
        )
    } else {
        None
    };
    Ok(Token {
        access: access.into(),
        refresh: value["refresh_token"]
            .as_str()
            .map(str::to_owned)
            .or_else(|| previous.and_then(|t| t.refresh.clone())),
        expires_at,
        scopes: value["scope"]
            .as_str()
            .map(discovery::scopes)
            .unwrap_or_else(|| requested.to_vec()),
    })
}
impl Session {
    pub async fn send(
        &self,
        client: &Client,
        request: RequestBuilder,
    ) -> Result<(Response, Vec<String>)> {
        let request = request
            .build()
            .map_err(|_| invalid("MCP OAuth request could not be built"))?;
        if Some(request.url().as_str()) != self.config.url.as_deref() {
            return Err(invalid(
                "OAuth token cannot be sent to a different MCP endpoint",
            ));
        }
        self.manager.policy.check_url(request.url())?;
        let mut token = self.manager.token(self, None).await?;
        let mut secrets = vec![token.clone()];
        for attempt in 0..2 {
            let mut outgoing = request.try_clone().ok_or_else(|| {
                invalid("OAuth request body cannot be retried after explicit rejection")
            })?;
            let mut header = HeaderValue::from_str(&format!("Bearer {token}"))
                .map_err(|_| invalid("Invalid OAuth token"))?;
            header.set_sensitive(true);
            outgoing.headers_mut().insert(AUTHORIZATION, header);
            let response = client.execute(outgoing).await.map_err(ConnectionPolicy::request_error)?;
            let status = response.status().as_u16();
            if status != 401 && status != 403 {
                return Ok((response, secrets));
            }
            let challenge = discovery::challenge(response.headers())?;
            if status == 403 && challenge.error.as_deref() != Some("invalid_token") {
                if challenge.error.as_deref() == Some("insufficient_scope") {
                    self.manager.challenged(self, challenge).await?;
                    return Err(required(&self.config.server_id));
                }
                return Ok((response, secrets));
            }
            if attempt == 0 {
                drop(response);
                token = self.manager.token(self, Some(&token)).await?;
                secrets.push(token.clone());
            } else {
                self.manager.challenged(self, challenge).await?;
                return Err(required(&self.config.server_id));
            }
        }
        unreachable!()
    }
}
