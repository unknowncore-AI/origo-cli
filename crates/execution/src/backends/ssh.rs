use super::{invalid, transport, BackendConfig};
use crate::EnvironmentConfigExt;
use crate::{storage, Result};
use aros_protocol::{
    ExecutionEnvironmentBinding, ExecutionReceipt, ExecutionRequest, OutputChunk, OutputStream,
    TerminalAttachment, TerminalInputReceipt, TerminalInputRequest, TerminalRequest, TerminalSize,
};
use serde_json::{json, Value};
use std::{fs, path::Path, process::Command, time::Duration};
const WORKER: &str = concat!(
    include_str!("../environments/ssh_python.py"),
    "\n",
    include_str!("ssh_files.py"),
    "\n",
    include_str!("ssh_upload.py"),
    "\n",
    include_str!("ssh_terminal.py"),
    "\n",
    include_str!("ssh_resources.py"),
    "\n",
    include_str!("ssh_worker.py")
);
// Keep the OS command line independent of helper and research input size.
// The authenticated SSH stdin carries one JSON operation and its helper;
// the helper consumes that operation once and emits the usual JSON result.
const BOOTSTRAP: &str = "import json,sys; p=json.load(sys.stdin); exec(compile(p.pop('_worker'),'<aros-ssh>','exec'),{'__name__':'__main__','control_payload':p})";
fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}
fn call(config: &BackendConfig, mut payload: Value) -> Result<Value> {
    let BackendConfig::Ssh {
        program,
        options,
        target,
        python,
        workspace_root,
        state_root,
        max_concurrent,
        managed,
        ..
    } = config
    else {
        unreachable!()
    };
    payload["config"] = json!({"workspace_root":workspace_root,"state_root":state_root,"max_concurrent":max_concurrent});
    payload["_worker"] = Value::String(WORKER.into());
    let remote_command = format!("{} -c {}", quote(python), quote(BOOTSTRAP));
    let (mut command, input) = if let Some(managed) = managed {
        let transport = &managed.transport;
        let mut command = Command::new(&transport.engine);
        command.args(["--host", &transport.endpoint, "exec", "-i", &transport.container_id,
            "python3", "-c", include_str!("ssh_transport.py")]);
        let input = json!({
            "authentication": managed.authentication,
            "credential": fs::read_to_string(&managed.credential_file)?,
            "known_hosts_file": managed.known_hosts_file,
            "host": target, "port": managed.port, "username": managed.username,
            "command": remote_command, "payload": payload,
        });
        (command, input)
    } else {
        let mut command = Command::new(program);
        command
            .args(["-T", "-o", "BatchMode=yes", "-o", "ConnectTimeout=5"])
            .args(options)
            .arg("--")
            .arg(target)
            .arg(remote_command);
        (command, payload)
    };
    let output = transport::run(
        &mut command,
        Some(serde_json::to_vec(&input)?),
        8 * 1024 * 1024,
        Duration::from_secs(15),
    )?;
    if output.truncated {
        return Err(invalid("SSH response exceeded the control payload limit"));
    }
    let value: Value = serde_json::from_slice(&output.stdout).map_err(|_| {
        invalid(format!(
            "SSH control response unavailable: {}",
            String::from_utf8_lossy(&output.stderr[..output.stderr.len().min(1024)])
        ))
    })?;
    if !output.success || value.get("error").is_some() {
        return Err(invalid(
            value
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("SSH control operation failed"),
        ));
    }
    value
        .get("ok")
        .cloned()
        .ok_or_else(|| invalid("SSH response has no result"))
}
pub(crate) fn probe(b: &BackendConfig) -> Result<Value> {
    call(b, json!({"op":"probe"}))
}
pub(crate) fn file_operation(b: &BackendConfig, payload: Value) -> Result<Value> {
    call(b, payload)
}
pub(crate) fn environment(
    b: &BackendConfig,
    definition: &crate::EnvironmentConfig,
) -> Result<ExecutionEnvironmentBinding> {
    Ok(serde_json::from_value(call(
        b,
        json!({"op":"environment_probe","environment":definition,"reference":definition.reference()?}),
    )?)?)
}
pub(super) fn start(
    b: &BackendConfig,
    r: &ExecutionRequest,
    dir: &Path,
    receipt: &mut ExecutionReceipt,
) -> Result<()> {
    start_io(b, r, dir, receipt, None)
}
pub(crate) fn start_terminal(
    b: &BackendConfig,
    request: &TerminalRequest,
    dir: &Path,
    receipt: &mut ExecutionReceipt,
) -> Result<()> {
    start_io(b, &request.execution, dir, receipt, Some(&request.size))
}
fn start_io(
    b: &BackendConfig,
    r: &ExecutionRequest,
    dir: &Path,
    receipt: &mut ExecutionReceipt,
    size: Option<&TerminalSize>,
) -> Result<()> {
    // The first RPC can launch the remote child before its response arrives.
    // Honor already accepted controls before that irreversible boundary.
    crate::job_control::await_admission(dir, receipt)?;
    if dir.join("cancel").exists() {
        receipt.status = aros_protocol::ExecutionStatus::Cancelled;
        receipt.completed_at = Some(crate::process::now());
        return storage::write_json(&dir.join("receipt.json"), receipt);
    }
    let native = super::native_identity(dir, &r.execution_id)?;
    receipt.backend_execution_id = Some(native.clone());
    storage::write_json(&dir.join("receipt.json"), receipt)?;
    *receipt = serde_json::from_value(call(
        b,
        json!({"op":if size.is_some(){"terminal_start"}else{"start"},"size":size,"native_id":native,"request":r,"receipt":receipt,"environment":crate::environments::stored_definition(r,dir)?}),
    )?)?;
    storage::write_json(&dir.join("receipt.json"), receipt)?;
    if dir.join("cancel").exists() {
        *receipt = cancel(b, dir, receipt)?;
    } else if let Some(intent) = crate::job_control::intent(dir)? {
        *receipt = control(b, dir, receipt, intent.action)?;
    }
    Ok(())
}
pub(crate) fn attach_terminal(
    b: &BackendConfig,
    dir: &Path,
    id: &str,
    cursor: u64,
    max: usize,
) -> Result<TerminalAttachment> {
    let attachment: TerminalAttachment = serde_json::from_value(call(
        b,
        json!({
            "op":"terminal_attach","native_id":super::native_identity(dir,id)?,
            "cursor":cursor,"max_bytes":max.min(1024*1024)
        }),
    )?)?;
    storage::write_json(&dir.join("receipt.json"), &attachment.receipt)?;
    Ok(attachment)
}
pub(crate) fn write_terminal(
    b: &BackendConfig,
    dir: &Path,
    id: &str,
    input: &TerminalInputRequest,
) -> Result<TerminalInputReceipt> {
    Ok(serde_json::from_value(call(
        b,
        json!({
            "op":"terminal_input","native_id":super::native_identity(dir,id)?,"input":input
        }),
    )?)?)
}
pub(crate) fn resize_terminal(
    b: &BackendConfig,
    dir: &Path,
    id: &str,
    size: &TerminalSize,
) -> Result<TerminalSize> {
    Ok(serde_json::from_value(call(
        b,
        json!({
            "op":"terminal_resize","native_id":super::native_identity(dir,id)?,"size":size
        }),
    )?)?)
}
fn update(
    b: &BackendConfig,
    dir: &Path,
    r: &ExecutionReceipt,
    op: &str,
) -> Result<ExecutionReceipt> {
    let native = r
        .backend_execution_id
        .clone()
        .map(Ok)
        .unwrap_or_else(|| super::native_identity(dir, &r.execution_id))?;
    let receipt: ExecutionReceipt =
        serde_json::from_value(call(b, json!({"op":op,"native_id":native}))?)?;
    storage::write_json(&dir.join("receipt.json"), &receipt)?;
    Ok(receipt)
}
pub(super) fn receipt(
    b: &BackendConfig,
    dir: &Path,
    r: &ExecutionReceipt,
) -> Result<ExecutionReceipt> {
    update(b, dir, r, "receipt")
}
pub(super) fn cancel(
    b: &BackendConfig,
    dir: &Path,
    r: &ExecutionReceipt,
) -> Result<ExecutionReceipt> {
    update(b, dir, r, "cancel")
}

pub(crate) fn control(b: &BackendConfig, dir: &Path, r: &ExecutionReceipt, action: aros_protocol::JobControlAction) -> Result<ExecutionReceipt> {
    update(b, dir, r, action.as_str())
}
pub(crate) fn purge(b: &BackendConfig, dir: &Path, r: &ExecutionReceipt) -> Result<bool> {
    let native = r
        .backend_execution_id
        .clone()
        .map(Ok)
        .unwrap_or_else(|| super::native_identity(dir, &r.execution_id))?;
    Ok(serde_json::from_value(call(
        b,
        json!({"op":"purge","native_id":native,"run_id":r.run_id}),
    )?)?)
}

pub(super) fn output(
    b: &BackendConfig,
    dir: &Path,
    id: &str,
    stream: OutputStream,
    offset: u64,
    max: usize,
) -> Result<OutputChunk> {
    Ok(serde_json::from_value(call(
        b,
        json!({"op":"output","native_id":super::native_identity(dir,id)?,"stream":stream,"offset":offset,"max_bytes":max.min(1024*1024)}),
    )?)?)
}
