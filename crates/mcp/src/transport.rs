//! Both released MCP protocol eras; requests are never replayed after dispatch.
#[cfg(test)]
mod tests;
use crate::{
    config::Resolved, roots::Roots, store::Session, ConnectionPolicy, McpError, McpServerConfig,
    ProcessPreparer, Result,
};
use base64::Engine;
use reqwest::header::HeaderMap;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    future::{poll_fn, Future},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    task::Poll,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, Command},
    sync::{oneshot, Mutex},
};

pub(crate) const MODERN: &str = "2026-07-28";
const MAX_MESSAGE: usize = 32 * 1024 * 1024;
type Pending = Arc<std::sync::Mutex<HashMap<String, oneshot::Sender<Result<Value>>>>>;

struct ResponseWaiter<'a> {
    pending: &'a Pending,
    id: &'a str,
}

impl Drop for ResponseWaiter<'_> {
    fn drop(&mut self) {
        self.pending.lock().unwrap_or_else(|error| error.into_inner()).remove(self.id);
    }
}

pub(crate) struct Connection {
    transport: Transport,
    pub connection_id: String,
    pub version: String,
    pub info: Value,
    pub capabilities: Value,
    pub secrets: Vec<String>,
    pub credentials: String,
    pub session_root_uri: Option<String>,
    timeout: Duration,
    invoked: AtomicBool,
}
enum Transport {
    Stdio(Stdio),
    Http(Http),
}
struct Stdio {
    input: Arc<Mutex<Option<ChildStdin>>>,
    child: std::sync::Mutex<Child>,
    pending: Pending,
    alive: Arc<AtomicBool>,
    owner: aros_execution::StdioGuard,
}

struct FrameWrite<'a> {
    stdio: &'a Stdio,
    written: usize,
    total: usize,
}

impl Drop for FrameWrite<'_> {
    fn drop(&mut self) {
        if self.written > 0 && self.written < self.total {
            self.stdio.terminate();
        }
    }
}

struct Http {
    client: reqwest::Client,
    policy: ConnectionPolicy,
    url: String,
    session: std::sync::Mutex<Option<String>>,
    oauth: Option<crate::oauth::Session>,
    roots: Roots,
}

impl Drop for Stdio {
    fn drop(&mut self) {
        self.terminate();
    }
}

