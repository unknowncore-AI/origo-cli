//! Background computations use execution receipts, not another job database.
//! A completed start tool result releases the model loop while its process stays
//! supervised. Later Runs in the same Scope can observe it; control remains
//! with the original Session/Loop even when the owning Step has completed.
//! Run cancellation owns only execution IDs admitted by that Run's start calls;
//! execution_id on a later status/output ToolResult is a reference, not adoption.
use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use aros_execution::{LocalExecutor, OutputStream};
use aros_protocol::{
    ExecutionLimits, ExecutionReceipt, ExecutionRequest, ExecutionResources, ExecutionStatus,
    RunStatus, ToolCall, ToolResult, ToolSpec,
};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::tools::tool_value;
use crate::{Harness, HarnessError, Result};

const USAGE: &str = "Start and observe background computation in this research workspace. environments lists interpreter/toolchain versions; backends lists execution targets; resources inspects the local resource pool; start.resources reserves CPU, memory and GPUs (GPU default 0). Explicit CPU/memory amounts also cap that container job; limits may restrict it further. Pass an exact environment_ref to start or shell to select an interpreter/toolchain version. start returns an execution_id immediately so you can continue other work; it requires command (explicit argv), with optional cwd, env, timeout_ms and max_output_bytes (optional retained bytes per stream; omitted output is kept on disk). status/output/wait/collect/extend/cancel require execution_id from a job in this user/workspace/project scope. output reads stdout or stderr using byte offset; continue with next_offset. status returns the latest stored observation and requests a native refresh. wait is observation only (default 1000 ms, capped at 30000 ms); a timeout does not cancel. collect returns bounded terminal output and artifact references without acknowledging automatic delivery. Terminal results enter this Run once at its next safe model boundary; results from finished Runs remain in the session inbox. extend increases timeout_ms to a new total running time for a live local or container background job, excluding confirmed pauses; it never restarts one. cancel requests process-tree cancellation; observe the receipt for actual exit. Unknown process outcomes are reported without replay.";

const MAX_PAGE: usize = 65_536;
const MAX_WAIT_MS: u64 = 30_000;
const WAIT_SLICE: Duration = Duration::from_millis(100);

pub(crate) fn command_schema() -> Value {
    json!({
        "type": "array", "items": {"type": "string"}, "minItems": 1,
        "description": r#"Pass the program first, then one string per argument, e.g. ["python3","-c","print(2+2)"]. No implicit shell. For pipes, redirects or heredocs, invoke an installed shell explicitly, e.g. ["sh","-c","printf x | wc -c"] on POSIX or ["powershell.exe","-NoProfile","-Command","1..3 | Measure-Object"] on Windows."#
    })
}

pub(crate) fn command_arguments(value: Value) -> serde_json::Result<Vec<String>> {
    match value {
        Value::String(encoded) => serde_json::from_str(&encoded),
        value => serde_json::from_value(value),
    }
}

fn deserialize_command<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Vec<String>, D::Error> {
    command_arguments(Value::deserialize(deserializer)?).map_err(serde::de::Error::custom)
}

pub(crate) fn action_schema(actions: &[&str], required: &[&str], optional: &[&str]) -> Value {
    let mut properties = serde_json::Map::new();
    properties.insert("action".into(), json!({"enum":actions}));
    for field in required.iter().chain(optional) {
        properties.insert((*field).into(), json!({}));
    }
    let required = std::iter::once("action").chain(required.iter().copied()).collect::<Vec<_>>();
    json!({"properties":properties,"required":required,"additionalProperties":false})
}

