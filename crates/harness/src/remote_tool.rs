use crate::{tools::tool_value, Harness, HarnessError, Result};
use aros_protocol::{ExecutionLimits, ExecutionRequest, ToolCall, ToolResult, ToolSpec};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;

#[cfg(all(test, target_os = "linux"))]
mod tests;

const ACTIONS: &[&str] = &["targets", "run", "stat", "list", "read", "write", "upload", "download"];

pub(crate) fn spec() -> ToolSpec {
    spec_for_actions(ACTIONS)
}

pub(crate) fn spec_for_actions(actions: &[&str]) -> ToolSpec {
    let selected: Vec<_> = ACTIONS.iter().copied().filter(|action| actions.contains(action)).collect();
    let file_actions = ["stat", "list", "read", "write", "upload", "download"];
    let files = file_actions.iter().any(|action| selected.contains(action));
    let transfers = ["upload", "download"].into_iter().filter(|action| selected.contains(action)).collect::<Vec<_>>().join("/");
    let mut properties = serde_json::Map::new();
    let mut add = |fields: Value| {
        if let Value::Object(fields) = fields { properties.extend(fields); }
    };
    add(json!({"action":{"type":"string","enum":selected}}));
    if files || selected.contains(&"run") {
        add(json!({"target_id":{"type":"string","description":"Optional. Uses the session default or the sole registered computer. Specify one when choosing among several."}}));
    }
    if files {
        let description = if selected.contains(&"run") {
            "Existing remote job for file access at its original server and workspace. Omit for run."
        } else { "Existing remote job for file access at its original server and workspace." };
        add(json!({
            "execution_id":{"type":"string","description":description},
            "path":{"type":"string","description":"Remote path, relative to the registered remote workspace."}
        }));
    }
    if selected.contains(&"run") {
        add(json!({
            "command":{"type":"array","items":{"type":"string"},"minItems":1,"description":"Required for run. Explicit argv; use an installed shell when shell syntax is needed."},
            "cwd":{"type":"string","default":".","description":"Remote working directory, relative to the registered remote workspace."},
            "env":{"type":"object","additionalProperties":{"type":"string"}},
            "timeout_ms":{"type":"integer","minimum":1},
            "max_output_bytes":{"type":"integer","minimum":0},
            "limits":crate::tools::execution_limits_schema()
        }));
    }
    if !transfers.is_empty() {
        add(json!({"local_path":{"type":"string","description":format!("Local path relative to the current research directory; required for {transfers}.")}}));
    }
    if selected.contains(&"write") {
        add(json!({"content":{"type":"string"}}));
    }
    if selected.contains(&"list") {
        add(json!({"cursor":{"type":"string"},"max_entries":{"type":"integer","minimum":1,"maximum":1000}}));
    }
    if selected.contains(&"read") {
        add(json!({"offset":{"type":"integer","minimum":0},"max_bytes":{"type":"integer","minimum":4,"maximum":32768}}));
    }
    let description = if selected.as_slice() == ACTIONS {
        "Run commands and manage files on registered computers. Saved connections supply network and SSH authentication; local shell and file tools stay local. Reuse a known target; use targets when choosing one. run returns a background job with execution_id, status and backend_id; observe or cancel it with job. File actions return target_id and result. Command success requires completed status and exit_code 0.".into()
    } else {
        let mut description = "Access registered computers using their saved network and SSH connections.".to_owned();
        if selected.contains(&"targets") {
            description.push_str(" Use targets when choosing a computer.");
        }
        if selected.contains(&"run") {
            description.push_str(" run returns a background job with execution_id, status and backend_id; observe or cancel it with job. Command success requires completed status and exit_code 0.");
        }
        if files {
            description.push_str(" File actions return target_id and result; paths are relative to the registered remote workspace.");
        }
        description
    };
    ToolSpec { name: "remote_compute".into(), description,
        input_schema: json!({"type":"object","properties":properties,"required":["action"],"additionalProperties":false}) }
}

