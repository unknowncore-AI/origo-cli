//! MCP owns connection/remote-task evidence. Harness remains the Run/Turn owner.
mod config;
mod connection_policy;
mod content;
mod error;
mod oauth;
mod oauth_discovery;
mod packages;
mod purge;
mod roots;
mod schema;
mod store;
mod transport;
mod types;
#[cfg(test)]
mod tests;
pub use config::CredentialResolver;
pub use connection_policy::{
    personal_process_preparer, ConnectionPolicy, HttpEgressPolicy, ProcessPreparer,
};
pub use content::tool_result;
pub use error::{McpError, Result};
pub use schema::check_schema_references;
pub use types::*;

use aros_protocol::{ErrorInfo, ToolSpec};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    ops::Deref,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, Weak},
};
use store::{Invocation, Store};
use transport::{Connection, MODERN};

type ConnectionMap = HashMap<String, (String, Arc<Connection>)>;

struct ConnectionLease<'a> {
    registry: &'a McpRegistry,
    server_id: String,
    connection: Option<Arc<Connection>>,
}
impl Deref for ConnectionLease<'_> {
    type Target = Arc<Connection>;
    fn deref(&self) -> &Self::Target {
        self.connection.as_ref().unwrap()
    }
}
impl Drop for ConnectionLease<'_> {
    fn drop(&mut self) {
        if let Some(connection) = self.connection.take() {
            let _ = self.registry.detach_idle_connection(&self.server_id, connection);
        }
    }
}