pub(crate) fn spec() -> ToolSpec {
    let mut spec = ToolSpec {
        name: "job".into(),
        description: "Start or observe background commands. software finds installed tools by name or domain; query an exact ID or program for its command. environments lists dependency sets and commands. backends/resources describe execution locations and capacity. Use help for job control and result delivery.".into(),
        input_schema: json!({
            "type":"object", "properties":{
                "action":{"type":"string"},
                "query":{"type":"string","description":"For software: an installed program, capability or domain. Omit for domains."},
                "command":command_schema(),
                "cwd":{"type":"string","default":".","description":"Local research directory, or the selected server's remote workspace."},
                "backend_id":{"type":"string","description":"Omit to use the assigned execution backend. Use the backend returned with a software/environment selection; environments also accepts it as a filter."},
                "include_unavailable":{"type":"boolean","default":false,"description":"For environments: include disabled or unavailable registered versions. By default, list currently executable environments."},
                "environment_ref":crate::tools::execution_environment_schema(),
                "environment_scope":{"type":"string","description":"Toolchain writable scope relative to the current research directory; defaults to cwd. Use ../ to reach shared files."},
                "limits":crate::tools::execution_limits_schema(),
                "resources":serde_json::from_str::<Value>(aros_protocol::SCHEMA_JSON).expect("bundled protocol schema")["$defs"]["ExecutionResources"].clone(),
                "env":{"type":"object","additionalProperties":{"type":"string"}},
                "timeout_ms":{"type":"integer","minimum":1,"description":"Optional total execution deadline; extend sets a new total without restarting."},
                "max_output_bytes":{"type":"integer","minimum":0,"description":"Optional retained bytes per stream. Omit to keep complete output on disk."},
                "execution_id":{"type":"string","description":"Existing job for status/output/wait/collect/extend/cancel."},
                "stream":{"type":"string","enum":["stdout","stderr"],"default":"stdout"},
                "offset":{"type":"integer","minimum":0,"default":0},
                "max_bytes":{"type":"integer","minimum":1,"maximum":65536,"default":32768},
                "wait_ms":{"type":"integer","minimum":0,"maximum":30000,"default":1000,"description":"Only for action=wait: milliseconds to observe an existing job; reaching this deadline does not cancel it."}
            }, "required":["action"], "additionalProperties":false,
            "anyOf":[
                action_schema(&["help","backends","resources"], &[], &[]),
                action_schema(&["software"], &[], &["query"]),
                action_schema(&["environments"], &[], &["refresh","include_unavailable","environment_ref","backend_id"]),
                action_schema(&["start"], &["command"], &["cwd","env","timeout_ms","max_output_bytes","backend_id","environment_ref","environment_scope","limits","resources"]),
                action_schema(&["status","collect","cancel"], &["execution_id"], &[]),
                action_schema(&["output"], &["execution_id"], &["stream","offset","max_bytes"]),
                action_schema(&["wait"], &["execution_id"], &["wait_ms"]),
                action_schema(&["extend"], &["execution_id","timeout_ms"], &[])
            ]
        }),
    };
    spec.input_schema["properties"]["resources"]["description"] = json!("CPU/memory/GPU reservation. Explicit CPU/memory amounts also cap this job on container backends. job resources shows capacity and defaults; GPUs default to zero.");
    spec.input_schema["properties"]["refresh"] = serde_json::from_str::<Value>(aros_protocol::SCHEMA_JSON)
        .expect("bundled protocol schema")["$defs"]["ExecutionEnvironmentQuery"]["properties"]["refresh"].clone();
    let refresh = &mut spec.input_schema["properties"]["refresh"];
    refresh["description"] = format!("Only for action=environments: {}",
        refresh["description"].as_str().unwrap_or("Refresh the registered environment list.")).into();
    crate::environment_tools::extend_spec(&mut spec);
    spec.input_schema["properties"]["action"]["enum"] = spec.input_schema["anyOf"]
        .as_array().expect("job actions").iter()
        .flat_map(|branch| branch["properties"]["action"]["enum"].as_array().expect("action names").iter().cloned())
        .collect();
    spec
}

