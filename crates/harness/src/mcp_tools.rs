//! Runtime-owned MCP calls reuse the same tool result commit as local tools.
use crate::{
    store::emit,
    tools::{required_string, tool_value, ToolProgress},
    Harness, HarnessError, Result,
};
use aros_mcp::{McpDiscovery, McpReceipt, McpRequest, McpServerConfig, McpTaskInput};
use aros_protocol::*;
use aros_storage::{params, OptionalExtension};
use serde_json::json;
use std::time::Duration;

mod catalog;
mod servers;

pub(crate) fn error(error: aros_mcp::McpError) -> HarnessError {
    match error {
        aros_mcp::McpError::Configuration(message) => HarnessError::Configuration(message),
        aros_mcp::McpError::NotFound(message) => HarnessError::McpNotFound(message),
        aros_mcp::McpError::Conflict(message) => HarnessError::Conflict(message),
        aros_mcp::McpError::OAuth(message) => HarnessError::Configuration(message),
        aros_mcp::McpError::AuthorizationRequired { server_id } => HarnessError::Configuration(
            format!("MCP server {server_id} requires OAuth authorization in its connection panel"),
        ),
        other => HarnessError::Execution(other.to_string()),
    }
}
pub(crate) fn spec() -> ToolSpec {
    ToolSpec {
        name: "mcp".into(),
        description: "Find active MCP servers, then discover their tools/resources/prompts in searchable pages. describe loads one complete descriptor/schema; request invokes its MCP method. Remote work retains an invocation receipt; an unknown outcome is never replayed. Human task inputs use the host's input API.".into(),
        input_schema: json!({"type":"object","properties":{
            "action":{"type":"string","enum":["servers","discover","describe","request","receipt","poll","cancel"]},
            "server":{"type":"string","description":"discover/describe/request: required server_id from servers, at the top level of the call."},
            "kind":{"type":"string","enum":["tool","resource","resource_template","prompt"],"description":"discover: optional filter. describe: required kind from the selected discovery item."},
            "query":{"type":"string","description":"servers/discover: match all words against server names or descriptor names, descriptions and resource URIs."},
            "cursor":{"type":"string","description":"servers/discover: pass next_cursor to continue with the original filters. Servers continue after the last ID; a refreshed discovery catalog requires a fresh search."},
            "limit":{"type":"integer","minimum":1,"maximum":100,"default":20,"description":"servers/discover: entries per page."},
            "include_disabled":{"type":"boolean","default":false,"description":"servers: also search disabled servers and earlier package versions."},
            "key":{"type":"string","description":"describe: required exact key from discovery (tool/prompt name, resource URI or URI template)."},
            "refresh":{"type":"boolean","default":false,"description":"discover/describe: refresh the server catalog instead of reusing the saved observation."},
            "method":{"type":"string","enum":["tools/list","tools/call","resources/list","resources/templates/list","resources/read","prompts/list","prompts/get"],"description":"request: required MCP method returned by describe or discovery."},
            "params":{"type":"object","description":"request: tools/call and prompts/get take name and arguments; resources/read takes uri."},
            "include_receipt":{"type":"boolean","default":false,"description":"request: also return an invocation handle for a later explicit receipt, poll or cancel."},
            "invocation_id":{"type":"string","description":"receipt/poll/cancel: required invocation_id from an earlier MCP receipt."}
        },"required":["action"],"additionalProperties":false}),
    }
}
impl Harness {
    pub fn mcp_oauth_launch_ticket(&self, id: &str, browser: &str) -> Result<Option<String>> {
        self.inner
            .mcp
            .oauth_launch_ticket(id, browser)
            .map_err(error)
    }
    pub fn mcp_oauth_launch_matches(&self, ticket: &str) -> Result<bool> {
        self.inner.mcp.oauth_launch_matches(ticket).map_err(error)
    }
    pub fn mcp_oauth_external_callback_matches(&self, state: &str, browser: &str) -> Result<bool> {
        self.inner
            .mcp
            .oauth_external_callback_matches(state, browser)
            .map_err(error)
    }
    pub async fn launch_mcp_oauth(&self, ticket: &str, browser: &str) -> Result<String> {
        self.inner
            .mcp
            .launch_oauth(ticket, browser)
            .await
            .map_err(error)
    }
    pub fn mcp_oauth_status(&self, id: &str) -> Result<aros_mcp::McpOAuthStatus> {
        self.inner.mcp.oauth_status(id).map_err(error)
    }
    pub async fn authorize_mcp_oauth(
        &self,
        id: &str,
        redirect_uri: &str,
        browser_binding: &str,
    ) -> Result<aros_mcp::McpOAuthStatus> {
        self.inner
            .mcp
            .authorize_oauth(id, redirect_uri, browser_binding)
            .await
            .map_err(error)
    }
    pub async fn clear_mcp_oauth(&self, id: &str) -> Result<aros_mcp::McpOAuthStatus> {
        self.inner.mcp.clear_oauth(id).await.map_err(error)
    }
    pub async fn complete_mcp_oauth(
        &self,
        callback: aros_mcp::McpOAuthCallback,
        browser_binding: &str,
    ) -> Result<(aros_mcp::McpOAuthStatus, Vec<String>)> {
        let status = self
            .inner
            .mcp
            .complete_oauth(callback, browser_binding)
            .await
            .map_err(error)?;
        let ready = self.wake_mcp_oauth(&status)?;
        Ok((status, ready))
    }
    pub async fn recover_mcp_oauth(&self) -> Result<()> {
        for server in self
            .mcp_servers()?
            .into_iter()
            .filter(|s| s.oauth.is_some())
        {
            let status = self
                .inner
                .mcp
                .reconcile_oauth(&server.server_id)
                .await
                .map_err(error)?;
            self.wake_mcp_oauth(&status)?;
        }
        Ok(())
    }
    fn wake_mcp_oauth(&self, status: &aros_mcp::McpOAuthStatus) -> Result<Vec<String>> {
        let mut ready = Vec::new();
        if status.state == "authorized" {
            let mut runs: std::collections::BTreeSet<String> = self
                .inner
                .mcp
                .pending_mcp_authorization(&status.server_id)
                .map_err(error)?
                .into_iter()
                .filter_map(|r| r.run_id)
                .collect();
            {
                let connection = self
                    .inner
                    .store
                    .connection
                    .lock()
                    .map_err(|_| HarnessError::LockPoisoned)?;
                let mut query=connection.prepare(crate::store::queries::MCP_RECONNECT_RUNS)?;
                runs.extend(
                    query
                        .query_map([&status.server_id], |row| row.get::<_, String>(0))?
                        .collect::<std::result::Result<Vec<_>, _>>()?,
                );
            }
            for id in runs {
                let changed=self.inner.store.mutate(&id,|tx,snapshot|{
                    if snapshot.status!=RunStatus::Waiting || snapshot.waiting_reason.as_deref()!=Some("mcp_reconnect") {return Ok(false);}
                    snapshot.status=RunStatus::Ready;snapshot.waiting_reason=None;snapshot.error=None;
                    emit(tx,snapshot,RunEventKind::StatusChanged,json!({"status":"ready","reason":"mcp_authorized","server_id":status.server_id}))?;
                    Ok(true)
                })?;
                if changed {
                    ready.push(id);
                }
            }
        }
        Ok(ready)
    }
    /// Used again inside the final Run wait transaction: authorization can
    /// finish while another already-admitted tool is still running.
    pub(crate) fn mcp_call_can_continue(&self, call: &ToolCall) -> Result<bool> {
        match self
            .inner
            .mcp
            .receipt(&format!("mcp-{}", call.tool_call_id))
        {
            Ok(receipt) => Ok(aros_mcp::terminal(&receipt)
                || receipt.status == "queued"
                || (receipt.status == "task" && receipt.error.is_none())),
            Err(aros_mcp::McpError::NotFound(_))
                if call.name == "mcp" && matches!(call.arguments["action"].as_str(), Some("discover" | "describe")) =>
            {
                let server = required_string(&call.arguments, "server")?;
                Ok(self.mcp_oauth_status(server)?.state == "authorized")
            }
            Err(aros_mcp::McpError::NotFound(_)) => Ok(false),
            Err(error) => Err(crate::mcp_tools::error(error)),
        }
    }
    pub fn mcp_packages(&self) -> Result<Vec<aros_mcp::McpPackageState>> {
        self.inner.mcp.packages().map_err(error)
    }
    pub async fn activate_mcp_package(
        &self,
        request: aros_mcp::McpPackageRequest,
    ) -> Result<aros_mcp::McpPackageState> {
        let python = self.inner.executor.product_python(&Default::default()).ok();
        self.inner
            .mcp
            .activate_package_with_python(
                request,
                python.as_ref().map(|config| config.python.as_path()),
            )
            .await
            .map_err(error)
    }
    pub async fn start_mcp_package_activation(
        &self,
        request: aros_mcp::McpPackageRequest,
    ) -> Result<aros_mcp::McpPackageState> {
        let python = self.inner.executor.product_python(&Default::default()).ok();
        self.inner.mcp.start_package_activation(
            request,
            python.as_ref().map(|config| config.python.as_path()),
        ).await.map_err(error)
    }
    pub async fn disable_mcp_package(
        &self,
        request: aros_mcp::McpPackageRequest,
        unregister: bool,
    ) -> Result<aros_mcp::McpPackageState> {
        self.inner
            .mcp
            .disable_package(request, unregister)
            .await
            .map_err(error)
    }
    pub fn mcp_servers(&self) -> Result<Vec<McpServerConfig>> {
        self.inner.mcp.servers().map_err(error)
    }
    pub fn save_mcp_server(&self, config: McpServerConfig) -> Result<McpServerConfig> {
        self.inner.mcp.save_server(config).map_err(error)
    }
    pub async fn discover_mcp(&self, id: &str) -> Result<McpDiscovery> {
        self.inner.mcp.discover(id).await.map_err(error)
    }
    /// Default discovery surface stays bounded: callers explicitly select any
    /// direct registered schemas returned by discover_mcp for a particular Run.
    pub fn available_tools(&self) -> Result<Vec<ToolSpec>> {
        Ok(crate::tools::default_tools())
    }
    pub fn registered_mcp_tools(&self) -> Result<Vec<ToolSpec>> {
        self.inner.mcp.registered_tools().map_err(error)
    }
    pub fn mcp_receipt(&self, id: &str) -> Result<McpReceipt> {
        self.inner.mcp.receipt(id).map_err(error)
    }
    pub fn mcp_receipts(&self, server: Option<&str>, limit: usize) -> Result<Vec<McpReceipt>> {
        self.inner.mcp.receipts(server, limit).map_err(error)
    }
    pub async fn request_mcp(&self, server: &str, request: McpRequest) -> Result<McpReceipt> {
        self.inner.mcp.request(server, request).await.map_err(error)
    }
    pub async fn poll_mcp(&self, id: &str) -> Result<McpReceipt> {
        let receipt = self.inner.mcp.poll(id).await.map_err(error)?;
        let committed = receipt.clone();
        self.blocking(move |harness| harness.reconcile_mcp(&committed)).await?;
        Ok(receipt)
    }
    pub async fn cancel_mcp(&self, id: &str) -> Result<McpReceipt> {
        let receipt = self.inner.mcp.cancel(id).await.map_err(error)?;
        let committed = receipt.clone();
        self.blocking(move |harness| harness.reconcile_mcp(&committed)).await?;
        Ok(receipt)
    }
    pub async fn input_mcp(&self, id: &str, input: McpTaskInput) -> Result<McpReceipt> {
        let receipt = self
            .inner
            .mcp
            .submit_inputs(id, input)
            .await
            .map_err(error)?;
        let committed = receipt.clone();
        self.blocking(move |harness| harness.reconcile_mcp(&committed)).await?;
        Ok(receipt)
    }

