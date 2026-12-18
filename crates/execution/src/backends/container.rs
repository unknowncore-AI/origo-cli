use super::container_paths::{process_mounts, ContainerPaths};
use super::{invalid, transport, BackendConfig};
use crate::{process::now, storage, LocalExecutor, Result};
use aros_protocol::{AssetRef, ExecutionReceipt, ExecutionRequest, ExecutionStatus, OutputStream};
use serde_json::{json, Value};
use std::{fs, io::Read, path::Path, process::Command, time::Duration};
pub(crate) fn command(b: &BackendConfig) -> Command {
    let BackendConfig::Container {
        engine, endpoint, ..
    } = b
    else {
        unreachable!()
    };
    let mut c = Command::new(engine);
    c.args(["--host", endpoint]);
    c
}
pub(crate) fn checked(b: &BackendConfig, args: &[String]) -> Result<transport::Output> {
    let output = transport::run(
        command(b).args(args),
        None,
        1024 * 1024,
        Duration::from_secs(15),
    )?;
    if !output.success {
        return Err(invalid(format!(
            "container control failed: {}",
            String::from_utf8_lossy(&output.stderr[..output.stderr.len().min(1024)])
        )));
    }
    if output.truncated {
        return Err(invalid("container control response exceeded its limit"));
    }
    Ok(output)
}
fn inspect(b: &BackendConfig, id: &str) -> Result<Value> {
    let output = checked(b, &["inspect".into(), id.into()])?;
    let list: Vec<Value> = serde_json::from_slice(&output.stdout)?;
    let value = list
        .into_iter()
        .next()
        .ok_or_else(|| invalid("container identity not found"))?;
    if value
        .pointer("/Config/Labels/aros.execution")
        .and_then(Value::as_str)
        != Some(id)
    {
        return Err(invalid(
            "container ownership label does not match execution identity",
        ));
    }
    Ok(value)
}
/// Reachable daemon + exact native identity, rather than the attach CLI PID,
/// decides whether a lost owner's shared reservation can be released.
pub(crate) fn resource_finished(b: &BackendConfig, id: &str) -> Result<bool> {
    let output = checked(
        b,
        &[
            "ps".into(),
            "-a".into(),
            "--filter".into(),
            format!("label=aros.execution={id}"),
            "--format".into(),
            "{{.Names}}".into(),
        ],
    )?;
    let names = std::str::from_utf8(&output.stdout)
        .map_err(|_| invalid("invalid native container listing"))?;
    if names.trim().is_empty() {
        return Ok(true);
    }
    if !names.lines().any(|name| name.trim() == id) {
        return Err(invalid(
            "native resource identity did not match container listing",
        ));
    }
    let state = inspect(b, id)?;
    Ok(matches!(
        state.pointer("/State/Status").and_then(Value::as_str),
        Some("exited" | "dead" | "created")
    ))
}
pub(crate) fn purge(b: &BackendConfig, dir: &Path, receipt: &ExecutionReceipt) -> Result<bool> {
    let id = receipt
        .backend_execution_id
        .clone()
        .map(Ok)
        .unwrap_or_else(|| super::native_identity(dir, &receipt.execution_id))?;
    let output = checked(
        b,
        &[
            "ps".into(),
            "-a".into(),
            "--filter".into(),
            format!("label=aros.execution={id}"),
            "--format".into(),
            "{{.Names}}".into(),
        ],
    )?;
    let names = std::str::from_utf8(&output.stdout)
        .map_err(|_| invalid("invalid native container listing"))?;
    if names.trim().is_empty() {
        return Ok(true);
    }
    if !names.lines().any(|name| name.trim() == id) {
        return Err(invalid("native container identity differs"));
    }
    let value = inspect(b, &id)?;
    if !matches!(
        value.pointer("/State/Status").and_then(Value::as_str),
        Some("exited" | "dead" | "created")
    ) {
        return Ok(false);
    }
    checked(b, &["rm".into(), id])?;
    Ok(true)
}