pub(crate) fn invalid_arguments(arguments: &Value, error: serde_json::Error) -> HarnessError {
    let mut message = format!("invalid job arguments: {error}");
    let schema = spec().input_schema;
    let actions = schema["anyOf"].as_array().expect("job actions");
    if let (Some(fields), Some(selected)) = (arguments.as_object(), actions.iter().find(|branch| {
        branch["properties"]["action"]["enum"].as_array().expect("action names").contains(&arguments["action"])
    })) {
        for field in fields.keys().filter(|field| selected["properties"].get(*field).is_none()) {
            let alternatives = actions.iter().filter(|branch| branch["properties"].get(field).is_some())
                .flat_map(|branch| branch["properties"]["action"]["enum"].as_array().expect("action names"))
                .map(|action| format!("action={action}"))
                .collect::<Vec<_>>();
            if !alternatives.is_empty() {
                message.push_str(&format!("; {field} is available with {}", alternatives.join(" or ")));
            }
        }
    }
    HarnessError::InvalidRequest(message)
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Action {
    Help,
    Software { #[serde(default)] query: String },
    Environments {
        #[serde(default)] refresh: bool,
        #[serde(default)] include_unavailable: bool,
        #[serde(default)] environment_ref: Option<crate::environment_tools::EnvironmentSelection>,
        #[serde(default)] backend_id: Option<String>,
    },
    Backends,
    Resources,
    Start {
        #[serde(deserialize_with = "deserialize_command")]
        command: Vec<String>,
        #[serde(default = "default_cwd")]
        cwd: String,
        #[serde(default)]
        env: BTreeMap<String, String>,
        #[serde(default)]
        timeout_ms: Option<u64>,
        #[serde(default)]
        max_output_bytes: Option<u64>,
        #[serde(default)]
        backend_id: Option<String>,
        #[serde(default)]
        environment_ref: Option<crate::environment_tools::EnvironmentSelection>,
        #[serde(default)]
        environment_scope: Option<String>,
        #[serde(default)]
        limits: ExecutionLimits,
        #[serde(default)]
        resources: Option<ExecutionResources>,
    },
    Status {
        execution_id: String,
    },
    Output {
        execution_id: String,
        #[serde(default)]
        stream: OutputStream,
        #[serde(default)]
        offset: u64,
        #[serde(default = "default_page")]
        max_bytes: u64,
    },
    Wait {
        execution_id: String,
        #[serde(default = "default_wait")]
        wait_ms: u64,
    },
    Collect {
        execution_id: String,
    },
    Extend {
        execution_id: String,
        timeout_ms: u64,
    },
    Cancel {
        execution_id: String,
    },
}

fn default_cwd() -> String {
    ".".into()
}
fn default_page() -> u64 {
    32_768
}
fn default_wait() -> u64 {
    1000
}

pub(crate) async fn invoke(harness: &Harness, run_id: &str, call: &ToolCall) -> Result<ToolResult> {
    if let Some(result) = crate::environment_tools::invoke(harness,run_id,call).await? { return Ok(result); }
    let action: Action = serde_json::from_value(call.arguments.clone())
        .map_err(|error| invalid_arguments(&call.arguments, error))?;
    // Waiting yields both async and blocking workers between receipt samples.
    // Other file/receipt operations run off the reactor.
    if let Action::Wait {
        execution_id,
        wait_ms,
    } = action
    {
        return wait(
            harness,
            run_id,
            call,
            &execution_id,
            wait_ms.min(MAX_WAIT_MS),
        )
        .await;
    }
    let harness = harness.clone();
    let run_id = run_id.to_string();
    let call = call.clone();
    tokio::task::spawn_blocking(move || invoke_blocking(&harness, &run_id, &call, action))
        .await
        .map_err(|error| HarnessError::Execution(error.to_string()))?
}

fn invoke_blocking(
    harness: &Harness,
    run_id: &str,
    call: &ToolCall,
    action: Action,
) -> Result<ToolResult> {
    let executor = &harness.inner.executor;
    match action {
        Action::Help => Ok(tool_value(call, json!({"usage":USAGE,"environment_usage":crate::environment_tools::USAGE}))),
        Action::Software { query } => {
            harness.run_identity(run_id)?;
            let state = harness.inner.store.get_state(run_id)?;
            let mut view = executor.lookup_software(&query).map_err(execution)?;
            view["catalog"] = json!(crate::scope_paths::display(&state.spec.working_directory, "System/software/catalog.json"));
            Ok(tool_value(call, view))
        }
        Action::Environments { refresh, include_unavailable, environment_ref, backend_id } => {
            harness.run_identity(run_id)?;
            let directory = harness.inner.store.get_state(run_id)?.spec.working_directory.clone();
            let scope = harness.tool_context(run_id)?.write_scope;
            if refresh && scope.is_some() {
                return Err(HarnessError::InvalidRequest("write_scope does not permit refreshing shared software catalogs".into()));
            }
            if refresh { executor.refresh_local_software().map_err(execution)?; }
            let reference = environment_ref.map(|selection| selection.resolve(executor, backend_id.as_deref())).transpose()?;
            let environments = executor.execution_environments_for_scope(scope.as_ref()).map_err(execution)?;
            let matching = environments.iter().filter(|item| {
                backend_id.as_ref().is_none_or(|backend| backend == &item.backend_id)
                    && reference.as_ref().is_none_or(|reference| reference == &item.reference)
            }).collect::<Vec<_>>();
            let unavailable_count = matching.iter().filter(|item| !item.available).count();
            let visible = matching.into_iter().filter(|item| {
                item.available || include_unavailable || reference.is_some()
            }).map(|item| crate::environment_tools::descriptor_view(executor, item)).collect::<Vec<_>>();
            Ok(tool_value(
                call,
                json!({"environments":visible,"unavailable_count":unavailable_count,
                    "local_software": {"commands":crate::scope_paths::display(&directory, "System/software/catalog.json"), "python":crate::scope_paths::display(&directory, "System/env/discovered.json"),
                        "refresh":"job(action=\"environments\", refresh=true)", "refreshed":refresh}}),
            ))
        }
        Action::Backends => {
            harness.run_identity(run_id)?;
            let directory = harness.inner.store.get_state(run_id)?.spec.working_directory.clone();
            let backends = executor.backend_capabilities().map_err(execution)?;
            Ok(tool_value(
                call,
                json!({"backends":backends.iter().map(|backend| model_backend(backend, &directory)).collect::<Vec<_>>()}),
            ))
        }
        Action::Resources => {
            harness.run_identity(run_id)?;
            let snapshot = executor.resource_snapshot().map_err(execution)?.map(|snapshot| {
                let mut view = serde_json::to_value(snapshot).expect("resource snapshot is JSON");
                view.as_object_mut().expect("resource snapshot").remove("pool_id");
                for section in ["capacity", "used"] {
                    for gpu in view[section]["gpus"].as_array_mut().expect("resource GPUs") {
                        gpu.as_object_mut().expect("resource GPU").remove("device_id");
                    }
                }
                view
            });
            Ok(tool_value(
                call,
                json!({"configured":snapshot.is_some(),"scope":"local_host","snapshot":snapshot}),
            ))
        }
        Action::Start {
            command,
            cwd,
            env,
            timeout_ms,
            max_output_bytes,
            backend_id,
            environment_ref,
            environment_scope,
            limits,
            resources,
        } => {
            harness.run_identity(run_id)?;
            if command.first().is_none_or(|program| program.is_empty()) {
                return Err(HarnessError::InvalidRequest(
                    "job start command must include a program".into(),
                ));
            }
            if timeout_ms == Some(0) {
                return Err(HarnessError::InvalidRequest(
                    "timeout_ms must be positive or omitted".into(),
                ));
            }
            start_background(harness, run_id, call, "start", ExecutionRequest {
                command,
                cwd,
                env,
                timeout_ms,
                max_output_bytes,
                backend_id,
                environment_scope,
                limits,
                resources,
                ..ExecutionRequest::default()
            }, environment_ref)
        }
        Action::Collect { execution_id } => {
            let receipt = scoped_receipt(harness, run_id, &execution_id)?;
            if !receipt.status.is_terminal() {
                return receipt_result(call, "collect", receipt, Some(json!({"ready":false})));
            }
            let mut details = json!({"ready":true});
            let mut errors = BTreeMap::new();
            for (stream, field) in [(OutputStream::Stdout, "stdout_output"), (OutputStream::Stderr, "stderr_output")] {
                match output_page(executor, &receipt, stream, 0, 8192) {
                    Ok(output) => details[field] = output,
                    Err(error) => {
                        details[field] = Value::Null;
                        errors.insert(stream.as_str(), error);
                    }
                }
            }
            if !errors.is_empty() {
                details["output_errors"] = json!(errors);
            }
            receipt_result(call, "collect", receipt, Some(details))
        }
        Action::Extend {
            execution_id,
            timeout_ms,
        } => {
            scoped_control_receipt(harness, run_id, &execution_id)?;
            let extension = executor
                .extend(&execution_id, timeout_ms)
                .map_err(execution)?;
            let receipt = scoped_receipt(harness, run_id, &execution_id)?;
            receipt_result(
                call,
                "extend",
                receipt,
                Some(json!({"extension":extension})),
            )
        }
        Action::Status { execution_id } => receipt_result(
            call,
            "status",
            scoped_receipt(harness, run_id, &execution_id)?,
            None,
        ),
        Action::Cancel { execution_id } => {
            scoped_control_receipt(harness, run_id, &execution_id)?;
            let receipt = executor.request_cancel(&execution_id).map_err(execution)?;
            receipt_result(call, "cancel", receipt, None)
        }
        Action::Output {
            execution_id,
            stream,
            offset,
            max_bytes,
        } => {
            if max_bytes == 0 {
                return Err(HarnessError::InvalidRequest(
                    "max_bytes must be positive".into(),
                ));
            }
            let receipt = scoped_receipt(harness, run_id, &execution_id)?;
            let output = output_page(
                executor,
                &receipt,
                stream,
                offset,
                max_bytes.min(MAX_PAGE as u64) as usize,
            );
            let details = match output {
                Ok(output) => json!({"output":output}),
                Err(error) => json!({"output":null,"output_errors":{stream.as_str():error}}),
            };
            receipt_result(call, "output", receipt, Some(details))
        }
        Action::Wait { .. } => unreachable!("wait handled asynchronously"),
    }
}

/// Both ordinary jobs and environment preparation use the same stable identity,
/// cancellation ownership and recoverable result inbox.
pub(crate) fn start_background(
    harness: &Harness,
    run_id: &str,
    call: &ToolCall,
    action: &str,
    mut request: ExecutionRequest,
    environment: Option<crate::environment_tools::EnvironmentSelection>,
) -> Result<ToolResult> {
    let execution_id = format!("job-{}", call.tool_call_id);
    request.execution_id = execution_id.clone();
    request.run_id = Some(run_id.into());
    request.tool_call_id = Some(call.tool_call_id.clone());
    let context = harness.tool_context(run_id)?;
    request.write_scope = context.write_scope;
    let request = crate::environment_tools::execution_request(&harness.inner.executor, request, environment)?;
    harness.watch_job(run_id, call, &execution_id)?;
    match harness.inner.executor.start_background(request) {
        Ok(receipt) => receipt_result(call, action, receipt, None),
        Err(error) => {
            harness.forget_unstarted_job(&execution_id)?;
            Err(execution(error))
        }
    }
}

/// Execution ownership is immutable. Current receipt state comes from execution;
/// scope identity comes from the owning persisted Run, including across resumes.
/// Resolve scope before native observation; a slow backend cannot consume an
/// observation wait before its requested duration even starts.
pub(crate) fn scoped_receipt(harness: &Harness, run_id: &str, id: &str) -> Result<ExecutionReceipt> {
    scoped_receipt_snapshot(harness, run_id, id)?;
    harness.inner.executor.receipt_observed(id).map_err(execution)?
        .ok_or_else(|| HarnessError::InvalidRequest(format!("job execution not found: {id}")))
}

pub(crate) fn scoped_receipt_snapshot(harness: &Harness, run_id: &str, id: &str) -> Result<ExecutionReceipt> {
    let (caller, _) = harness.run_identity(run_id)?;
    let receipt = harness
        .inner
        .executor
        .receipt_snapshot(id)
        .map_err(execution)?
        .ok_or_else(|| HarnessError::InvalidRequest(format!("job execution not found: {id}")))?;
    let owner_id = receipt
        .run_id
        .as_deref()
        .filter(|id| !id.is_empty())
        .ok_or_else(|| {
            HarnessError::InvalidRequest(
                "manual execution has no Run scope and is not available to job tools".into(),
            )
        })?;
    if receipt.tool_call_id.is_none() {
        return Err(HarnessError::InvalidRequest(
            "execution was not started by an automatic tool call".into(),
        ));
    }
    let (owner, _) = harness.run_identity(owner_id)?;
    if owner != caller {
        return Err(HarnessError::InvalidRequest(
            "job execution belongs to a different Run scope".into(),
        ));
    }
    Ok(receipt)
}

fn scoped_control_receipt(harness: &Harness, run_id: &str, id: &str) -> Result<ExecutionReceipt> {
    let receipt = scoped_receipt(harness, run_id, id)?;
    let (_, caller) = harness.run_identity(run_id)?;
    let (_, owner) = harness.run_identity(receipt.run_id.as_deref().expect("scoped receipt owner"))?;
    if !crate::jobs::same_loop(&owner, &caller) {
        return Err(HarnessError::InvalidRequest("job control belongs to the original Session and research Loop".into()));
    }
    Ok(receipt)
}

async fn wait(
    harness: &Harness,
    run_id: &str,
    call: &ToolCall,
    id: &str,
    wait_ms: u64,
) -> Result<ToolResult> {
    let scope_harness = harness.clone();
    let scope_run = run_id.to_string();
    let scope_id = id.to_string();
    let mut receipt =
        tokio::task::spawn_blocking(move || scoped_receipt(&scope_harness, &scope_run, &scope_id))
            .await
            .map_err(|error| HarnessError::Execution(error.to_string()))??;
    let started = Instant::now();
    let limit = Duration::from_millis(wait_ms);
    let mut interrupted = false;
    while !receipt.status.is_terminal()
        && receipt.status != ExecutionStatus::Unknown
        && started.elapsed() < limit
    {
        let status = harness.blocking_run(run_id, Harness::control_state).await?.0;
        if matches!(
            status,
            RunStatus::Paused | RunStatus::Cancelling | RunStatus::Cancelled
        ) || harness.inner.shutting_down.load(Ordering::Acquire)
        {
            interrupted = true;
            break;
        }
        let duration = WAIT_SLICE.min(limit.saturating_sub(started.elapsed()));
        receipt = harness.wait_execution(id, duration).await?;
    }
    receipt_result(
        call,
        "wait",
        receipt,
        Some(json!({
            "wait_ms":wait_ms,"waited_ms":started.elapsed().as_millis().min(u64::MAX as u128) as u64,
            "wait_interrupted":interrupted
        })),
    )
}

fn model_backend(backend: &aros_protocol::ExecutionBackendCapabilities, directory: &str) -> Value {
    let mut value = serde_json::to_value(backend).expect("backend capability is JSON");
    if backend.kind == "local" {
        value["workspace_root"] = json!(crate::scope_paths::display(directory, "."));
    }
    value
}

/// Model receipts keep usable locations and environment selectors. The ledger
/// and product APIs retain physical workspace roots and full material references.
pub(crate) fn model_receipt(receipt: &ExecutionReceipt) -> Value {
    let mut projected = json!({"execution_id":receipt.execution_id,"status":receipt.status});
    for (key, value) in [
        ("exit_code", receipt.exit_code.map(|value| json!(value))),
        ("started_at", receipt.started_at.as_ref().map(|value| json!(value))),
        ("completed_at", receipt.completed_at.as_ref().map(|value| json!(value))),
        ("error", receipt.error.as_ref().map(|value| json!(value))),
        ("backend_id", receipt.backend_id.as_ref().map(|value| json!(value))),
        ("stdout", receipt.stdout.as_ref().map(crate::file_tools::asset_view)),
        ("stderr", receipt.stderr.as_ref().map(crate::file_tools::asset_view)),
    ] {
        if let Some(value) = value { projected[key] = value; }
    }
    if receipt.stdout_truncated { projected["stdout_truncated"] = json!(true); }
    if receipt.stderr_truncated { projected["stderr_truncated"] = json!(true); }
    if let Some(environment) = &receipt.environment {
        projected["environment"] = crate::environment_tools::binding_view(environment);
    }
    if let Some(resources) = &receipt.resources {
        projected["resources"] = model_resources(resources);
    }
    projected
}

pub(crate) fn model_resources(resources: &aros_protocol::ExecutionResourceBinding) -> Value {
    json!({"cpu_millis":resources.cpu_millis,"memory_bytes":resources.memory_bytes,
        "gpu_count":resources.gpus.len(),
        "gpus":resources.gpus.iter().map(|gpu| json!({"memory_bytes":gpu.memory_bytes,"exclusive":gpu.exclusive})).collect::<Vec<_>>(),
        "enforcement":resources.enforcement})
}

fn receipt_result(
    call: &ToolCall,
    action: &str,
    receipt: ExecutionReceipt,
    details: Option<Value>,
) -> Result<ToolResult> {
    let mut value = model_receipt(&receipt);
    value["action"] = json!(action);
    if let Some(Value::Object(details)) = details {
        value
            .as_object_mut()
            .expect("receipt is an object")
            .extend(details);
    }
    let output_failed = value.get("output_errors").and_then(Value::as_object).is_some_and(|errors| !errors.is_empty());
    let mut result = tool_value(call, value);
    result.execution_id = Some(receipt.execution_id);
    result.is_error = matches!(
        receipt.status,
        ExecutionStatus::Failed | ExecutionStatus::TimedOut | ExecutionStatus::Unknown
    ) || output_failed;
    result.assets = receipt.stdout.into_iter().chain(receipt.stderr).collect();
    Ok(result)
}

fn output_page(
    executor: &LocalExecutor,
    receipt: &ExecutionReceipt,
    stream: OutputStream,
    offset: u64,
    max_bytes: usize,
) -> std::result::Result<Value, aros_protocol::ErrorInfo> {
    // A nonzero small budget must fit one complete UTF-8 scalar value.
    let chunk = crate::execution_output::read(executor, &receipt.execution_id, stream, offset, max_bytes.max(4))?;
    if offset > chunk.total_bytes {
        return Err(HarnessError::InvalidRequest(format!(
            "offset {offset} is beyond the {} retained output bytes",
            chunk.total_bytes
        )).info());
    }
    let decoded = crate::output_text::output_text(executor, receipt, stream, &chunk);
    let next_offset = offset + decoded.consumed as u64;
    let capture_truncated = match stream {
        OutputStream::Stdout => receipt.stdout_truncated,
        OutputStream::Stderr => receipt.stderr_truncated,
    };
    Ok(json!({
        "stream":stream,"text":decoded.text,"offset":offset,"next_offset":next_offset,
        "retained_bytes":chunk.total_bytes,"more_available":next_offset < chunk.total_bytes,
        "eof":receipt.status.is_terminal() && next_offset == chunk.total_bytes,
        "lossy":decoded.lossy,"encoding":decoded.encoding,"capture_truncated":capture_truncated
    }))
}

fn execution(error: aros_execution::ExecutionError) -> HarnessError {
    HarnessError::Execution(error.to_string())
}

#[cfg(test)]
#[path = "job_tools/tests.rs"]
mod tests;

#[cfg(all(test, target_os = "linux"))]
#[path = "job_tools/remote_tests.rs"]
mod remote_tests;