    pub(crate) fn reconcile_mcp(&self, receipt: &McpReceipt) -> Result<()> {
        let (Some(run_id), Some(call_id)) = (&receipt.run_id, &receipt.tool_call_id) else {
            return Ok(());
        };
        if receipt.invocation_id != format!("mcp-{call_id}") {
            return Ok(());
        }
        self.inner.store.mutate(run_id,|transaction,snapshot|{
            let pending:Option<String>=transaction.query_row(crate::store::queries::MCP_PENDING_CALL,params![run_id,call_id],|row|row.get(0)).optional()?;
            if let Some(call)=pending {
                let call:ToolCall=serde_json::from_str(&call)?;
                if !(call.name=="mcp"||call.name.starts_with("mcp_")){return Err(HarnessError::Conflict("MCP receipt cannot complete another tool".into()));}
                if aros_mcp::terminal(receipt){let result=aros_mcp::tool_result(receipt,call_id).map_err(error)?;crate::tools::commit_result(transaction,snapshot,&call,&result)?;}
                else if matches!(receipt.status.as_str(), "task"|"input_required"|"queued"|"authorization_required") {
                    transaction.execute(crate::reconciliation::REATTACH, params![run_id,call_id])?;
                }
                if snapshot.status==RunStatus::Waiting&&matches!(snapshot.waiting_reason.as_deref(),Some("mcp_input"|"mcp_reconnect"|"uncertain_tool"))&&matches!(receipt.status.as_str(),"task"|"input_required"|"queued"|"authorization_required"|"completed"|"failed"|"cancelled") {
                    crate::reconciliation::settle_result_wait(transaction,snapshot,None,call_id)?;
                }
            }Ok(())
        })
    }
    pub(crate) async fn mcp_tool(&self, id: &str, call: &ToolCall, tools: &[ToolSpec]) -> Result<ToolProgress> {
        let state_changed = self.inner.store.state_notify_for(id)?;
        let cancelled = async {
            loop {
                let notified = state_changed.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if matches!(self.blocking_run(id, Self::control_state).await?.0,
                    RunStatus::Cancelling | RunStatus::Cancelled) {
                    return Ok::<_, HarnessError>(());
                }
                notified.await;
            }
        };
        tokio::select! {
            biased;
            result = self.execute_mcp_tool(id, call, tools) => result,
            result = cancelled => {
                result?;
                Ok(ToolProgress::Waiting)
            }
        }
    }