pub struct McpRegistry {
    store: Arc<Store>,
    oauth: Arc<oauth::Manager>,
    workspace: PathBuf,
    resolver: CredentialResolver,
    policy: ConnectionPolicy,
    process_preparer: ProcessPreparer,
    roots: roots::Roots,
    connections: Mutex<ConnectionMap>,
    connecting: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    invocations: Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>,
    activations: Mutex<HashMap<String, tokio::task::JoinHandle<()>>>,
}
impl McpRegistry {
    pub fn open(
        path: impl AsRef<Path>,
        workspace: impl AsRef<Path>,
        resolver: CredentialResolver,
    ) -> Result<Self> {
        Self::open_with_policy(
            path,
            workspace,
            resolver,
            ConnectionPolicy::default(),
            personal_process_preparer(),
        )
    }
    pub fn open_with_policy(
        path: impl AsRef<Path>,
        workspace: impl AsRef<Path>,
        resolver: CredentialResolver,
        policy: ConnectionPolicy,
        process_preparer: ProcessPreparer,
    ) -> Result<Self> {
        policy.validate()?;
        let workspace = workspace.as_ref().canonicalize()?;
        let roots = roots::Roots::new(&workspace)?;
        let store = Arc::new(Store::open(path.as_ref())?);
        let oauth = Arc::new(oauth::Manager::new(
            store.clone(),
            resolver.clone(),
            policy.clone(),
        )?);
        Ok(Self {
            store,
            oauth,
            workspace,
            resolver,
            policy,
            process_preparer,
            roots,
            connections: Default::default(),
            connecting: Default::default(),
            invocations: Default::default(),
            activations: Default::default(),
        })
    }
    pub fn servers(&self) -> Result<Vec<McpServerConfig>> {
        self.store.configs()
    }
    pub fn oauth_status(&self, id: &str) -> Result<McpOAuthStatus> {
        self.oauth.status(&self.store.config(id)?)
    }
    pub fn oauth_launch_ticket(&self, id: &str, browser: &str) -> Result<Option<String>> {
        self.oauth.launch_ticket(&self.store.config(id)?, browser)
    }
    pub fn oauth_launch_matches(&self, ticket: &str) -> Result<bool> {
        self.oauth.matches_launch(ticket)
    }
    pub fn oauth_external_callback_matches(&self, state: &str, browser: &str) -> Result<bool> {
        self.oauth.matches_external_callback(state, browser)
    }
    pub async fn launch_oauth(&self, ticket: &str, browser: &str) -> Result<String> {
        self.oauth.launch(ticket, browser).await
    }
    pub async fn authorize_oauth(
        &self,
        id: &str,
        redirect_uri: &str,
        browser_binding: &str,
    ) -> Result<McpOAuthStatus> {
        self.oauth
            .begin(&self.store.config(id)?, redirect_uri, browser_binding)
            .await
    }
    pub async fn complete_oauth(
        &self,
        callback: McpOAuthCallback,
        browser_binding: &str,
    ) -> Result<McpOAuthStatus> {
        let status = self.oauth.complete(callback, browser_binding).await?;
        if status.state != "authorized" {
            return Ok(status);
        }
        self.reconcile_oauth(&status.server_id).await
    }
    pub async fn reconcile_oauth(&self, id: &str) -> Result<McpOAuthStatus> {
        let status = self.oauth_status(id)?;
        if status.state == "authorized" {
            for receipt in self.store.pending(&status.server_id)? {
                let lock = self.invocation_lock(&receipt.invocation_id)?;
                let _guard = lock.lock().await;
                let mut invocation = self.store.invocation(&receipt.invocation_id)?;
                if matches!(
                    invocation.receipt.status.as_str(),
                    "authorization_required" | "queued"
                ) {
                    invocation.receipt.status = "queued".into();
                } else if invocation.receipt.task_id.is_none()
                    || terminal(&invocation.receipt)
                    || !invocation.receipt.error.as_ref().is_some_and(|e| {
                        matches!(
                            e.code.as_str(),
                            "mcp_authorization_required" | "mcp_oauth_error"
                        )
                    })
                {
                    continue;
                }
                invocation.receipt.error = None;
                invocation.next_poll_ms = 0;
                self.store.save(&mut invocation)?;
            }
        }
        Ok(status)
    }
    pub fn pending_mcp_authorization(&self, server: &str) -> Result<Vec<McpReceipt>> {
        self.store.pending(server)
    }
    pub async fn clear_oauth(&self, id: &str) -> Result<McpOAuthStatus> {
        self.oauth.clear(&self.store.config(id)?).await
    }
    fn resolve_config(&self, config: &McpServerConfig) -> Result<config::Resolved> {
        let mut resolved = config::resolve(config, &self.workspace, &self.resolver, &self.policy)?;
        if config.oauth.is_some() {
            resolved.oauth = Some(self.oauth.session(config)?);
        }
        Ok(resolved)
    }
    pub fn save_server(&self, config: McpServerConfig) -> Result<McpServerConfig> {
        config::validate(&config, &self.workspace)?;
        self.store
            .save_config(&config, &config::fingerprint(&config)?)?;
        Ok(config)
    }
    pub fn receipt(&self, id: &str) -> Result<McpReceipt> {
        Ok(self.store.invocation(id)?.receipt)
    }
    pub fn receipts(&self, server: Option<&str>, limit: usize) -> Result<Vec<McpReceipt>> {
        self.store.list(server, limit.min(1000))
    }
    /// Issued remote tasks without a cancellation request. Unknown outcomes
    /// and completed history are not cancellation candidates.
    pub fn cancellable_task_ids(&self) -> Result<Vec<String>> {
        self.store.cancellable_task_ids()
    }
    pub async fn close(&self) {
        let activations = std::mem::take(
            &mut *self.activations.lock().unwrap_or_else(|error| error.into_inner()),
        );
        for task in activations.values() { task.abort(); }
        for task in activations.into_values() { let _ = task.await; }
        let connections = std::mem::take(
            &mut *self.connections.lock().unwrap_or_else(|error| error.into_inner()),
        );
        for (_, (_, connection)) in connections {
            connection.close().await;
        }
    }
    fn connections(&self) -> Result<MutexGuard<'_, ConnectionMap>> {
        self.connections.lock().map_err(|_| McpError::Conflict("connection lock poisoned".into()))
    }
    fn lease(&self, server: &str, connection: Arc<Connection>) -> ConnectionLease<'_> {
        ConnectionLease { registry: self, server_id: server.into(), connection: Some(connection) }
    }
    async fn connection(&self, config: &McpServerConfig) -> Result<ConnectionLease<'_>> {
        if !config.enabled {
            return Err(McpError::Configuration("MCP server is disabled".into()));
        }
        let lock = self
            .connecting
            .lock()
            .map_err(|_| McpError::Conflict("connection lock poisoned".into()))?
            .entry(config.server_id.clone())
            .or_default()
            .clone();
        let _connecting = lock.lock().await;
        let resolved = self.resolve_config(config)?;
        let authority = format!(
            "{}:{}",
            config::fingerprint(config)?,
            resolved.credential_fingerprint()
        );
        if let Some((bound, connection)) = self.connections()?.get(&config.server_id) {
            if bound == &authority && connection.alive() {
                return Ok(self.lease(&config.server_id, connection.clone()));
            }
            if connection.alive()
                && (Arc::strong_count(connection) > 1
                    || self.store.connection_work(&config.server_id, &connection.connection_id)?)
            {
                return Err(McpError::Conflict(
                    "MCP connection still owns unfinished work".into(),
                ));
            }
        }
        let saved = if config.transport == "stdio" {
            None
        } else {
            self.store.session(&config.server_id, &authority)?
        };
        let connection = Arc::new(
            Connection::open(
                config,
                resolved,
                saved,
                self.roots.clone(),
                &self.policy,
                &self.process_preparer,
            )
            .await?,
        );
        if let Some(session) = connection.session() {
            self.store.save_session(
                &config.server_id,
                &authority,
                &store::Session {
                    version: connection.version.clone(),
                    id: session,
                    info: connection.info.clone(),
                    capabilities: connection.capabilities.clone(),
                    last_root_uri: connection.session_root_uri.clone(),
                },
            )?;
        }
        self.connections()?.insert(config.server_id.clone(), (authority, connection.clone()));
        Ok(self.lease(&config.server_id, connection))
    }
    fn invocation_lock(&self, id: &str) -> Result<Arc<tokio::sync::Mutex<()>>> {
        let mut invocations = self.invocations.lock()
            .map_err(|_| McpError::Conflict("invocation lock poisoned".into()))?;
        invocations.retain(|_, lock| lock.strong_count() > 0);
        if let Some(lock) = invocations.get(id).and_then(Weak::upgrade) {
            return Ok(lock);
        }
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        invocations.insert(id.into(), Arc::downgrade(&lock));
        Ok(lock)
    }

    pub async fn discover(&self, id: &str) -> Result<McpDiscovery> {
        let config = self.store.config(id)?;
        let connection = self.connection(&config).await?;
        let result = self.discover_on(&config, &connection).await;
        let released = self.release_idle_connection(id, connection).await;
        let discovery = result?;
        released?;
        Ok(discovery)
    }
    fn detach_idle_connection(&self, id: &str, connection: Arc<Connection>) -> Result<Option<Arc<Connection>>> {
        let mut connections = self.connections()?;
        if !connections.get(id).is_some_and(|(_, current)| Arc::ptr_eq(current, &connection)) {
            return Ok(None);
        }
        drop(connection);
        let connection = &connections[id].1;
        if Arc::strong_count(connection) == 1
            && (connection.releasable_when_idle() || !self.store.config(id)?.enabled)
            && !self.store.connection_work(id, &connection.connection_id)?
        {
            return Ok(connections.remove(id).map(|(_, connection)| connection));
        }
        Ok(None)
    }
    async fn release_idle_connection(&self, id: &str, mut lease: ConnectionLease<'_>) -> Result<()> {
        if let Some(connection) = self.detach_idle_connection(id, lease.connection.take().unwrap())? {
            connection.close().await;
        }
        Ok(())
    }
    async fn discover_on(&self, config: &McpServerConfig, connection: &Connection) -> Result<McpDiscovery> {
        let id = &config.server_id;
        let mut discovery = McpDiscovery {
            server_id: id.clone(),
            protocol_version: connection.version.clone(),
            server_info: connection.info.clone(),
            capabilities: connection.capabilities.clone(),
            tools: vec![],
            resources: vec![],
            resource_templates: vec![],
            prompts: vec![],
            registered_tools: vec![],
        };
        if connection.capabilities.get("tools").is_some() {
            discovery.tools = list_all(connection, "tools/list", "tools").await?;
        }
        if connection.capabilities.get("resources").is_some() {
            discovery.resources = list_all(connection, "resources/list", "resources").await?;
            match list_all(connection, "resources/templates/list", "resourceTemplates").await {
                Ok(templates) => discovery.resource_templates = templates,
                Err(McpError::Rpc { code: -32601, .. }) => {}
                Err(error) => return Err(error),
            }
        }
        if connection.capabilities.get("prompts").is_some() {
            discovery.prompts = list_all(connection, "prompts/list", "prompts").await?;
        }
        // Malformed header annotations cannot result in partially forwarded
        // routing metadata. Other valid tools remain available.
        if config.transport != "stdio" && connection.version == MODERN {
            discovery
                .tools
                .retain(|tool| transport::header_paths(&tool["inputSchema"]).is_ok());
        }
        let mut names = BTreeSet::new();
        for tool in &discovery.tools {
            let name = tool
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| McpError::Protocol("tool is missing its name".into()))?;
            if !names.insert(name) {
                return Err(McpError::Protocol("duplicate tool name".into()));
            }
            if !tool.get("inputSchema").is_some_and(Value::is_object) {
                return Err(McpError::Protocol(
                    "tool inputSchema must be an object".into(),
                ));
            }
            // Retain the original descriptor for explicit inspection, but do
            // not publish an unresolved/invalid provider function declaration.
            // A bad tool must not disable the rest of this server's catalog.
            if check_schema_references(&tool["inputSchema"]).is_err() {
                continue;
            }
            discovery.registered_tools.push(ToolSpec {
                name: registered_name(id, name),
                description: format!(
                    "MCP {id} / {name}: {}",
                    tool.get("description")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                ),
                input_schema: tool["inputSchema"].clone(),
            });
        }
        self.store.save_discovery(&discovery)?;
        Ok(discovery)
    }
    /// Read the one retained discovery catalog without contacting the server.
    pub fn cached_discovery(&self, id: &str) -> Result<Option<McpDiscovery>> {
        self.store.config(id)?;
        self.store.discovery(id)
    }
    pub fn registered_tools(&self) -> Result<Vec<ToolSpec>> {
        let mut tools = vec![];
        for config in self.store.configs()? {
            if config.enabled {
                if let Some(discovery) = self.store.discovery(&config.server_id)? {
                    // Also check catalogs retained by an older runtime.
                    tools.extend(
                        discovery
                            .registered_tools
                            .into_iter()
                            .filter(|tool| check_schema_references(&tool.input_schema).is_ok()),
                    );
                }
            }
        }
        Ok(tools)
    }
    /// A declaration from the configured server's discovery, never a field in
    /// model-supplied call arguments. Unknown tools/annotations are not read-only.
    pub async fn tool_declares_read_only(&self, server: &str, name: &str) -> Result<bool> {
        let discovery = match self.store.discovery(server)? {
            Some(discovery) => discovery,
            None => self.discover(server).await?,
        };
        Ok(discovery.tools.iter().find(|tool|tool["name"].as_str()==Some(name))
            .is_some_and(tool_read_only))
    }
    pub fn registered_target(&self, name: &str) -> Result<Option<(String, String)>> {
        for config in self.store.configs()? {
            if !config.enabled {
                continue;
            }
            if let Some(discovery) = self.store.discovery(&config.server_id)? {
                for tool in discovery.tools {
                    if let Some(tool_name) = tool["name"].as_str() {
                        if registered_name(&config.server_id, tool_name) == name {
                            return Ok(Some((config.server_id, tool_name.into())));
                        }
                    }
                }
            }
        }
        Ok(None)
    }
    pub async fn request(&self, server: &str, request: McpRequest) -> Result<McpReceipt> {
        validate_request(&request)?;
        let lock = self.invocation_lock(&request.invocation_id)?;
        let _guard = lock.lock().await;
        purge::check_request(&*self.store.db()?, &request)?;
        let mut resume_authorization = None;
        if let Ok(mut previous) = self.store.invocation(&request.invocation_id) {
            if previous.request != request || previous.receipt.server_id != server {
                return Err(McpError::Conflict(
                    "invocation_id already binds another request".into(),
                ));
            }
            if !matches!(
                previous.receipt.status.as_str(),
                "authorization_required" | "queued"
            ) {
                self.fulfill_roots(&mut previous).await?;
                return Ok(previous.receipt);
            }
            resume_authorization = Some(previous.receipt.created_at);
        }
        self.package_admission(server)?;
        let config = self.store.config(server)?;
        let connection = match self.connection(&config).await {
            Ok(connection) => connection,
            Err(error @ (McpError::AuthorizationRequired { .. } | McpError::OAuth(_))) => {
                return self.await_authorization(&config, request, resume_authorization, error);
            }
            Err(error) => return Err(error),
        };
        let result = self.request_on(server, request, &config, &connection, resume_authorization).await;
        let released = self.release_idle_connection(server, connection).await;
        let receipt = result?;
        released?;
        Ok(receipt)
    }
    async fn request_on(
        &self,
        server: &str,
        request: McpRequest,
        config: &McpServerConfig,
        connection: &Arc<Connection>,
        resume_authorization: Option<String>,
    ) -> Result<McpReceipt> {
        let mut params = json!(request.params);
        let tool = if request.method == "tools/call" {
            let name = params["name"]
                .as_str()
                .ok_or_else(|| McpError::Configuration("tools/call requires name".into()))?;
            let discovery = match self.store.discovery(server)? {
                Some(d) => d,
                None => match self.discover(server).await {
                    Ok(discovery) => discovery,
                    Err(error @ (McpError::AuthorizationRequired { .. } | McpError::OAuth(_))) => {
                        return self.await_authorization(
                            &config,
                            request,
                            resume_authorization,
                            error,
                        )
                    }
                    Err(error) => return Err(error),
                },
            };
            Some(
                discovery
                    .tools
                    .into_iter()
                    .find(|tool| tool["name"] == name)
                    .ok_or_else(|| {
                        McpError::Configuration("tool was not discovered on this server".into())
                    })?,
            )
        } else {
            None
        };
        let capability = request.method.split('/').next().unwrap();
        if connection.capabilities.get(capability).is_none() {
            return Err(McpError::Configuration(format!(
                "server does not advertise {capability}"
            )));
        }
        if connection.version != MODERN {
            if let Some(tool) = &tool {
                let support = tool
                    .pointer("/execution/taskSupport")
                    .and_then(Value::as_str)
                    .unwrap_or("forbidden");
                let enabled = connection
                    .capabilities
                    .pointer("/tasks/requests/tools/call")
                    .is_some();
                if support == "required" && !enabled {
                    return Err(McpError::Protocol(
                        "tool requires unavailable Tasks capability".into(),
                    ));
                }
                if enabled && matches!(support, "required" | "optional") {
                    params["task"] = json!({});
                }
            }
        }
        let read_only = tool.as_ref().is_none_or(tool_read_only);
        let task_capable = if connection.version == MODERN {
            connection.capabilities.pointer("/extensions/io.modelcontextprotocol~1tasks").is_some()
        } else {
            params.get("task").is_some()
        };
        let now = store::now();
        let mut invocation = Invocation {
            receipt: McpReceipt {
                invocation_id: request.invocation_id.clone(),
                server_id: server.into(),
                method: request.method.clone(),
                run_id: request.run_id.clone(),
                tool_call_id: request.tool_call_id.clone(),
                status: "dispatching".into(),
                protocol_version: Some(connection.version.clone()),
                task_id: None,
                task: None,
                result: None,
                error: None,
                cancel_requested: false,
                cancel_acknowledged: false,
                created_at: resume_authorization.clone().unwrap_or_else(|| now.clone()),
                updated_at: now,
            },
            request,
            authority: config::fingerprint(&config)?,
            credentials: connection.credentials.clone(),
            input_sent: BTreeSet::new(),
            next_poll_ms: 0,
            read_only,
            task_capable,
            dispatch_connection_id: Some(connection.connection_id.clone()),
        };
        // Commit dispatch evidence before any side-effecting protocol request.
        if resume_authorization.is_some() {
            self.store.save(&mut invocation)?;
        } else if !self.store.reserve(&invocation)? {
            return Ok(self
                .store
                .invocation(&invocation.receipt.invocation_id)?
                .receipt);
        }
        let mut dispatch =
            store::DispatchGuard::new(&self.store, &invocation.receipt.invocation_id);
        connection.retain_session();
        let response = connection
            .rpc(
                &invocation.request.method,
                params,
                tool.as_ref().map(|t| &t["inputSchema"]),
            )
            .await;
        match response {
            Ok(value) => {
                if let Err(error) = self.remember(&mut invocation, value.clone()) {
                    invocation.receipt.status = "failed".into();
                    invocation.receipt.result = Some(value);
                    invocation.receipt.error = Some(error.info());
                    self.store.save(&mut invocation)?;
                }
            }
            Err(error) => {
                invocation.receipt.status = if matches!(
                    error,
                    McpError::AuthorizationRequired { .. } | McpError::OAuth(_)
                ) {
                    "authorization_required"
                } else if matches!(
                    error,
                    McpError::Rpc { .. }
                        | McpError::Http {
                            status: 400 | 401 | 403 | 404 | 405 | 429
                        }
                ) {
                    "failed"
                } else {
                    invocation.uncertain_status()
                }
                .into();
                invocation.receipt.error = Some(error.info());
                self.store.save(&mut invocation)?;
            }
        }
        dispatch.disarm();
        self.fulfill_roots(&mut invocation).await?;
        Ok(invocation.receipt)
    }
    fn await_authorization(
        &self,
        config: &McpServerConfig,
        request: McpRequest,
        created_at: Option<String>,
        error: McpError,
    ) -> Result<McpReceipt> {
        let now = store::now();
        let mut invocation = Invocation {
            receipt: McpReceipt {
                invocation_id: request.invocation_id.clone(),
                server_id: config.server_id.clone(),
                method: request.method.clone(),
                run_id: request.run_id.clone(),
                tool_call_id: request.tool_call_id.clone(),
                status: "authorization_required".into(),
                error: Some(error.info()),
                created_at: created_at.unwrap_or_else(|| now.clone()),
                updated_at: now,
                ..Default::default()
            },
            request,
            authority: config::fingerprint(config)?,
            credentials: String::new(),
            input_sent: BTreeSet::new(),
            next_poll_ms: 0,
            read_only: false,
            task_capable: false,
            dispatch_connection_id: None,
        };
        if !self.store.reserve(&invocation)? {
            self.store.save(&mut invocation)?;
        }
        Ok(invocation.receipt)
    }
    fn remember(&self, invocation: &mut Invocation, value: Value) -> Result<()> {
        let modern = invocation.receipt.protocol_version.as_deref() == Some(MODERN);
        let task = if modern && value["resultType"] == "task" {
            Some(value.clone())
        } else if !modern && value.get("task").is_some() {
            Some(value["task"].clone())
        } else {
            None
        };
        if let Some(task) = task {
            self.task_observation(invocation, task)?;
        } else if modern && value["resultType"] == "input_required" {
            invocation.receipt.status = "input_required".into();
            invocation.receipt.result = Some(value);
        } else {
            if !value.is_object()
                || (modern
                    && value
                        .get("resultType")
                        .is_some_and(|kind| kind != "complete"))
            {
                return Err(McpError::Protocol("unsupported MCP result shape".into()));
            }
            invocation.receipt.status = "completed".into();
            invocation.receipt.result = Some(value);
            invocation.receipt.error = None;
        }
        self.store.save(invocation)
    }
    fn task_observation(&self, invocation: &mut Invocation, task: Value) -> Result<()> {
        let task_id = task
            .get("taskId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| McpError::Protocol("task response omitted taskId".into()))?;
        if invocation
            .receipt
            .task_id
            .as_deref()
            .is_some_and(|id| id != task_id)
        {
            return Err(McpError::Protocol(
                "task response belongs to another task".into(),
            ));
        }
        let state = task.get("status").and_then(Value::as_str).unwrap_or("");
        if !matches!(
            state,
            "working" | "input_required" | "completed" | "failed" | "cancelled"
        ) {
            return Err(McpError::Protocol("unknown MCP task state".into()));
        }
        invocation.receipt.task_id = Some(task_id.into());
        // A server may briefly repeat input_required after accepting an update.
        // Already-submitted keys need observation, not another human prompt.
        invocation.receipt.status = match state {
            "working" => "task",
            "completed" if task.get("result").is_none() => "task",
            "failed" | "cancelled"
                if invocation.receipt.protocol_version.as_deref() != Some(MODERN)
                    && task.get("result").is_none() =>
            {
                "task"
            }
            "input_required"
                if task
                    .get("inputRequests")
                    .and_then(Value::as_object)
                    .is_some_and(|requests| {
                        !requests.is_empty()
                            && requests
                                .keys()
                                .all(|key| invocation.input_sent.contains(key))
                    }) =>
            {
                "task"
            }
            other => other,
        }
        .into();
        if let Some(result) = task.get("result") {
            invocation.receipt.result = Some(result.clone());
        }
        invocation.receipt.error = task.get("error").map(|error| {
            McpError::Rpc {
                code: error["code"].as_i64().unwrap_or(-32603),
                message: error["message"].as_str().unwrap_or("task failed").into(),
                data: error.get("data").cloned().unwrap_or(Value::Null),
            }
            .info()
        });
        let interval = task
            .get("pollIntervalMs")
            .or_else(|| task.get("pollInterval"))
            .and_then(Value::as_u64)
            .unwrap_or(1000);
        invocation.next_poll_ms = chrono::Utc::now()
            .timestamp_millis()
            .saturating_add(interval.max(100).min(i64::MAX as u64) as i64);
        invocation.receipt.task = Some(task);
        Ok(())
    }
    async fn bound_connection(&self, invocation: &Invocation) -> Result<ConnectionLease<'_>> {
        let mut config = self.store.config(&invocation.receipt.server_id)?;
        if config::fingerprint(&config)? != invocation.authority {
            return Err(McpError::Conflict("task authority changed".into()));
        }
        if self.resolve_config(&config)?.credential_fingerprint() != invocation.credentials {
            return Err(McpError::Conflict(
                "task credentials changed; restore the original principal before continuation"
                    .into(),
            ));
        }
        // Disabling admission must not remove the user's ability to observe or
        // cancel work that was already admitted on this authority.
        config.enabled = true;
        let connection = self.connection(&config).await?;
        if Some(connection.version.as_str()) != invocation.receipt.protocol_version.as_deref() {
            return Err(McpError::Conflict("task protocol version changed".into()));
        }
        connection.retain_session();
        Ok(connection)
    }
    pub async fn poll(&self, id: &str) -> Result<McpReceipt> {
        let lock = self.invocation_lock(id)?;
        let _guard = lock.lock().await;
        let mut invocation = self.store.invocation(id)?;
        if matches!(
            invocation.receipt.status.as_str(),
            "authorization_required" | "queued"
        ) {
            drop(_guard);
            return self
                .request(&invocation.receipt.server_id, invocation.request)
                .await;
        }
        if invocation.receipt.task_id.is_none() && invocation.receipt.status == "input_required" {
            self.fulfill_roots(&mut invocation).await?;
            return Ok(invocation.receipt);
        }
        let needs_result = pending_legacy_result(&invocation.receipt);
        if (terminal(&invocation.receipt) && !needs_result)
            || invocation.receipt.task_id.is_none()
            || chrono::Utc::now().timestamp_millis() < invocation.next_poll_ms
        {
            return Ok(invocation.receipt);
        }
        if needs_result {
            invocation.receipt.status = invocation.receipt.task.as_ref().unwrap()["status"]
                .as_str().unwrap().into();
        }
        let connection = match self.bound_connection(&invocation).await {
            Ok(c) => c,
            Err(error) if needs_result => {
                invocation.receipt.error = Some(result_read_error(&error));
                self.store.save(&mut invocation)?;
                return Ok(invocation.receipt);
            }
            Err(error) => return self.observation_error(invocation, error),
        };
        if needs_result {
            self.retrieve_task_result(&mut invocation, &connection).await?;
            self.release_idle_connection(&invocation.receipt.server_id, connection).await?;
            self.close_disabled_idle(&invocation.receipt.server_id).await?;
            return Ok(invocation.receipt);
        }
        let task_id = invocation.receipt.task_id.clone().unwrap();
        match connection
            .rpc("tasks/get", json!({"taskId":task_id}), None)
            .await
        {
            Ok(task) => {
                if let Err(error) = self.task_observation(&mut invocation, task) {
                    return self.observation_error(invocation, error);
                }
                self.store.save(&mut invocation)?;
                self.retrieve_task_result(&mut invocation, &connection).await?;
                self.fulfill_roots(&mut invocation).await?;
                self.release_idle_connection(&invocation.receipt.server_id, connection).await?;
                self.close_disabled_idle(&invocation.receipt.server_id)
                    .await?;
                Ok(invocation.receipt)
            }
            Err(error) => self.observation_error(invocation, error),
        }
    }
    async fn retrieve_task_result(&self, invocation: &mut Invocation, connection: &Connection) -> Result<()> {
        if !pending_legacy_result(&invocation.receipt) {
            return Ok(());
        }
        let status = invocation.receipt.task.as_ref().unwrap()["status"]
            .as_str().unwrap().to_owned();
        let task_id = invocation.receipt.task_id.as_ref().unwrap();
        invocation.receipt.status = status;
        match connection.rpc("tasks/result", json!({"taskId":task_id}), None).await {
            Ok(result) => {
                invocation.receipt.result = Some(result);
                invocation.receipt.error = None;
            }
            Err(error) => invocation.receipt.error = Some(result_read_error(&error)),
        }
        self.store.save(invocation)
    }
    fn observation_error(&self, mut invocation: Invocation, error: McpError) -> Result<McpReceipt> {
        invocation.receipt.error = Some(error.info());
        self.store.save(&mut invocation)?;
        Ok(invocation.receipt)
    }
    pub async fn cancel(&self, id: &str) -> Result<McpReceipt> {
        let lock = self.invocation_lock(id)?;
        let _guard = lock.lock().await;
        self.cancel_locked(id).await
    }
    async fn cancel_locked(&self, id: &str) -> Result<McpReceipt> {
        let mut invocation = self.store.invocation(id)?;
        if terminal(&invocation.receipt) || invocation.receipt.cancel_requested {
            return Ok(invocation.receipt);
        }
        if matches!(
            invocation.receipt.status.as_str(),
            "authorization_required" | "queued"
        ) {
            invocation.receipt.cancel_requested = true;
            invocation.receipt.cancel_acknowledged = true;
            invocation.receipt.status = "cancelled".into();
            invocation.receipt.error = None;
            self.store.save(&mut invocation)?;
            return Ok(invocation.receipt);
        }
        let Some(task_id) = invocation.receipt.task_id.clone() else {
            return Err(McpError::Conflict(
                "no remote task handle; cancellation cannot prove the original outcome".into(),
            ));
        };
        let connection = self.bound_connection(&invocation).await?;
        if connection.version != MODERN
            && connection.capabilities.pointer("/tasks/cancel").is_none()
        {
            return Err(McpError::Configuration(
                "server does not advertise task cancellation".into(),
            ));
        }
        invocation.receipt.cancel_requested = true;
        self.store.save(&mut invocation)?;
        match connection
            .rpc("tasks/cancel", json!({"taskId":task_id}), None)
            .await
        {
            Ok(value) => {
                invocation.receipt.cancel_acknowledged = true;
                if connection.version != MODERN {
                    self.task_observation(&mut invocation, value)?;
                }
                self.store.save(&mut invocation)?;
                self.retrieve_task_result(&mut invocation, &connection).await?;
                self.release_idle_connection(&invocation.receipt.server_id, connection).await?;
                Ok(invocation.receipt)
            }
            Err(error) => self.observation_error(invocation, error),
        }
    }
    pub async fn submit_inputs(&self, id: &str, input: McpTaskInput) -> Result<McpReceipt> {
        let lock = self.invocation_lock(id)?;
        let _guard = lock.lock().await;
        let mut invocation = self.store.invocation(id)?;
        purge::check_request(&*self.store.db()?, &invocation.request)?;
        let pending = input_requests(&invocation)?;
        let mut responses = input.input_responses;
        // Roots are runtime-owned information, never a human/model-supplied URI.
        // A mixed MRTR round sends them together with the actual human answer.
        for (key, request) in pending {
            if request["method"] == "roots/list" {
                responses.remove(key);
            }
        }
        responses.extend(self.root_inputs(&invocation)?);
        self.send_inputs(&mut invocation, responses).await?;
        self.fulfill_roots(&mut invocation).await?;
        let connection = self.connections()?.get(&invocation.receipt.server_id)
            .map(|(_, connection)| self.lease(&invocation.receipt.server_id, connection.clone()));
        if let Some(connection) = connection {
            self.release_idle_connection(&invocation.receipt.server_id, connection).await?;
        }
        self.close_disabled_idle(&invocation.receipt.server_id)
            .await?;
        Ok(invocation.receipt)
    }

    fn root_inputs(&self, invocation: &Invocation) -> Result<BTreeMap<String, Value>> {
        if invocation.receipt.protocol_version.as_deref() != Some(MODERN)
            || invocation.receipt.status != "input_required"
        {
            return Ok(BTreeMap::new());
        }
        if invocation
            .receipt
            .task
            .as_ref()
            .or(invocation.receipt.result.as_ref())
            .and_then(|source| source.get("inputRequests"))
            .is_none()
        {
            return Ok(BTreeMap::new());
        }
        input_requests(invocation)?
            .iter()
            .filter(|(key, request)| {
                request["method"] == "roots/list" && !invocation.input_sent.contains(*key)
            })
            .map(|(key, _)| Ok((key.clone(), self.roots.result()?)))
            .collect()
    }

    /// Advance only deterministic roots requests. The invocation lock remains
    /// held, while transport readers answer legacy callbacks independently.
    async fn fulfill_roots(&self, invocation: &mut Invocation) -> Result<()> {
        if invocation.receipt.protocol_version.as_deref() != Some(MODERN)
            || invocation.receipt.status != "input_required"
        {
            return Ok(());
        }
        let timeout = std::time::Duration::from_millis(
            self.store.config(&invocation.receipt.server_id)?.timeout_ms,
        );
        // A peer may request several MRTR rounds. Use the configured request
        // timeout for this whole automatic exchange, not a new unbounded loop.
        let outcome = tokio::time::timeout(timeout, async {
            loop {
                let responses = self.root_inputs(invocation)?;
                if responses.is_empty() {
                    return Ok(());
                }
                if invocation.receipt.task_id.is_none()
                    && responses.len() != input_requests(invocation)?.len()
                {
                    // Stateless MRTR needs all answers in the same retry.
                    // submit_inputs adds roots when the human answers arrive.
                    return Ok(());
                }
                self.send_inputs(invocation, responses).await?;
                if invocation.receipt.error.is_some() {
                    return Ok(());
                }
            }
        })
        .await;
        match outcome {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => self.input_error(invocation, error),
            Err(_) => {
                *invocation = self.store.invocation(&invocation.receipt.invocation_id)?;
                self.input_error(
                    invocation,
                    McpError::Transport(
                        "automatic roots exchange timed out; submitted inputs will not be replayed"
                            .into(),
                    ),
                )
            }
        }
    }

    fn input_error(&self, invocation: &mut Invocation, error: McpError) -> Result<()> {
        invocation.receipt.error = Some(error.info());
        self.store.save(invocation)
    }

    async fn send_inputs(
        &self,
        invocation: &mut Invocation,
        responses: BTreeMap<String, Value>,
    ) -> Result<()> {
        let pending = input_requests(invocation)?;
        if responses.is_empty()
            || responses
                .keys()
                .any(|key| !pending.contains_key(key) || invocation.input_sent.contains(key))
        {
            return Err(McpError::Conflict(
                "input keys must be outstanding and not previously submitted".into(),
            ));
        }
        let connection = self.bound_connection(invocation).await?;
        invocation.input_sent.extend(responses.keys().cloned());
        self.store.save(invocation)?;
        if invocation.receipt.task_id.is_some() {
            match connection
                .rpc(
                    "tasks/update",
                    json!({"taskId":invocation.receipt.task_id,"inputResponses":responses}),
                    None,
                )
                .await
            {
                Ok(_) => {
                    // An acknowledgement is not a task state. Observe the same
                    // task, including remaining human or later roots requests.
                    invocation.receipt.error = None;
                    invocation.next_poll_ms = 0;
                    self.store.save(invocation)?;
                    match connection
                        .rpc(
                            "tasks/get",
                            json!({"taskId":invocation.receipt.task_id}),
                            None,
                        )
                        .await
                    {
                        Ok(task) => {
                            if let Err(error) = self.task_observation(invocation, task) {
                                return self.input_error(invocation, error);
                            }
                            self.store.save(invocation)
                        }
                        Err(error) => self.input_error(invocation, error),
                    }
                }
                Err(error) => self.input_error(invocation, error),
            }
        } else {
            // MRTR continuation echoes only the retained opaque requestState.
            // An uncertain continuation never authorizes replay of this call.
            let mut params = json!(invocation.request.params);
            params.as_object_mut().unwrap().remove("requestState");
            if let Some(state) = invocation
                .receipt
                .result
                .as_ref()
                .and_then(|v| v.get("requestState"))
            {
                params["requestState"] = state.clone();
            }
            params["inputResponses"] = json!(responses);
            invocation.receipt.status = "dispatching".into();
            invocation.dispatch_connection_id = Some(connection.connection_id.clone());
            self.store.save(invocation)?;
            let mut dispatch =
                store::DispatchGuard::new(&self.store, &invocation.receipt.invocation_id);
            let discovery = self.store.discovery(&invocation.receipt.server_id)?;
            let schema = discovery
                .as_ref()
                .and_then(|d| d.tools.iter().find(|t| t.get("name") == params.get("name")))
                .and_then(|t| t.get("inputSchema"));
            let outcome = match connection
                .rpc(&invocation.request.method, params, schema)
                .await
            {
                Ok(value) => {
                    invocation.input_sent.clear();
                    self.remember(invocation, value)
                }
                Err(error) => {
                    invocation.receipt.status = invocation.uncertain_status().into();
                    self.input_error(invocation, error)
                }
            };
            dispatch.disarm();
            outcome
        }
    }
}