pub(crate) fn image_id(b: &BackendConfig, image: &str) -> Result<String> {
    let output = checked(
        b,
        &[
            "image".into(),
            "inspect".into(),
            "--format".into(),
            "{{.Id}}".into(),
            image.into(),
        ],
    )?;
    let id = std::str::from_utf8(&output.stdout)
        .map_err(|_| invalid("invalid Docker image identity"))?
        .trim();
    if !id
        .strip_prefix("sha256:")
        .is_some_and(crate::environments::is_sha256)
    {
        return Err(invalid("Docker image has no complete sha256 identity"));
    }
    Ok(id.into())
}
pub(super) fn probe(b: &BackendConfig) -> Result<Value> {
    let output = checked(b, &["info".into(), "--format".into(), "{{json .}}".into()])?;
    let value: Value = serde_json::from_slice(&output.stdout)?;
    if value.get("OSType").and_then(Value::as_str) != Some("linux") {
        return Err(invalid(
            "container backend currently requires a Linux container daemon",
        ));
    }
    let BackendConfig::Container { image, .. } = b else {
        unreachable!()
    };
    checked(b, &["image".into(), "inspect".into(), image.clone()])?;
    let supported: Vec<&str> = [
        ("MemoryLimit", "memory_bytes"),
        ("CpuCfsQuota", "cpu_cores"),
        ("PidsLimit", "pids_limit"),
    ]
    .into_iter()
    .filter_map(|(key, name)| {
        (value.get(key).and_then(Value::as_bool) == Some(true)).then_some(name)
    })
    .collect();
    Ok(
        json!({"logical_cpus":value.get("NCPU"),"memory_bytes":value.get("MemTotal"),"supported_limits":supported,
            "cgroup_driver":value.get("CgroupDriver"),"cgroup_version":value.get("CgroupVersion")}),
    )
}
pub(super) fn run(
    e: &LocalExecutor,
    b: &BackendConfig,
    r: &ExecutionRequest,
    cwd: &Path,
    dir: &Path,
    receipt: &mut ExecutionReceipt,
    slot: usize,
) -> Result<()> {
    let id = create(e, b, r, cwd, dir, receipt, Some(slot), None)?;
    let BackendConfig::Container {
        engine, endpoint, ..
    } = b
    else {
        unreachable!()
    };
    let mut attached = r.clone();
    attached.command = vec![
        engine.clone(),
        "--host".into(),
        endpoint.clone(),
        "start".into(),
        "--attach".into(),
    ];
    if r.stdin.is_some() || e.execution_io(dir)? == crate::process::ExecutionIo::Stdio {
        attached.command.push("--interactive".into());
    }
    attached.command.push(id);
    attached.env.clear();
    attached.limits = Default::default();
    let outcome = crate::process::supervise(
        &attached,
        e.workspace(),
        e.workspace().root(),
        dir,
        receipt,
        crate::process::ProcessMode::Container(b),
        e.process_owner.as_deref(),
    );
    if let Err(error) = outcome {
        let _ = stop(b, receipt);
        return Err(error);
    }
    // The CLI exit code can differ on a lost attach connection; daemon state
    // decides whether the actual container completed.
    let current = receipt_from_inspect(b, receipt)?;
    if !current.status.is_terminal()
        && !(receipt.status == ExecutionStatus::Cancelled
            && current.status == ExecutionStatus::Queued)
    {
        return Err(invalid(
            "container attach ended while native container is still active",
        ));
    }
    let cause = receipt.status;
    *receipt = current;
    if matches!(
        cause,
        ExecutionStatus::Cancelled | ExecutionStatus::TimedOut
    ) {
        receipt.status = cause;
    }
    storage::write_json(&dir.join("receipt.json"), receipt)
}
pub(crate) fn create(
    e: &LocalExecutor,
    b: &BackendConfig,
    r: &ExecutionRequest,
    cwd: &Path,
    dir: &Path,
    receipt: &mut ExecutionReceipt,
    slot: Option<usize>,
    size: Option<&aros_protocol::TerminalSize>,
) -> Result<String> {
    let BackendConfig::Container { image, network, .. } = b else {
        unreachable!()
    };
    let streaming = e.execution_io(dir)? == crate::process::ExecutionIo::Stdio;
    let cap = probe(b)?;
    // Resolve even a legacy backend tag before create; the daemon receives the
    // exact installed image ID, never a tag that can move between inspection and use.
    let image = image_id(b, image)?;
    storage::write_json(&dir.join("container-image.json"), &image)?;
    for (name, requested) in [
        ("memory_bytes", r.limits.memory_bytes.is_some()),
        ("cpu_cores", r.limits.cpu_cores.is_some()),
        ("pids_limit", r.limits.pids_limit.is_some()),
    ] {
        if requested
            && !cap["supported_limits"]
                .as_array()
                .is_some_and(|items| items.iter().any(|v| v.as_str() == Some(name)))
        {
            return Err(invalid(format!(
                "container daemon does not support requested {name}"
            )));
        }
    }
    let id = super::native_identity(dir, &r.execution_id)?;
    let owner = fs::read_to_string(e.state_root.join("executor-id"))?;
    receipt.backend_execution_id = Some(id.clone());
    storage::write_json(&dir.join("receipt.json"), receipt)?;
    let paths = ContainerPaths::new(e.workspace())?;
    if !cwd.starts_with(e.workspace().root()) {
        return Err(invalid("container cwd must remain in local workspace"));
    }
    let remote = paths.target(cwd)?;
    let scoped = e.workspace().with_write_scope(r.write_scope.as_ref())?;
    if let Some(roots) = &scoped.write_roots {
        crate::write_scope::validate_write_tree(roots)?;
    }
    let mut mounts = paths.workspace_mounts(&scoped)?;
    for (target, (source, read_only)) in paths.mounts(process_mounts(e.workspace(), r.write_scope.is_some()))? {
        if let Some((previous, previous_read_only)) = mounts.get_mut(&target) {
            if previous != &source {
                return Err(invalid("container mount aliases resolve to different sources"));
            }
            *previous_read_only &= read_only;
        } else {
            mounts.insert(target, (source, read_only));
        }
    }
    let mut host = json!({
        "Mounts":mounts.into_iter().map(|(target,(source,read_only))|
            json!({"Type":"bind","Source":source,"Target":target,"ReadOnly":read_only})
        ).collect::<Vec<_>>(),
        "LogConfig":{"Type":"json-file","Config":{}}
    });
    if let Some(parent) = e.user_container_slice() {
        if cap["cgroup_driver"] != "systemd" || cap["cgroup_version"] != "2" {
            return Err(invalid("shared user container resources require systemd cgroup v2"));
        }
        host["CgroupParent"] = json!(parent);
    }
    let mut environment = r.env.clone();
    let restricted = matches!(e.policy().filesystem, crate::FilesystemPolicy::Restricted { .. });
    if e.policy().network == crate::ProcessNetwork::Isolated {
        host["NetworkMode"] = json!("none");
    } else if let Some(network) = network {
        match network {
            super::ContainerNetwork::Named(name) => host["NetworkMode"] = json!(name),
            super::ContainerNetwork::Connection { connection_container, resolv_conf } => {
                host["NetworkMode"] = json!(format!("container:{connection_container}"));
                host["Mounts"].as_array_mut().expect("container mounts").push(json!({
                    "Type":"bind","Source":resolv_conf,"Target":"/etc/resolv.conf","ReadOnly":true
                }));
            }
            super::ContainerNetwork::Workspace { .. } => return Err(invalid("workspace network has not been resolved")),
        }
    } else if restricted {
        return Err(invalid("restricted container execution requires a deployment-assigned network or isolated networking"));
    }
    if restricted {
        host["ReadonlyRootfs"] = json!(true);
        host["SecurityOpt"] = json!(["no-new-privileges:true"]);
        host["CapDrop"] = json!(["ALL"]);
        host["Tmpfs"] = json!({"/tmp":"rw,nosuid,nodev,mode=1777"});
        environment.entry("HOME".into()).or_insert_with(|| "/workspace".into());
        environment.entry("TMPDIR".into()).or_insert_with(|| "/tmp".into());
    }
    if r.write_scope.is_some() {
        host["ReadonlyRootfs"] = json!(true);
        host["SecurityOpt"] = json!(["no-new-privileges:true"]);
        host["CapDrop"] = json!(["ALL"]);
        if !restricted {
            host["CapAdd"] = json!(["DAC_OVERRIDE", "FOWNER"]);
        }
        environment = crate::write_scope::prepare_request(e.workspace(), r)?.env;
    }
    let environment = paths.environment(environment);
    let program = paths.program(&r.command[0]);
    if let Some(limit) = r.max_output_bytes {
        host["LogConfig"]["Config"] = json!({
            "max-size": format!("{}b", limit.saturating_mul(2).max(4096)),
            "max-file": "1"
        });
    }
    if streaming {
        host["LogConfig"] = json!({"Type":"none","Config":{}});
    }
    if let Some(value) = r.limits.memory_bytes {
        host["Memory"] = json!(value);
    }
    if let Some(value) = r.limits.cpu_cores {
        if value > i64::MAX as f64 / 1_000_000_000.0 {
            return Err(invalid("container CPU limit exceeds native representation"));
        }
        if value * 1_000_000_000.0 < 1.0 {
            return Err(invalid("container CPU limit is below one nanocpu"));
        }
        host["NanoCpus"] = json!((value * 1_000_000_000.0) as i64);
    }
    if let Some(value) = r.limits.pids_limit {
        host["PidsLimit"] = json!(value);
    }
    if let Some(binding) = &receipt.resources {
        if !binding.gpus.is_empty() {
            host["DeviceRequests"] = json!([{"Driver":"","Count":0,
                "DeviceIDs":binding.gpus.iter().map(|gpu|&gpu.device_id).collect::<Vec<_>>(),
                "Capabilities":[["gpu"]],"Options":{}}]);
        }
    }
    if let Some(size) = size {
        host["ConsoleSize"] = json!([size.rows, size.cols]);
    }
    let mut labels = json!({"aros.execution":id,"aros.owner":owner.trim(),"aros.backend":b.id()});
    if let Some(slot) = slot {
        labels["aros.capacity-slot"] = json!(slot.to_string());
    }
    // API create never pulls an absent image. Preserve the same exact argv,
    // mount, resource reservation and native labels for pipes and terminals.
    api_post(
        b,
        &format!("/containers/create?name={id}"),
        &json!({
            "Image":image,"Entrypoint":[program],"Cmd":r.command[1..],
            "User":container_user(restricted),
            "WorkingDir":remote,"Env":environment.iter().map(|(k,v)|format!("{k}={v}")).collect::<Vec<_>>(),
            "Tty":size.is_some(),"OpenStdin":streaming || size.is_some() || r.stdin.is_some(),
            "StdinOnce":!streaming && size.is_none() && r.stdin.is_some(),
            "AttachStdin":streaming || size.is_some() || r.stdin.is_some(),"AttachStdout":true,"AttachStderr":true,
            "Labels":labels,
            "HostConfig":host
        }),
    )?;
    Ok(id)
}