#[derive(Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Action {
    Targets,
    Run,
    Stat,
    List,
    Read,
    Write,
    Upload,
    Download,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    action: Action,
    target_id: Option<String>,
    execution_id: Option<String>,
    command: Option<Vec<String>>,
    cwd: Option<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    timeout_ms: Option<u64>,
    max_output_bytes: Option<u64>,
    #[serde(default)]
    limits: ExecutionLimits,
    path: Option<String>,
    local_path: Option<String>,
    content: Option<String>,
    cursor: Option<String>,
    max_entries: Option<usize>,
    offset: Option<u64>,
    max_bytes: Option<usize>,
}

fn required<'a>(value: &'a Option<String>, name: &str) -> Result<&'a str> {
    value
        .as_deref()
        .filter(|text| !text.is_empty())
        .ok_or_else(|| HarnessError::InvalidRequest(format!("{name} is required")))
}

fn execution(error: aros_execution::ExecutionError) -> HarnessError {
    HarnessError::Execution(error.to_string())
}

fn transfer_control(harness: &Harness, run_id: &str) -> aros_execution::Result<()> {
    use std::sync::atomic::Ordering;
    if harness.inner.shutting_down.load(Ordering::Acquire) {
        return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "file transfer interrupted by shutdown").into());
    }
    let (status, _) = harness.control_state(run_id)
        .map_err(|error| std::io::Error::other(error.to_string()))?;
    if matches!(status, aros_protocol::RunStatus::Cancelling | aros_protocol::RunStatus::Cancelled) {
        return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "file transfer cancelled").into());
    }
    Ok(())
}

fn arguments(call: &ToolCall) -> Result<Arguments> {
    let mut arguments = call.arguments.clone();
    if call.name == "files" {
        if let Some(object) = arguments.as_object_mut() {
            if let Some(backend) = object.remove("backend_id") {
                object.insert("target_id".into(), backend);
            }
        }
    }
    serde_json::from_value(arguments).map_err(|error| {
        HarnessError::InvalidRequest(format!("invalid remote compute arguments: {error}"))
    })
}

pub(crate) async fn invoke(harness: &Harness, run_id: &str, call: &ToolCall) -> Result<ToolResult> {
    let arguments = arguments(call)?;
    let harness = harness.clone();
    let run_id = run_id.to_owned();
    let call = call.clone();
    tokio::task::spawn_blocking(move || invoke_blocking(&harness, &run_id, &call, arguments))
        .await
        .map_err(|error| HarnessError::Execution(error.to_string()))?
}

pub(crate) async fn transfer(harness: &Harness, run_id: &str, call: &ToolCall) -> Result<ToolResult> {
    invoke(harness, run_id, call).await
}

fn selected_target(harness: &Harness, run_id: &str, name: &str, args: &Arguments, preferred: Option<&str>) -> Result<String> {
    let original = args.execution_id.as_deref()
        .map(|id| crate::job_tools::scoped_receipt_snapshot(harness, run_id, id)).transpose()?;
    if let Some(target) = args.target_id.as_deref()
        .or_else(|| original.as_ref().and_then(|receipt| receipt.backend_id.as_deref()))
        .or(preferred)
    {
        return Ok(target.into());
    }
    match harness.inner.executor.compute_targets().map_err(execution)?.as_slice() {
        [target] => Ok(target.backend_id.clone()),
        [] => Err(HarnessError::InvalidRequest(
            "No remote computer is registered. Add one in Extensions > Connections.".into())),
        _ => Err(HarnessError::InvalidRequest(if name == "files" {
            "Several remote computers are registered. Set backend_id from the connections guide or job backends."
        } else {
            "Several remote computers are registered. Use targets to choose a target_id."
        }.into())),
    }
}

#[derive(Clone)]
pub(crate) struct FileLocation {
    connection: Value,
    path: Vec<String>,
}

impl FileLocation {
    pub(crate) fn overlaps(&self, other: &Self) -> bool {
        self.connection == other.connection
            && (self.path.starts_with(&other.path) || other.path.starts_with(&self.path))
    }
}