fn tool_read_only(tool: &Value) -> bool {
    tool.pointer("/annotations/readOnlyHint").and_then(Value::as_bool) == Some(true)
}

fn input_requests(invocation: &Invocation) -> Result<&serde_json::Map<String, Value>> {
    if invocation.receipt.protocol_version.as_deref() != Some(MODERN)
        || invocation.receipt.status != "input_required"
    {
        return Err(McpError::Conflict(
            "input requires a retained modern input_required response".into(),
        ));
    }
    invocation
        .receipt
        .task
        .as_ref()
        .or(invocation.receipt.result.as_ref())
        .and_then(|source| source.get("inputRequests"))
        .and_then(Value::as_object)
        .ok_or_else(|| McpError::Protocol("input_required omitted inputRequests".into()))
}

pub fn registered_name(server: &str, tool: &str) -> String {
    format!(
        "mcp_{}",
        &format!("{:x}", Sha256::digest(format!("{server}\0{tool}")))[..40]
    )
}
pub fn terminal(receipt: &McpReceipt) -> bool {
    matches!(
        receipt.status.as_str(),
        "completed" | "failed" | "cancelled"
    )
}
fn pending_legacy_result(receipt: &McpReceipt) -> bool {
    receipt.protocol_version.as_deref() != Some(MODERN)
        && receipt.task_id.is_some()
        && receipt.result.is_none()
        && (!terminal(receipt) || receipt.error.as_ref().is_none_or(|error| error.code != "mcp_rpc_error"))
        && receipt.task.as_ref().is_some_and(|task| {
            matches!(task["status"].as_str(), Some("completed" | "failed" | "cancelled"))
        })
}