impl Connection {
    pub async fn open(
        config: &McpServerConfig,
        resolved: Resolved,
        saved_session: Option<Session>,
        roots: Roots,
        policy: &ConnectionPolicy,
        process_preparer: &ProcessPreparer,
    ) -> Result<Self> {
        let transport = if config.transport == "stdio" {
            Transport::Stdio(Stdio::spawn(
                config,
                &resolved,
                roots.clone(),
                policy,
                process_preparer,
            ).await?)
        } else {
            policy.check_url(
                &reqwest::Url::parse(config.url.as_ref().unwrap())
                    .map_err(|_| McpError::Configuration("MCP HTTP endpoint is invalid".into()))?,
            )?;
            let client = policy.http_client(
                reqwest::Client::builder().default_headers(resolved.headers.clone()),
            )?;
            Transport::Http(Http {
                client,
                policy: policy.clone(),
                url: config.url.clone().unwrap(),
                oauth: resolved.oauth.clone(),
                session: std::sync::Mutex::new(
                    saved_session.as_ref().map(|session| session.id.clone()),
                ),
                roots: roots.clone(),
            })
        };
        let credentials = resolved.credential_fingerprint();
        let mut connection = Self {
            transport,
            connection_id: uuid::Uuid::new_v4().to_string(),
            version: MODERN.into(),
            info: json!({}),
            capabilities: json!({}),
            secrets: resolved.secrets,
            credentials,
            session_root_uri: Some(roots.uri.clone()),
            timeout: Duration::from_millis(config.timeout_ms),
            invoked: AtomicBool::new(false),
        };
        // A retained legacy HTTP session is the task's authority. Reinitializing
        // a fresh session would silently lose its binding; 404 is surfaced.
        if let Some(session) = saved_session {
            connection.version = session.version;
            connection.info = session.info;
            connection.capabilities = session.capabilities;
            // A relocation changes the location of the same selected workspace,
            // not the retained session or remote task identity. Only sessions
            // initialized with roots/listChanged receive this notification.
            if session.last_root_uri.as_ref().is_some_and(|uri| uri != &roots.uri) {
                tokio::time::timeout(
                    connection.timeout,
                    connection.notify("notifications/roots/list_changed", json!({})),
                )
                .await
                .map_err(|_| McpError::Transport("roots change notification timed out".into()))??;
            }
            if session.last_root_uri.is_none() {
                connection.session_root_uri = None;
            }
            return Ok(connection);
        }
        if config
            .protocol_version
            .as_deref()
            .is_none_or(|v| v == MODERN)
        {
            let probe = connection
                .rpc_with_timeout(
                    "server/discover",
                    json!({}),
                    None,
                    connection.timeout.min(Duration::from_secs(5)),
                )
                .await;
            match probe {
                Ok(value) => {
                    if !value
                        .get("supportedVersions")
                        .and_then(Value::as_array)
                        .is_some_and(|versions| versions.iter().any(|v| v == MODERN))
                    {
                        return Err(McpError::Protocol(
                            "server does not support 2026-07-28".into(),
                        ));
                    }
                    connection.info = value
                        .pointer("/_meta/io.modelcontextprotocol~1serverInfo")
                        .cloned()
                        .unwrap_or(json!({}));
                    connection.capabilities =
                        value.get("capabilities").cloned().unwrap_or(json!({}));
                    return Ok(connection);
                }
                Err(error)
                    if error.modern() || config.protocol_version.as_deref() == Some(MODERN) =>
                {
                    return Err(error)
                }
                Err(error) => {
                    if matches!(&connection.transport, Transport::Http(_))
                        && !matches!(
                            error,
                            McpError::Http { status: 400 }
                                | McpError::Rpc {
                                    code: -32601 | -32602,
                                    ..
                                }
                        )
                    {
                        return Err(error);
                    }
                }
            }
        }
        connection.version = config
            .protocol_version
            .clone()
            .unwrap_or_else(|| "2025-11-25".into());
        let response=connection.rpc("initialize",json!({"protocolVersion":connection.version,"capabilities":{"roots":{"listChanged":true},"experimental":{"io.envfoundry/connection-lifecycle":{"scope":"request"}}},"clientInfo":{"name":"aros","version":env!("CARGO_PKG_VERSION")}}),None).await?;
        let version = response
            .get("protocolVersion")
            .and_then(Value::as_str)
            .ok_or_else(|| McpError::Protocol("initialize omitted protocolVersion".into()))?;
        if !matches!(
            version,
            "2025-11-25" | "2025-06-18" | "2025-03-26" | "2024-11-05"
        ) {
            return Err(McpError::Protocol(format!(
                "unsupported initialized version {version}"
            )));
        }
        connection.version = version.into();
        connection.info = response.get("serverInfo").cloned().unwrap_or(json!({}));
        connection.capabilities = response.get("capabilities").cloned().unwrap_or(json!({}));
        connection
            .notify("notifications/initialized", json!({}))
            .await?;
        Ok(connection)
    }
    pub fn alive(&self) -> bool {
        match &self.transport {
            Transport::Stdio(s) => s.alive.load(Ordering::Acquire),
            Transport::Http(_) => true,
        }
    }
    pub fn retain_session(&self) {
        self.invoked.store(true, Ordering::Release);
    }
    pub fn releasable_when_idle(&self) -> bool {
        matches!(&self.transport, Transport::Stdio(_))
            && (!self.invoked.load(Ordering::Acquire)
                || self.capabilities.pointer("/experimental/io.envfoundry~1connection-lifecycle/scope")
                    .and_then(Value::as_str) == Some("request"))
    }
    pub fn session(&self) -> Option<String> {
        match &self.transport {
            Transport::Http(h) => h.session.lock().ok().and_then(|s| s.clone()),
            _ => None,
        }
    }
    pub async fn close(&self) {
        if let Transport::Stdio(s) = &self.transport {
            s.input.lock().await.take();
            for _ in 0..20 {
                let exited = {
                    s.child
                        .lock()
                        .ok()
                        .and_then(|mut child| child.try_wait().ok())
                        .flatten()
                        .is_some()
                };
                if exited {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }
    }
    fn params(&self, mut params: Value) -> Result<Value> {
        let object = params
            .as_object_mut()
            .ok_or_else(|| McpError::Protocol("params must be an object".into()))?;
        if self.version == MODERN {
            let meta = object
                .entry("_meta")
                .or_insert_with(|| json!({}))
                .as_object_mut()
                .ok_or_else(|| McpError::Protocol("_meta must be an object".into()))?;
            meta.insert(
                "io.modelcontextprotocol/protocolVersion".into(),
                json!(MODERN),
            );
            meta.insert(
                "io.modelcontextprotocol/clientInfo".into(),
                json!({"name":"aros","version":env!("CARGO_PKG_VERSION")}),
            );
            meta.insert("io.modelcontextprotocol/clientCapabilities".into(),json!({"roots":{},"elicitation":{"form":{}},"extensions":{"io.modelcontextprotocol/tasks":{}}}));
        }
        Ok(params)
    }
    pub async fn rpc(&self, method: &str, params: Value, schema: Option<&Value>) -> Result<Value> {
        self.rpc_with_timeout(method, params, schema, self.timeout)
            .await
    }
    async fn rpc_with_timeout(
        &self,
        method: &str,
        params: Value,
        schema: Option<&Value>,
        timeout: Duration,
    ) -> Result<Value> {
        let id = uuid::Uuid::new_v4().to_string();
        let body = json!({"jsonrpc":"2.0","id":id,"method":method,"params":self.params(params)?});
        let work = async {
            match &self.transport {
                Transport::Stdio(s) => s.request(&id, &body).await,
                Transport::Http(h) => h.request(&body, &self.version, schema).await,
            }
        };
        let result = tokio::time::timeout(timeout, work).await;
        let mut result = match result {
            Ok(result) => result,
            Err(_) => {
                if let Transport::Stdio(s) = &self.transport {
                    let notice = json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":id,"reason":"request timeout"}});
                    let notification = s.send(&notice);
                    tokio::pin!(notification);
                    let _ = poll_fn(|cx| Poll::Ready(notification.as_mut().poll(cx))).await;
                }
                Err(McpError::Transport(
                    "request timed out; outcome is not known".into(),
                ))
            }
        }?;
        crate::config::redact(&mut result, &self.secrets);
        if let Some(error) = result.get("error") {
            return Err(McpError::Rpc {
                code: error.get("code").and_then(Value::as_i64).unwrap_or(-32603),
                message: error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("peer error")
                    .into(),
                data: error.get("data").cloned().unwrap_or(Value::Null),
            });
        }
        result
            .get("result")
            .cloned()
            .ok_or_else(|| McpError::Protocol("response has no result".into()))
    }
    async fn notify(&self, method: &str, params: Value) -> Result<()> {
        let body = json!({"jsonrpc":"2.0","method":method,"params":params});
        match &self.transport {
            Transport::Stdio(s) => s.send(&body).await,
            Transport::Http(h) => h.notification(&body, &self.version).await,
        }
    }
}

impl Stdio {
    fn terminate(&self) {
        self.alive.store(false, Ordering::Release);
        let pending = std::mem::take(&mut *self.pending.lock().unwrap_or_else(|error| error.into_inner()));
        for (_, sender) in pending {
            let _ = sender.send(Err(McpError::Transport(
                "stdio connection closed; outcome is not known".into(),
            )));
        }
        if self.owner.is_supervised() {
            let _ = self.owner.cancel();
            return;
        }
        if let Ok(mut child) = self.child.lock() {
            #[cfg(unix)]
            if let Some(pid) = child.id() {
                unsafe {
                    libc::kill(-(pid as i32), libc::SIGKILL);
                }
            }
            let _ = child.start_kill();
        }
    }

    async fn spawn(
        config: &McpServerConfig,
        resolved: &Resolved,
        roots: Roots,
        policy: &ConnectionPolicy,
        prepare: &ProcessPreparer,
    ) -> Result<Self> {
        let argv = std::iter::once(config.command.as_ref().unwrap().clone())
            .chain(config.args.iter().cloned())
            .collect::<Vec<_>>();
        let mut env = policy.process_environment();
        env.extend(resolved.env.clone());
        let (command, mut owner) = prepare(&argv, &resolved.cwd, &env)?.into_parts();
        let supervised = owner.is_supervised();
        let mut command = Command::from(command);
        command
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(!supervised);
        #[cfg(unix)]
        command.process_group(0);
        #[cfg(windows)]
        command.creation_flags(0x0800_0000);
        let mut child = command.spawn()?;
        if supervised {
            owner = tokio::task::spawn_blocking(move || {
                owner.started().map(|()| owner)
            }).await.map_err(|_| McpError::Transport("stdio ownership acknowledgement failed".into()))?
                .map_err(|error| McpError::Transport(error.to_string()))?;
            while !owner.admitted().map_err(|error| McpError::Transport(error.to_string()))? {
                if let Some(status) = child.try_wait()? {
                    return Err(McpError::Transport(format!("stdio supervisor exited: {status}")));
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
        let input = Arc::new(Mutex::new(child.stdin.take()));
        let output = child
            .stdout
            .take()
            .ok_or_else(|| McpError::Transport("stdio output unavailable".into()))?;
        let pending: Pending = Arc::default();
        let reader_pending = pending.clone();
        let alive = Arc::new(AtomicBool::new(true));
        let reader_alive = alive.clone();
        let writer = Arc::downgrade(&input);
        tokio::spawn(async move {
            let mut output = BufReader::new(output);
            loop {
                let mut line = Vec::new();
                match (&mut output)
                    .take((MAX_MESSAGE + 1) as u64)
                    .read_until(b'\n', &mut line)
                    .await
                {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                if line.len() > MAX_MESSAGE {
                    break;
                }
                let Ok(message) = serde_json::from_slice::<Value>(&line) else {
                    break;
                };
                if message.get("method").is_some() {
                    // Reply on the transport reader; the original tool may be
                    // waiting for this callback while holding an invocation lock.
                    if message.get("id").is_some() {
                        if let Some(writer) = writer.upgrade() {
                            if let Some(input) = writer.lock().await.as_mut() {
                                let response = roots.response(&message);
                                let mut bytes = serde_json::to_vec(&response).unwrap();
                                bytes.push(b'\n');
                                let _ = input.write_all(&bytes).await;
                            }
                        }
                    }
                } else if let Some(id) = message.get("id").and_then(Value::as_str) {
                    if let Some(sender) = reader_pending.lock().unwrap_or_else(|error| error.into_inner()).remove(id) {
                        let _ = sender.send(Ok(message));
                    }
                }
            }
            reader_alive.store(false, Ordering::Release);
            for (_, sender) in reader_pending.lock().unwrap_or_else(|error| error.into_inner()).drain() {
                let _ = sender.send(Err(McpError::Transport(
                    "stdio server disconnected; outcome is not known".into(),
                )));
            }
        });
        Ok(Self {
            input,
            child: std::sync::Mutex::new(child),
            pending,
            alive,
            owner,
        })
    }
    async fn send(&self, body: &Value) -> Result<()> {
        let mut bytes = serde_json::to_vec(body)?;
        bytes.push(b'\n');
        let mut input = self.input.lock().await;
        if !self.alive.load(Ordering::Acquire) {
            return Err(McpError::Transport("stdio connection is closed".into()));
        }
        let input = input
            .as_mut()
            .ok_or_else(|| McpError::Transport("stdio input is closed".into()))?;
        let mut frame = FrameWrite { stdio: self, written: 0, total: bytes.len() };
        while frame.written < frame.total {
            match input.write(&bytes[frame.written..]).await {
                Ok(written) if written > 0 => frame.written += written,
                _ => {
                    if frame.written == 0 { self.terminate(); }
                    return Err(McpError::Transport("stdio write failed; outcome is not known".into()));
                }
            }
        }
        Ok(())
    }
    async fn request(&self, id: &str, body: &Value) -> Result<Value> {
        let (send, recv) = oneshot::channel();
        self.pending.lock().unwrap_or_else(|error| error.into_inner()).insert(id.into(), send);
        let _waiter = ResponseWaiter { pending: &self.pending, id };
        self.send(body).await?;
        recv.await
            .map_err(|_| McpError::Transport("stdio response channel closed".into()))?
    }
}

impl Http {
    async fn send(
        &self,
        request: reqwest::RequestBuilder,
        secrets: &mut Vec<String>,
    ) -> Result<reqwest::Response> {
        if let Some(oauth) = &self.oauth {
            let (response, used) = oauth.send(&self.client, request).await?;
            secrets.extend(used);
            Ok(response)
        } else {
            self.policy.send(&self.client, request).await
        }
    }
    fn headers(&self, body: &Value, version: &str, schema: Option<&Value>) -> Result<HeaderMap> {
        let mut headers = HeaderMap::new();
        headers.insert(
            "accept",
            "application/json, text/event-stream".parse().unwrap(),
        );
        headers.insert(
            "mcp-protocol-version",
            version
                .parse()
                .map_err(|_| McpError::Protocol("invalid protocol version".into()))?,
        );
        if version == MODERN {
            headers.insert(
                "mcp-method",
                body["method"].as_str().unwrap().parse().unwrap(),
            );
            if let Some(name) = body
                .pointer("/params/name")
                .or_else(|| body.pointer("/params/uri"))
                .or_else(|| body.pointer("/params/taskId"))
                .and_then(Value::as_str)
            {
                headers.insert("mcp-name", encode_header(name).parse().unwrap());
            }
            if let Some(schema) = schema {
                for (name, path) in header_paths(schema)? {
                    let mut value = &body["params"]["arguments"];
                    for key in &path {
                        value = &value[key];
                    }
                    if value.is_null() {
                        continue;
                    }
                    let value = if let Some(text) = value.as_str() {
                        text.to_owned()
                    } else if value.is_boolean() || value.is_i64() || value.is_u64() {
                        value.to_string()
                    } else {
                        return Err(McpError::Protocol(
                            "x-mcp-header argument must be a string, integer or boolean".into(),
                        ));
                    };
                    headers.insert(
                        reqwest::header::HeaderName::from_bytes(
                            format!("mcp-param-{name}").as_bytes(),
                        )
                        .unwrap(),
                        encode_header(&value).parse().unwrap(),
                    );
                }
            }
        } else if let Some(session) = self
            .session
            .lock()
            .map_err(|_| McpError::Transport("session lock poisoned".into()))?
            .as_ref()
        {
            headers.insert(
                "mcp-session-id",
                session
                    .parse()
                    .map_err(|_| McpError::Protocol("invalid session ID".into()))?,
            );
        }
        Ok(headers)
    }
    async fn notification(&self, body: &Value, version: &str) -> Result<()> {
        let request = self
            .client
            .post(&self.url)
            .headers(self.headers(body, version, None)?)
            .json(body);
        let response = self.send(request, &mut Vec::new()).await?;
        if response.status().is_success() {
            Ok(())
        } else {
            Err(McpError::Http {
                status: response.status().as_u16(),
            })
        }
    }
    async fn request(&self, body: &Value, version: &str, schema: Option<&Value>) -> Result<Value> {
        let mut secrets = Vec::new();
        let mut value = self
            .request_inner(body, version, schema, &mut secrets)
            .await?;
        crate::config::redact(&mut value, &secrets);
        Ok(value)
    }
    async fn request_inner(
        &self,
        body: &Value,
        version: &str,
        schema: Option<&Value>,
        secrets: &mut Vec<String>,
    ) -> Result<Value> {
        let headers = self.headers(body, version, schema)?;
        let request = self
            .client
            .post(&self.url)
            .headers(headers.clone())
            .json(body);
        let response = self.send(request, secrets).await?;
        if body["method"] == "initialize" {
            if let Some(session) = response.headers().get("mcp-session-id") {
                *self.session.lock().unwrap() = Some(
                    session
                        .to_str()
                        .map_err(|_| McpError::Protocol("invalid HTTP session ID".into()))?
                        .into(),
                );
            }
        }
        let status = response.status().as_u16();
        let sse = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.starts_with("text/event-stream"));
        if !sse {
            let bytes = bounded_body(response).await?;
            let result = serde_json::from_slice::<Value>(&bytes);
            if let Ok(value) = &result {
                if value.get("error").is_some() {
                    if status == 400 && body["method"] == "server/discover" {
                        let code = value["error"]["code"].as_i64().unwrap_or(0);
                        if !matches!(code, -32022..=-32017) {
                            return Err(McpError::Http { status });
                        }
                    }
                    return Ok(value.clone());
                }
            }
            if !(200..300).contains(&status) {
                return Err(McpError::Http { status });
            }
            let result = result?;
            if result.get("id") != body.get("id") {
                return Err(McpError::Protocol(
                    "HTTP response ID differs from request".into(),
                ));
            }
            return Ok(result);
        }
        let mut cursor = None;
        match self.sse(response, body, version, &mut cursor).await {
            Ok(value) => Ok(value),
            Err(error) if version != MODERN && cursor.is_some() => {
                // Legacy SSE replay is a GET of retained events, never another
                // POST of the potentially mutating original request.
                let request = self
                    .client
                    .get(&self.url)
                    .headers(headers)
                    .header("last-event-id", cursor.as_ref().unwrap());
                let response = self.send(request, secrets).await.map_err(|resume_error| {
                    // The original POST was accepted before this event replay.
                    // Auth failure on the GET cannot authorize resending it.
                    if matches!(resume_error, crate::McpError::AuthorizationRequired { .. } | crate::McpError::OAuth(_)) {
                        McpError::Transport("Event replay needs authorization; the original request outcome remains unknown".into())
                    } else {
                        error
                    }
                })?;
                if !response.status().is_success() {
                    return Err(McpError::Http {
                        status: response.status().as_u16(),
                    });
                }
                self.sse(response, body, version, &mut cursor).await
            }
            Err(error) => Err(error),
        }
    }
    async fn sse(
        &self,
        mut response: reqwest::Response,
        body: &Value,
        version: &str,
        cursor: &mut Option<String>,
    ) -> Result<Value> {
        let mut buffer = Vec::new();
        let mut data = String::new();
        let mut size = 0;
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| McpError::Transport("SSE disconnected; outcome is not known".into()))?
        {
            size += chunk.len();
            if size > MAX_MESSAGE {
                return Err(McpError::Protocol("MCP response exceeds 32 MiB".into()));
            }
            buffer.extend_from_slice(&chunk);
            while let Some(end) = buffer.iter().position(|c| *c == b'\n') {
                let bytes: Vec<_> = buffer.drain(..=end).collect();
                let line = std::str::from_utf8(&bytes)
                    .map_err(|_| McpError::Protocol("invalid UTF-8 in SSE".into()))?
                    .trim_end_matches(['\r', '\n']);
                if line.is_empty() {
                    if data.is_empty() {
                        continue;
                    }
                    let value: Value = serde_json::from_str(data.trim_end_matches('\n'))?;
                    data.clear();
                    if value.get("id") == body.get("id") && value.get("method").is_none() {
                        return Ok(value);
                    }
                    if value.get("method").is_some()
                        && value.get("id").is_some()
                        && version != MODERN
                    {
                        self.notification(&self.roots.response(&value), version).await?;
                    }
                } else if let Some(value) = line.strip_prefix("data:") {
                    data.push_str(value.strip_prefix(' ').unwrap_or(value));
                    data.push('\n');
                } else if let Some(value) = line.strip_prefix("id:") {
                    let value = value.strip_prefix(' ').unwrap_or(value);
                    if !value.contains('\0') {
                        *cursor = Some(value.into());
                    }
                }
            }
        }
        Err(McpError::Transport(
            "SSE ended before the response; outcome is not known".into(),
        ))
    }
}
async fn bounded_body(mut response: reqwest::Response) -> Result<Vec<u8>> {
    let mut data = vec![];
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| McpError::Transport("HTTP response interrupted".into()))?
    {
        if data.len() + chunk.len() > MAX_MESSAGE {
            return Err(McpError::Protocol("MCP response exceeds 32 MiB".into()));
        }
        data.extend_from_slice(&chunk);
    }
    Ok(data)
}
fn encode_header(value: &str) -> String {
    if value.trim() == value
        && value.bytes().all(|c| c == b'\t' || (32..=126).contains(&c))
        && !(value.starts_with("=?base64?") && value.ends_with("?="))
    {
        value.into()
    } else {
        format!(
            "=?base64?{}?=",
            base64::engine::general_purpose::STANDARD.encode(value)
        )
    }
}
pub(crate) fn header_paths(schema: &Value) -> Result<Vec<(String, Vec<String>)>> {
    fn walk(
        value: &Value,
        path: &mut Vec<String>,
        reachable: bool,
        found: &mut Vec<(String, Vec<String>)>,
    ) -> Result<()> {
        if let Some(header) = value.get("x-mcp-header") {
            let name = header
                .as_str()
                .ok_or_else(|| McpError::Protocol("x-mcp-header must be a string".into()))?;
            if !reachable
                || path.is_empty()
                || name.is_empty()
                || reqwest::header::HeaderName::from_bytes(name.as_bytes()).is_err()
                || !matches!(
                    value.get("type").and_then(Value::as_str),
                    Some("string" | "integer" | "boolean")
                )
                || found
                    .iter()
                    .any(|(other, _)| other.eq_ignore_ascii_case(name))
            {
                return Err(McpError::Protocol("invalid x-mcp-header annotation".into()));
            }
            found.push((name.into(), path.clone()));
        }
        if let Some(object) = value.as_object() {
            for (key, child) in object {
                if key == "properties" {
                    if let Some(properties) = child.as_object() {
                        for (name, child) in properties {
                            path.push(name.clone());
                            walk(child, path, reachable, found)?;
                            path.pop();
                        }
                    }
                } else if child.is_object() || child.is_array() {
                    walk(child, path, false, found)?;
                }
            }
        } else if let Some(array) = value.as_array() {
            for child in array {
                walk(child, path, false, found)?;
            }
        }
        Ok(())
    }
    let mut found = vec![];
    walk(schema, &mut vec![], true, &mut found)?;
    Ok(found)
}