pub(crate) fn file_location(harness: &Harness, run_id: &str, call: &ToolCall) -> Result<FileLocation> {
    let args = arguments(call)?;
    let context = harness.tool_context(run_id)?;
    let preferred = (call.name == "remote_compute").then_some(context.execution_target.as_ref())
        .flatten().and_then(|target| target.backend_id.as_deref());
    let target = selected_target(harness, run_id, &call.name, &args, preferred)?;
    let executor = &harness.inner.executor;
    let backend = match args.execution_id.as_deref() {
        Some(id) => executor.execution_backend(id),
        None => executor.selected_backend(&ExecutionRequest { backend_id: Some(target.clone()), ..Default::default() }),
    }.map_err(execution)?;
    let aros_execution::BackendConfig::Ssh { backend_id, target: host, workspace_root, program, options, managed, .. } = backend else {
        return Err(HarnessError::InvalidRequest("remote files require the selected SSH compute target".into()));
    };
    if backend_id != target {
        return Err(HarnessError::InvalidRequest("remote files require the selected SSH compute target".into()));
    }
    let remote_path = args.path.as_deref().unwrap_or(".");
    if remote_path.starts_with('/') || remote_path.split('/').any(|part| part == "..") {
        return Err(HarnessError::InvalidRequest("remote file path must be relative to the selected workspace".into()));
    }
    let mut path = Vec::new();
    for part in workspace_root.split('/').chain(remote_path.split('/')) {
        match part {
            "" | "." => (),
            ".." => { path.pop(); }
            part => path.push(part.into()),
        }
    }
    let connection = if let Some(managed) = managed {
        json!({"host":host,"port":managed.port,"username":managed.username})
    } else { json!({"host":host,"program":program,"options":options}) };
    Ok(FileLocation { connection, path })
}