fn container_user(restricted: bool) -> String {
    #[cfg(unix)]
    if restricted {
        return format!("{}:{}", unsafe { libc::geteuid() }, unsafe { libc::getegid() });
    }
    let _ = restricted;
    String::new()
}

pub(crate) fn receipt_from_inspect(
    b: &BackendConfig,
    r: &ExecutionReceipt,
) -> Result<ExecutionReceipt> {
    let id = r
        .backend_execution_id
        .as_deref()
        .ok_or_else(|| invalid("container has no native identity"))?;
    let state = inspect(b, id)?;
    let mut result = r.clone();
    result.pid = None;
    let status = state
        .pointer("/State/Status")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    result.status = match status {
        "created" => {
            if let Some(error) = state
                .pointer("/State/Error")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                result.error = Some(error.into());
                result.completed_at = Some(now());
                ExecutionStatus::Failed
            } else {
                ExecutionStatus::Queued
            }
        }
        "running" | "restarting" => ExecutionStatus::Running,
        "paused" => ExecutionStatus::Paused,
        "exited" | "dead" => {
            result.exit_code = state
                .pointer("/State/ExitCode")
                .and_then(Value::as_i64)
                .map(|v| v as i32);
            result.completed_at = state
                .pointer("/State/FinishedAt")
                .and_then(Value::as_str)
                .map(str::to_owned);
            if result.exit_code == Some(0) {
                ExecutionStatus::Completed
            } else {
                ExecutionStatus::Failed
            }
        }
        _ => ExecutionStatus::Unknown,
    };
    if result.started_at.is_none() {
        result.started_at = state
            .pointer("/State/StartedAt")
            .and_then(Value::as_str)
            .filter(|s| !s.starts_with("0001-"))
            .map(str::to_owned);
    }
    if state.pointer("/State/OOMKilled").and_then(Value::as_bool) == Some(true) {
        result.error = Some("container exceeded its memory limit".into());
    }
    Ok(result)
}
pub(super) fn receipt(
    b: &BackendConfig,
    dir: &Path,
    r: &ExecutionReceipt,
) -> Result<ExecutionReceipt> {
    let mut result = receipt_from_inspect(b, r)?;
    if storage::published_file_exists(&dir.join("terminal-meta.json"))?
        && !dir.join("terminal-drained.json").exists()
    {
        result.stdout_truncated = true;
        result.error = Some("terminal attachment ended or its owner is absent (Docker Ctrl-P/Ctrl-Q detaches); retained output may be incomplete, input is unavailable; native execution remains observable and cancellable without replay".into());
    }
    if !result.status.is_terminal() {
        let request: ExecutionRequest = storage::read_json(&dir.join("request.json"))?;
        if let Some(started) = result.started_at.as_deref() {
            let mut timeout = request.timeout_ms.map(std::time::Duration::from_millis);
            let elapsed = crate::runtime_limit::running_elapsed(dir, started)?;
            if crate::runtime_limit::expired(dir, elapsed, &mut timeout)? {
                stop(b, &result)?;
                result = receipt_from_inspect(b, &result)?;
                if result.status.is_terminal() {
                    result.status = ExecutionStatus::TimedOut;
                }
            }
        }
    }
    if result.status != ExecutionStatus::Unknown {
        result.error = result.error.filter(|v| !v.starts_with("backend control"));
    }
    storage::write_json(&dir.join("receipt.json"), &result)?;
    Ok(result)
}
pub(crate) fn stop(b: &BackendConfig, r: &ExecutionReceipt) -> Result<()> {
    let id = r
        .backend_execution_id
        .as_deref()
        .ok_or_else(|| invalid("container has no native identity"))?;
    let value = inspect(b, id)?;
    if value.pointer("/State/Paused").and_then(Value::as_bool) == Some(true) {
        checked(b, &["unpause".into(), id.into()])?;
    }
    if value.pointer("/State/Running").and_then(Value::as_bool) == Some(true) {
        checked(b, &["stop".into(), "--time".into(), "1".into(), id.into()])?;
    } else if value.pointer("/State/Status").and_then(Value::as_str) == Some("created") {
        // A never-started registered container has no process to kill.
        return Ok(());
    }
    Ok(())
}