fn result_read_error(error: &McpError) -> ErrorInfo {
    let mut info = error.info();
    info.retryable = matches!(error, McpError::Transport(_)
        | McpError::Http { status: 408 | 429 | 500..=599 })
        || matches!(error, McpError::Io(error) if matches!(error.kind(),
            std::io::ErrorKind::TimedOut | std::io::ErrorKind::Interrupted
                | std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted
                | std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotConnected
                | std::io::ErrorKind::BrokenPipe));
    info
}
fn validate_request(request: &McpRequest) -> Result<()> {
    if request.invocation_id.trim().is_empty() || request.invocation_id.len() > 256 {
        return Err(McpError::Configuration(
            "invocation_id must be a stable nonempty identifier".into(),
        ));
    }
    if !matches!(
        request.method.as_str(),
        "tools/list"
            | "tools/call"
            | "resources/list"
            | "resources/templates/list"
            | "resources/read"
            | "prompts/list"
            | "prompts/get"
    ) {
        return Err(McpError::Configuration("method is not an MCP tools/resources/prompts operation; use the task receipt API for continuation".into()));
    }
    if request.params.contains_key("task") || request.params.contains_key("_meta") {
        return Err(McpError::Configuration(
            "task and protocol metadata are managed by the runtime".into(),
        ));
    }
    Ok(())
}
async fn list_all(connection: &Connection, method: &str, key: &str) -> Result<Vec<Value>> {
    let mut result = vec![];
    let mut cursor = None::<String>;
    let mut seen = BTreeSet::new();
    loop {
        let params = cursor
            .as_ref()
            .map(|value| json!({"cursor":value}))
            .unwrap_or(json!({}));
        let page = connection.rpc(method, params, None).await?;
        let values = page
            .get(key)
            .and_then(Value::as_array)
            .ok_or_else(|| McpError::Protocol(format!("{method} omitted {key}")))?;
        result.extend(values.iter().cloned());
        if result.len() > 100_000 {
            return Err(McpError::Protocol(
                "discovery exceeds 100000 items; use paginated requests".into(),
            ));
        }
        match page.get("nextCursor").and_then(Value::as_str) {
            Some(value) => {
                if !seen.insert(value.to_owned()) {
                    return Err(McpError::Protocol("discovery cursor repeated".into()));
                }
                cursor = Some(value.into());
            }
            None => break,
        }
    }
    Ok(result)
}