    async fn execute_mcp_tool(&self, id: &str, call: &ToolCall, tools: &[ToolSpec]) -> Result<ToolProgress> {
        let invocation_id = format!("mcp-{}", call.tool_call_id);
        let include_receipt = call.name == "mcp" && call.arguments["action"] == "request"
            && call.arguments.get("include_receipt").map(|value| value.as_bool().ok_or_else(||
                HarnessError::InvalidRequest("include_receipt must be a boolean".into())))
                .transpose()?.unwrap_or(false);
        let (server, method, params) = if call.name == "mcp" {
            match required_string(&call.arguments, "action")? {
                "servers" => {
                    let selection = servers::Request::parse(call.arguments.clone())?;
                    let schema = tools.iter()
                        .find(|tool| tool.name == "mcp")
                        .map(|tool| &tool.input_schema);
                    let cursor_declared = schema
                        .and_then(|schema| schema.pointer("/properties/cursor")).is_some();
                    let history_declared = schema
                        .and_then(|schema| schema.pointer("/properties/include_disabled")).is_some();
                    let registry = self.inner.mcp.clone();
                    let value = tokio::task::spawn_blocking(move || {
                        selection.project(
                            registry.servers().map_err(error)?, cursor_declared, history_declared,
                        )
                    }).await.map_err(|error| HarnessError::Execution(error.to_string()))??;
                    return Ok(ToolProgress::Finished(tool_value(call, value)));
                }
                "discover" | "describe" => {
                    // A frozen older catalog cannot describe the compact
                    // entries. Keep its original complete discovery response.
                    let compact = tools.iter().find(|tool| tool.name == "mcp")
                        .and_then(|tool| tool.input_schema.pointer("/properties/action/enum"))
                        .and_then(serde_json::Value::as_array)
                        .is_some_and(|actions| actions.iter().any(|action| action == "describe"));
                    if !compact && call.arguments["action"] == "describe" {
                        return Err(HarnessError::InvalidRequest("describe is not declared by this Run's MCP catalog".into()));
                    }
                    let selection = catalog::Request::parse(if compact { call.arguments.clone() } else {
                        json!({"action":"discover","server":required_string(&call.arguments,"server")?})
                    })?;
                    let server = selection.server();
                    let saved = if !compact || selection.refresh() { None } else {
                        let registry = self.inner.mcp.clone();
                        let server = server.to_owned();
                        tokio::task::spawn_blocking(move || registry.cached_discovery(&server))
                            .await.map_err(|error| HarnessError::Execution(error.to_string()))?
                            .map_err(error)?
                    };
                    let observed = match saved {
                        Some(discovery) => Ok(discovery),
                        None => self.inner.mcp.discover(server).await,
                    };
                    let discovery = match observed {
                        Ok(discovery) => discovery,
                        Err(
                            error @ (aros_mcp::McpError::AuthorizationRequired { .. }
                            | aros_mcp::McpError::OAuth(_)),
                        ) => {
                            let mut info = error.info();
                            info.details.insert("server_id".into(), json!(server));
                            return Ok(ToolProgress::Suspended {
                                reason: "mcp_reconnect",
                                error: Some(info),
                                evidence: json!({"server_id":server,"oauth":self.mcp_oauth_status(server)?}),
                            });
                        }
                        Err(error) => return Err(crate::mcp_tools::error(error)),
                    };
                    // Searching/hashing a large catalog must not occupy the
                    // async model worker or change this Run's frozen tools.
                    let value = tokio::task::spawn_blocking(move || {
                        if compact { selection.project(discovery) }
                        else { Ok(discovery_view(&discovery)) }
                    })
                        .await.map_err(|error| HarnessError::Execution(error.to_string()))??;
                    return Ok(ToolProgress::Finished(tool_value(
                        call,
                        value,
                    )));
                }
                "receipt" | "poll" | "cancel" => {
                    let receipt_id = required_string(&call.arguments, "invocation_id")?;
                    let receipt = match call.arguments["action"].as_str().unwrap() {
                        "receipt" => self.mcp_receipt(receipt_id)?,
                        "poll" => self.poll_mcp(receipt_id).await?,
                        _ => self.cancel_mcp(receipt_id).await?,
                    };
                    let mut result = tool_value(call, receipt_view(&receipt));
                    result.is_error = receipt.error.is_some()
                        || matches!(receipt.status.as_str(), "failed" | "cancelled" | "unknown");
                    return Ok(ToolProgress::Finished(result));
                }
                "request" => (
                    required_string(&call.arguments, "server")?.to_owned(),
                    required_string(&call.arguments, "method")?.to_owned(),
                    call.arguments.get("params").cloned().unwrap_or(json!({})),
                ),
                _ => return Err(HarnessError::InvalidRequest("unknown MCP action".into())),
            }
        } else {
            let (server, name) = self
                .inner
                .mcp
                .registered_target(&call.name)
                .map_err(error)?
                .ok_or_else(|| {
                    HarnessError::Configuration(
                        "MCP tool registration is unavailable; rediscover its configured server"
                            .into(),
                    )
                })?;
            (
                server,
                "tools/call".into(),
                json!({"name":name,"arguments":call.arguments}),
            )
        };
        if method == "tools/call" && self.blocking_run(id, Self::tool_context).await?.write_scope.is_some() {
            // An existing invocation is observed through its original receipt;
            // changing discovery later never replays its accepted action.
            let accepted = match self.inner.mcp.receipt(&invocation_id) {
                Ok(receipt) => receipt.run_id.as_deref()==Some(id) && receipt.tool_call_id.as_deref()==Some(call.tool_call_id.as_str()),
                Err(aros_mcp::McpError::NotFound(_)) => false,
                Err(error) => return Err(crate::mcp_tools::error(error)),
            };
            if !accepted && !self.inner.mcp.tool_declares_read_only(&server,required_string(&params,"name")?).await.map_err(error)? {
                return Err(HarnessError::InvalidRequest("this Run has a filesystem write_scope; the configured MCP tool does not declare read-only behavior and cannot inherit the local filesystem boundary".into()));
            }
        }
        let request = McpRequest {
            invocation_id: invocation_id.clone(),
            method,
            params: params
                .as_object()
                .cloned()
                .ok_or_else(|| HarnessError::InvalidRequest("MCP params must be an object".into()))?
                .into_iter()
                .collect(),
            run_id: Some(id.into()),
            tool_call_id: Some(call.tool_call_id.clone()),
        };
        let mut receipt = self.request_mcp(&server, request).await?;
        let state_changed = self.inner.store.state_notify_for(id)?;
        let mut next_poll = tokio::time::Instant::now() + Duration::from_millis(250);
        loop {
            let notified = state_changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if aros_mcp::terminal(&receipt) {
                let mut result = aros_mcp::tool_result(&receipt, &call.tool_call_id).map_err(error)?;
                if include_receipt && receipt.status == "completed" && receipt.error.is_none() {
                    result.content.push(ContentBlock::Text { text: json!({"mcp_receipt":{
                        "invocation_id":receipt.invocation_id,"status":receipt.status}}).to_string() });
                }
                return Ok(ToolProgress::Finished(result));
            }
            let (status, _) = self.blocking_run(id, Self::control_state).await?;
            if status == RunStatus::Paused
                || self
                    .inner
                    .shutting_down
                    .load(std::sync::atomic::Ordering::Acquire)
            {
                return Ok(ToolProgress::Waiting);
            }
            if matches!(status, RunStatus::Cancelling | RunStatus::Cancelled) {
                let _ = self.inner.mcp.cancel(&invocation_id).await;
                return Ok(ToolProgress::Waiting);
            }
            let reason = if matches!(receipt.status.as_str(), "unknown" | "dispatching") {
                Some("uncertain_tool")
            } else if receipt.error.is_some() {
                Some("mcp_reconnect")
            } else if receipt.status == "input_required" {
                Some("mcp_input")
            } else {
                None
            };
            if let Some(reason) = reason {
                if reason == "uncertain_tool" {
                    let call = call.clone();
                    self.blocking_run(id, move |harness, id| harness.mark_tool_uncertain(id, &call)).await?;
                }
                // The receipt is already durable. Other calls admitted by this
                // same model response may continue before the Run waits.
                return Ok(ToolProgress::Suspended {
                    reason,
                    error: receipt.error.clone(),
                    evidence: json!({"mcp":receipt}),
                });
            }
            tokio::select! {
                _ = tokio::time::sleep_until(next_poll) => {
                    receipt = self.poll_mcp(&invocation_id).await?;
                    next_poll = tokio::time::Instant::now() + Duration::from_millis(250);
                }
                _ = notified => {}
            }
        }
    }
    pub(crate) async fn cancel_run_mcp(&self, id: &str) -> Result<()> {
        let calls = self.blocking_run(id, |harness, id| {
            let connection = harness
                .inner
                .store
                .connection
                .lock()
                .map_err(|_| HarnessError::LockPoisoned)?;
            let mut query=connection.prepare(crate::store::queries::MCP_LIVE_CALLS)?;
            let calls = query
                .query_map([id], |row| row.get::<_, String>(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            drop(query);
            drop(connection);
            let mut pending = Vec::new();
            for call in calls {
                if let Ok(receipt) = harness.inner.mcp.receipt(&format!("mcp-{call}")) {
                    if (receipt.task_id.is_some()
                        || matches!(receipt.status.as_str(), "authorization_required" | "queued"))
                        && !aros_mcp::terminal(&receipt)
                    {
                        pending.push(receipt.invocation_id);
                    }
                }
            }
            Ok(pending)
        }).await?;
        for call in calls {
            let _ = self.inner.mcp.cancel(&call).await;
        }
        Ok(())
    }
}

fn discovery_view(discovery: &McpDiscovery) -> serde_json::Value {
    json!({"server_id":discovery.server_id,"server_info":discovery.server_info,
        "capabilities":discovery.capabilities,"tools":discovery.tools,
        "resources":discovery.resources,"resource_templates":discovery.resource_templates,
        "prompts":discovery.prompts})
}

fn receipt_view(receipt: &McpReceipt) -> serde_json::Value {
    let mut value = json!({"invocation_id":receipt.invocation_id,"server_id":receipt.server_id,
        "method":receipt.method,"status":receipt.status});
    for (key, field) in [
        ("task_id", receipt.task_id.as_ref().map(|value| json!(value))),
        ("task", receipt.task.clone()), ("result", receipt.result.clone()),
        ("error", receipt.error.as_ref().map(|value| json!(value))),
    ] {
        if let Some(field) = field { value[key] = field; }
    }
    if receipt.cancel_requested { value["cancel_requested"] = json!(true); }
    if receipt.cancel_acknowledged { value["cancel_acknowledged"] = json!(true); }
    value
}

#[cfg(test)]
mod view_tests {
    use super::*;

    #[test]
    fn requested_mcp_observations_keep_task_handles_and_author_data() {
        let receipt = McpReceipt { invocation_id:"observe-this".into(), server_id:"science".into(),
            method:"tools/call".into(), status:"task".into(), run_id:Some("internal-run".into()),
            tool_call_id:Some("internal-call".into()), protocol_version:Some("internal-protocol".into()),
            task_id:Some("remote-task".into()), task:Some(json!({"progress":0.5})),
            result:Some(json!({"sha256":"author digest","run_id":"author experiment"})), ..Default::default() };
        let view = receipt_view(&receipt);
        assert_eq!(view["invocation_id"], "observe-this");
        assert_eq!(view["task_id"], "remote-task");
        assert_eq!(view["result"], receipt.result.clone().unwrap());
        assert_eq!(view["task"], json!({"progress":0.5}));
        for key in ["run_id", "tool_call_id", "protocol_version", "created_at", "updated_at"] {
            assert!(view.get(key).is_none());
        }
        let discovery = McpDiscovery { server_id:"science".into(), protocol_version:"internal".into(),
            tools:vec![json!({"name":"derive","inputSchema":{"sha256":{"description":"scientific input"}},
                "_meta":{"run_id":"author method"}})], ..Default::default() };
        let view = discovery_view(&discovery);
        assert_eq!(view["tools"], json!(discovery.tools));
        assert!(view.get("registered_tools").is_none());
        assert!(view.get("protocol_version").is_none());
    }
}