pub(crate) fn suspend(b: &BackendConfig, r: &ExecutionReceipt, paused: bool) -> Result<bool> {
    let before = receipt_from_inspect(b, r)?;
    if before.status.is_terminal() { return Ok(false); }
    if (before.status == ExecutionStatus::Paused) != paused {
        let id = before.backend_execution_id.as_deref().ok_or_else(|| invalid("container has no native identity"))?;
        checked(b, &[if paused { "pause".into() } else { "unpause".into() }, id.into()])?;
    }
    let actual = receipt_from_inspect(b, r)?;
    Ok(if paused { actual.status == ExecutionStatus::Paused } else { actual.status == ExecutionStatus::Running })
}

pub(crate) fn control(b: &BackendConfig, dir: &Path, r: &ExecutionReceipt, action: aros_protocol::JobControlAction) -> Result<ExecutionReceipt> {
    if action == aros_protocol::JobControlAction::Cancel { return cancel(b, dir, r); }
    let paused = action == aros_protocol::JobControlAction::Pause;
    if suspend(b, r, paused)? {
        crate::job_control::record_suspension(dir, paused)?;
    }
    receipt(b, dir, r)
}
pub(super) fn cancel(
    b: &BackendConfig,
    dir: &Path,
    r: &ExecutionReceipt,
) -> Result<ExecutionReceipt> {
    let mut result = receipt_from_inspect(b, r)?;
    if result.status.is_terminal() {
        storage::write_json(&dir.join("receipt.json"), &result)?;
        return Ok(result);
    }
    if result.status == ExecutionStatus::Queued {
        let id = r.backend_execution_id.as_deref().unwrap();
        checked(b, &["rm".into(), id.into()])?;
    } else {
        stop(b, r)?;
        result = receipt_from_inspect(b, r)?;
    }
    if result.status.is_terminal() || result.status == ExecutionStatus::Queued {
        result.status = ExecutionStatus::Cancelled;
        result.completed_at.get_or_insert_with(now);
    }
    storage::write_json(&dir.join("receipt.json"), &result)?;
    Ok(result)
}
pub(super) fn sync_output(b: &BackendConfig, dir: &Path, id: &str, stream: OutputStream, offset: u64) -> Result<()> {
    let mut r: ExecutionReceipt = storage::read_json(&dir.join("receipt.json"))?;
    if r.stdout.is_some() && r.stderr.is_some() {
        return Ok(());
    }
    let Some(native) = r.backend_execution_id.as_deref() else {
        return Ok(());
    };
    // Existing pages remain valid while a job runs. Fetch a new snapshot only
    // at the retained boundary, or once at completion to establish final size.
    if !r.status.is_terminal()
        && fs::metadata(dir.join(stream.as_str())).is_ok_and(|metadata| offset < metadata.len())
    {
        return Ok(());
    }
    inspect(b, native)?;
    let request: ExecutionRequest = storage::read_json(&dir.join("request.json"))?;
    let stdout = tempfile::NamedTempFile::new_in(dir)?;
    let stderr = tempfile::NamedTempFile::new_in(dir)?;
    let output = transport::run_to_files(
        command(b).args(["logs", native]),
        stdout.reopen()?,
        stderr.reopen()?,
        request.max_output_bytes,
        Duration::from_secs(15),
    )?;
    if !output.success {
        return Err(invalid("container output is unavailable from the daemon"));
    }
    r.stdout_truncated = true;
    r.stderr_truncated = true;
    r.error.get_or_insert_with(|| "container logs recovered after supervisor loss; original output completeness is unverified".into());
    for (name, recovered) in [("stdout", stdout), ("stderr", stderr)] {
        let path = dir.join(name);
        // Docker's json-file driver can lag its attach stream until a line is
        // terminated. A shorter matching projection is not evidence of a gap.
        let old_len = match fs::File::open(&path) {
            Ok(mut old) => {
                let len = old.metadata()?.len();
                let mut new = recovered.reopen()?;
                if !matching_prefix(&mut old, &mut new)? {
                    return Err(invalid(format!("container {name} log prefix is no longer available for {id}; previously retained output was preserved")));
                }
                len
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
            Err(error) => return Err(error.into()),
        };
        let recovered_len = recovered.as_file().metadata()?.len();
        if recovered_len > old_len || !path.exists() {
            recovered.persist(&path).map_err(|error| error.error)?;
        }
    }
    if r.status.is_terminal() {
        // Completed output is now a durable local asset. Later page reads must
        // not repeatedly download the entire daemon log.
        let asset = |name: &str| -> Result<AssetRef> {
            let path = dir.join(name);
            Ok(AssetRef {
                asset_id: format!("execution:{id}:{name}"),
                uri: format!("execution://{id}/{name}"),
                media_type: "application/octet-stream".into(),
                sha256: Some(storage::file_sha256(&path)?),
                size_bytes: Some(fs::metadata(path)?.len()),
            })
        };
        r.stdout = Some(asset("stdout")?);
        r.stderr = Some(asset("stderr")?);
    }
    storage::write_json(&dir.join("receipt.json"), &r)
}

fn matching_prefix(old: &mut fs::File, recovered: &mut fs::File) -> Result<bool> {
    let mut remaining = old.metadata()?.len().min(recovered.metadata()?.len());
    let mut original = [0; 64 * 1024];
    let mut incoming = [0; 64 * 1024];
    while remaining > 0 {
        let count = remaining.min(original.len() as u64) as usize;
        old.read_exact(&mut original[..count])?;
        recovered.read_exact(&mut incoming[..count])?;
        if original[..count] != incoming[..count] {
            return Ok(false);
        }
        remaining -= count as u64;
    }
    Ok(true)
}

pub(super) fn slot_active(b: &BackendConfig, state: &Path, slot: usize) -> Result<bool> {
    let owner = fs::read_to_string(state.join("executor-id"))?;
    let output = checked(
        b,
        &[
            "ps".into(),
            "--filter".into(),
            format!("label=aros.owner={}", owner.trim()),
            "--filter".into(),
            format!("label=aros.backend={}", b.id()),
            "--filter".into(),
            format!("label=aros.capacity-slot={slot}"),
            "--format".into(),
            "{{.ID}}".into(),
        ],
    )?;
    Ok(!output.stdout.iter().all(|b| b.is_ascii_whitespace()))
}

/// Use Docker's own daemon dialer for Unix sockets and Windows named pipes.
/// Only bounded control POSTs pass here; attach remains the native streaming CLI.
/// No ambiguous request is retried or followed by another create/start.
pub(crate) fn api_post(b: &BackendConfig, path: &str, body: &Value) -> Result<()> {
    let body = serde_json::to_vec(body)?;
    let mut request=format!("POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",body.len()).into_bytes();
    request.extend_from_slice(&body);
    let output = transport::run_open_input(
        command(b).args(["system", "dial-stdio"]),
        request,
        1024 * 1024,
        Duration::from_secs(15),
    )?;
    let header_end = output
        .stdout
        .windows(4)
        .position(|part| part == b"\r\n\r\n");
    let status = output
        .stdout
        .split(|byte| *byte == b'\n')
        .next()
        .and_then(|line| std::str::from_utf8(line).ok())
        .and_then(|line| line.strip_prefix("HTTP/1."))
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok());
    if output.success
        && !output.truncated
        && header_end.is_some()
        && status.is_some_and(|status| (200..300).contains(&status))
    {
        return Ok(());
    }
    let detail = header_end
        .map(|end| &output.stdout[end + 4..])
        .filter(|bytes| !bytes.is_empty())
        .unwrap_or(&output.stderr);
    Err(invalid(format!(
        "container API request not confirmed (HTTP {status:?}): {}",
        String::from_utf8_lossy(&detail[..detail.len().min(1024)])
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use aros_protocol::WorkspaceWriteScope;

    #[test]
    fn scoped_environment_projects_native_process_paths_into_container() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = crate::Workspace::open(temp.path().join("研究 space")).unwrap();
        workspace.ensure_directory("Sessions/s/scaling").unwrap();
        let process_root = crate::platform::command_path(workspace.root());
        #[cfg(windows)]
        assert_ne!(
            process_root,
            workspace.root(),
            "exercise both Win32 path spellings"
        );
        let mut request = ExecutionRequest {
            write_scope: Some(WorkspaceWriteScope {
                roots: vec!["Sessions/s/scaling".into()],
            }),
            ..Default::default()
        };
        for (key, root) in [
            ("CANONICAL_PATH", workspace.root()),
            ("PROCESS_PATH", process_root.as_path()),
        ] {
            request.env.insert(
                key.into(),
                root.join("Knowledge/source.txt").to_string_lossy().into_owned(),
            );
        }
        request.env.insert(
            "NEIGHBOR_PATH".into(),
            format!("{}-other/file", process_root.display()),
        );
        request.env.insert("CONTAINER_PATH".into(), "/opt/tools".into());
        let scoped_environment = |request: &ExecutionRequest| {
            ContainerPaths::new(&workspace).unwrap().environment(
                crate::write_scope::prepare_request(&workspace, request).unwrap().env)
        };
        let environment = scoped_environment(&request);
        for (key, child) in [
            ("HOME", "home"),
            ("USERPROFILE", "home"),
            ("XDG_CACHE_HOME", "cache"),
            ("XDG_CONFIG_HOME", "config"),
            ("XDG_DATA_HOME", "data"),
            ("XDG_STATE_HOME", "state"),
            ("TMPDIR", "tmp"),
            ("TMP", "tmp"),
            ("TEMP", "tmp"),
        ] {
            assert_eq!(
                environment[key],
                format!("/Sessions/s/scaling/.aros/process-state/{child}"),
                "{key}"
            );
            assert!(workspace.root()
                .join(format!("Sessions/s/scaling/.aros/process-state/{child}"))
                .is_dir());
        }
        for key in ["CANONICAL_PATH", "PROCESS_PATH"] {
            assert_eq!(environment[key], "/Knowledge/source.txt", "{key}");
        }
        for key in ["NEIGHBOR_PATH", "CONTAINER_PATH"] {
            assert_eq!(environment[key], request.env[key], "{key}");
        }
        request.env.insert("HOME".into(), "/custom-home".into());
        assert_eq!(
            scoped_environment(&request)["HOME"],
            "/custom-home"
        );
    }
}