fn invoke_blocking(
    harness: &Harness,
    run_id: &str,
    call: &ToolCall,
    args: Arguments,
) -> Result<ToolResult> {
    harness.run_identity(run_id)?;
    let executor = &harness.inner.executor;
    let context = harness.tool_context(run_id)?;
    let preferred = (call.name == "remote_compute").then_some(context.execution_target.as_ref())
        .flatten().and_then(|target| target.backend_id.as_deref());
    if args.action == Action::Targets {
        let available = executor.compute_targets().map_err(execution)?;
        let selected = preferred.or_else(|| match available.as_slice() {
            [target] => Some(target.backend_id.as_str()),
            _ => None,
        });
        let targets: Vec<_> = available
            .iter()
            .map(|target| {
                json!({
                    "target_id":target.backend_id, "name":target.target.label,
                    "workspace_root":target.target.workspace_root, "state":target.state,
            "detail":target.detail, "observed_at":target.observed_at, "active_jobs":target.active_jobs,
                })
            })
            .collect();
        return Ok(tool_value(
            call,
            json!({"selected_target":selected,"targets":targets}),
        ));
    }
    let target = selected_target(harness, run_id, &call.name, &args, preferred)?;
    if args.action == Action::Run {
        let command = args
            .command
            .ok_or_else(|| HarnessError::InvalidRequest("command is required".into()))?;
        if command.first().is_none_or(String::is_empty) {
            return Err(HarnessError::InvalidRequest(
                "command must include a program".into(),
            ));
        }
        if args.execution_id.is_some() {
            return Err(HarnessError::InvalidRequest(
                "use job to observe an existing execution".into(),
            ));
        }
        let execution_id = format!("job-{}", call.tool_call_id);
        match executor.execution_request(&execution_id) {
            Ok(stored) if stored.backend_id.as_deref() == Some(target.as_str()) => (),
            Ok(_) => {
                return Err(HarnessError::InvalidRequest(
                    "this tool call already targets another computer".into(),
                ))
            }
            Err(aros_execution::ExecutionError::NotFound(_)) => {
                executor.compute_target(&target).map_err(execution)?;
            }
            Err(error) => return Err(execution(error)),
        }
        return crate::job_tools::start_background(
            harness,
            run_id,
            call,
            "run",
            ExecutionRequest {
                command,
                cwd: args.cwd.unwrap_or_else(|| ".".into()),
                backend_id: Some(target.into()),
                env: args.env,
                timeout_ms: args.timeout_ms,
                max_output_bytes: args.max_output_bytes,
                limits: args.limits,
                ..Default::default()
            },
            None,
        );
    }
    if context.write_scope.is_some() && matches!(args.action, Action::Write | Action::Upload) {
        return Err(HarnessError::InvalidRequest("this scoped agent cannot write remote files; return the prepared contribution to its Main for remote execution".into()));
    }
    let remote = executor
        .compute_workspace(&target, args.execution_id.as_deref())
        .map_err(execution)?;
    let path = if args.action == Action::List {
        args.path.as_deref().unwrap_or(".")
    } else {
        required(&args.path, "path")?
    };
    let value: Value = match args.action {
        Action::Stat => serde_json::to_value(remote.stat(path).map_err(execution)?)?,
        Action::List => serde_json::to_value(
            remote
                .list(
                    path,
                    args.max_entries.unwrap_or(200),
                    args.cursor.as_deref(),
                )
                .map_err(execution)?,
        )?,
        Action::Read => {
            let mut chunk = remote
                .read(
                    path,
                    args.offset.unwrap_or(0),
                    args.max_bytes.unwrap_or(8192).clamp(4, 32768),
                )
                .map_err(execution)?;
            let text = match std::str::from_utf8(&chunk.data) {
                Ok(text) => text.to_owned(),
                Err(error) if error.error_len().is_none() && error.valid_up_to() > 0 => {
                    chunk.data.truncate(error.valid_up_to());
                    chunk.next_offset = chunk.offset + chunk.data.len() as u64;
                    chunk.truncated = chunk.next_offset < chunk.total_bytes;
                    String::from_utf8(chunk.data).expect("valid UTF-8 prefix")
                }
                Err(_) => return Err(HarnessError::InvalidRequest("remote file is not UTF-8 text at this offset; download it for binary or document tools".into())),
            };
            json!({"path":path,"text":text,"offset":chunk.offset,"next_offset":chunk.next_offset,"truncated":chunk.truncated})
        }
        Action::Write => {
            let content = args
                .content
                .as_deref()
                .ok_or_else(|| HarnessError::InvalidRequest("content is required".into()))?;
            let receipt = remote
                .upload_with_control(
                    &format!("tool-{}", call.tool_call_id),
                    path,
                    content.as_bytes(),
                    None,
                    || transfer_control(harness, run_id),
                )
                .map_err(execution)?;
            json!({"path":receipt.path,"size_bytes":receipt.size_bytes})
        }
        Action::Upload | Action::Download => {
            let workspace = executor
                .workspace()
                .with_write_scope(context.write_scope.as_ref())
                .map_err(execution)?;
            let local = crate::scope_paths::resolve_execution_path(
                executor,
                &ExecutionRequest::default(),
                &context.working_directory,
                required(&args.local_path, "local_path")?,
            )?;
            let receipt = if args.action == Action::Upload {
                remote.upload_with_control(
                    &format!("tool-{}", call.tool_call_id),
                    path,
                    workspace.open_read(&local).map_err(execution)?,
                    None,
                    || transfer_control(harness, run_id),
                )
            } else {
                executor.download_file_in_workspace_with_control(&workspace, &remote,
                    &format!("tool-{}", call.tool_call_id), path, &local, None,
                    || transfer_control(harness, run_id))
            }
            .map_err(execution)?;
            json!({"path":path,"local_path":args.local_path,"size_bytes":receipt.size_bytes})
        }
        Action::Targets | Action::Run => unreachable!(),
    };
    let identity = if call.name == "files" { "backend_id" } else { "target_id" };
    Ok(tool_value(call, json!({identity:target,"result":value})))
}
