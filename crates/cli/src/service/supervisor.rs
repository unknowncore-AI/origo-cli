use super::{
    config::{self, Config},
    error, platform,
    store::{self, Control, Store},
    Result,
};
use aros_protocol::{ServiceProcess, ServiceReceipt};
use reqwest::blocking::Client;
use std::{
    collections::BTreeMap,
    fs::{File, OpenOptions},
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::Path,
    process::{Child, Command, ExitStatus, Stdio},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

fn lifecycle_record(
    config: &Config,
    store: &Store,
    event: &str,
    component: &str,
    pid: u32,
) -> BTreeMap<String, serde_json::Value> {
    BTreeMap::from([
        ("event".into(), event.into()),
        (
            "observed_at_ms".into(),
            serde_json::json!(SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .ok()
                .map(|elapsed| elapsed.as_millis() as u64)),
        ),
        ("instance_id".into(), config.instance_id.clone().into()),
        ("supervisor_pid".into(), std::process::id().into()),
        ("component".into(), component.into()),
        ("pid".into(), pid.into()),
        (
            "supervisor_log_path".into(),
            store
                .root
                .join("logs/supervisor.log")
                .to_string_lossy()
                .into_owned()
                .into(),
        ),
        (
            "log_path".into(),
            store
                .root
                .join("logs")
                .join(format!("{component}.log"))
                .to_string_lossy()
                .into_owned()
                .into(),
        ),
    ])
}

fn log_lifecycle(record: &BTreeMap<String, serde_json::Value>) {
    // Lifecycle evidence must not turn a failed log write into a service exit.
    let _ = writeln!(
        std::io::stderr().lock(),
        "service_lifecycle {}",
        serde_json::json!(record)
    );
}

struct Managed {
    name: &'static str,
    child: Child,
    #[cfg(windows)]
    job: aros_execution::ControlProcessJob,
    exit: Option<ExitStatus>,
    stopping: bool,
}

impl Managed {
    fn refresh(&mut self) -> Result<bool> {
        if self.exit.is_none() {
            self.exit = self.child.try_wait()?;
            return Ok(self.exit.is_some());
        }
        Ok(false)
    }
    fn receipt(&self, ready: bool) -> ServiceProcess {
        let state = match self.exit {
            Some(exit) if self.stopping || exit.success() => "stopped",
            Some(_) => "failed",
            None if self.stopping => "stopping",
            None if ready => "running",
            None => "starting",
        };
        ServiceProcess {
            name: self.name.into(),
            state: state.into(),
            pid: Some(self.child.id()),
        }
    }
    fn interrupt(&mut self, force: bool) -> Result<()> {
        self.refresh()?;
        if self.exit.is_none() {
            if force {
                #[cfg(windows)]
                self.job.terminate()?;
                #[cfg(not(windows))]
                platform::force(&mut self.child)?;
            } else if !self.stopping {
                platform::interrupt(&mut self.child)?;
            }
            self.stopping = true;
        }
        Ok(())
    }
}

impl Drop for Managed {
    fn drop(&mut self) {
        if self.exit.is_none() {
            let _ = platform::interrupt(&mut self.child);
        }
    }
}

struct StartupClock {
    started: Instant,
    migration_started: Option<Instant>,
    migration_elapsed: Duration,
}

impl StartupClock {
    fn new(started: Instant) -> Self {
        Self {
            started,
            migration_started: None,
            migration_elapsed: Duration::ZERO,
        }
    }

    fn migration(&mut self, active: bool) {
        if active {
            self.migration_started.get_or_insert_with(Instant::now);
        } else if let Some(started) = self.migration_started.take() {
            self.migration_elapsed += started.elapsed();
        }
    }

    fn elapsed(&self) -> Duration {
        let now = Instant::now();
        let migration_elapsed = self.migration_elapsed
            + self
                .migration_started
                .map_or(Duration::ZERO, |started| now - started);
        (now - self.started).saturating_sub(migration_elapsed)
    }
}

fn research_shutdown(client: &Client, config: &Config, token: &str) -> bool {
    client
        .post(format!(
            "http://127.0.0.1:{}/_aros/maintenance",
            config.research_port
        ))
        .bearer_auth(token)
        .json(&serde_json::json!({"action":"shutdown"}))
        .send()
        .and_then(reqwest::blocking::Response::error_for_status)
        .and_then(|response| response.json::<serde_json::Value>())
        .is_ok_and(|value| {
            value["instance_id"] == config.instance_id && value["state"] == "draining"
        })
}

pub(super) fn initial(config: &Config) -> ServiceReceipt {
    ServiceReceipt {
        runtime_root: config
            .runtime_root
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned()),
        runtime_id: config
            .runtime_root
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|s| s.to_string_lossy().into_owned()),
        state: "starting".into(),
        data_dir: config.data_dir.to_string_lossy().into_owned(),
        workspace_root: config.workspace.to_string_lossy().into_owned(),
        instance_id: Some(config.instance_id.clone()),
        host_url: Some(format!("http://127.0.0.1:{}", config.host_port)),
        research_url: Some(format!("http://127.0.0.1:{}", config.research_port)),
        universe_executable: config
            .universe
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned()),
        execution_supervisor: config
            .execution_supervisor
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned()),
        ..Default::default()
    }
}

fn logs(store: &Store, name: &str) -> Result<(File, File)> {
    std::fs::create_dir_all(store.root.join("logs"))?;
    let output = OpenOptions::new()
        .create(true)
        .append(true)
        .open(store.root.join("logs").join(format!("{name}.log")))?;
    Ok((output.try_clone()?, output))
}

fn spawn(config: &Config, store: &Store, name: &'static str, control: &Control) -> Result<Managed> {
    let mut command = if name == "host" {
        let mut command = Command::new(&config.host_binary);
        command.env("AROS_CONTROL_ADDRESS", control.address.to_string());
        command.env("AROS_CONTROL_TOKEN", &control.token);
        command
            .env_remove("AROS_EXECUTION_SUPERVISOR")
            .env_remove("AROS_RUNTIME_ROOT");
        if let Some(path) = &config.execution_supervisor {
            command.env("AROS_EXECUTION_SUPERVISOR", path);
        }
        if let Some(root) = &config.runtime_root {
            command.env("AROS_RUNTIME_ROOT", root);
        }
        // Preserve the exact selected interpreter, including its venv symlink.
        // Dedicated variables configure the Host's PDF worker only; they do
        // not inject research source paths into unrelated workspace processes.
        command.env("AROS_RESEARCH_PYTHON", &config.python);
        command.env(
            "AROS_RESEARCH_PYTHONPATH",
            std::env::join_paths(&config.python_paths)?,
        );
        command
            .arg("--data-dir")
            .arg(config.data_dir.join("host"))
            .arg("--workspace")
            .arg(&config.workspace)
            .arg("--listen")
            .arg(format!("127.0.0.1:{}", config.host_port))
            .arg("--research-url")
            .arg(format!("http://127.0.0.1:{}", config.research_port))
            .arg("--universe-root")
            .arg(config.data_dir.join("research/universe"))
            .arg("--instance-id")
            .arg(&config.instance_id);
        if let Some(access) = config.external_access {
            command
                .arg("--external-access")
                .arg(access.as_str())
                .arg("--control-state-root")
                .arg(&config.data_dir);
            if access == aros_protocol::ExternalAccess::None {
                for root in config::software_read_roots(config)? {
                    command.arg("--software-read-root").arg(root);
                }
            }
        }
        command
    } else {
        let mut command = Command::new(&config.python);
        command.env("AROS_CONTROL_TOKEN", &control.token);
        command.env("AROS_PERSONAL_USER_ID", &config.personal_user_id);
        config::python_environment(&mut command, &config.python_paths)?;
        if std::env::var_os("TIKTOKEN_CACHE_DIR").is_none_or(|dir| dir.is_empty()) {
            if let Some(cache) =
                std::env::var_os("DATA_GYM_CACHE_DIR").filter(|dir| !dir.is_empty())
            {
                command.env("TIKTOKEN_CACHE_DIR", cache);
            } else if let Some(root) = &config.runtime_root {
                let cache = root.join("python/tokenizer-cache");
                if cache.is_dir() {
                    command.env("TIKTOKEN_CACHE_DIR", cache);
                }
            }
        }
        command
            .args(["-m", "aros_research", "serve"])
            .arg("--data-dir")
            .arg(config.data_dir.join("research"))
            .arg("--harness")
            .arg(format!("http://127.0.0.1:{}", config.host_port))
            .arg("--listen")
            .arg(format!("127.0.0.1:{}", config.research_port));
        if let Some(executable) = &config.universe {
            command.arg("--universe").arg(executable);
        }
        command
    };
    let (stdout, stderr) = logs(store, name)?;
    command
        .env("AROS_INSTANCE_ID", &config.instance_id)
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(stderr);
    platform::service_child(&mut command);
    #[cfg(windows)]
    let job = aros_execution::ControlProcessJob::prepare(&mut command)?;
    let child = aros_execution::spawn_control_process(command, |mut command| command.spawn())?;
    #[cfg(windows)]
    job.start(&child)?;
    log_lifecycle(&lifecycle_record(
        config,
        store,
        "child_spawned",
        name,
        child.id(),
    ));
    Ok(Managed {
        name,
        child,
        #[cfg(windows)]
        job,
        exit: None,
        stopping: false,
    })
}

fn readiness(
    client: &Client,
    url: &str,
    instance_id: &str,
    component: Option<&str>,
) -> std::result::Result<(), String> {
    let response = client
        .get(format!("{url}/health"))
        .send()
        .map_err(|failure| {
            let mut message = failure.to_string();
            let mut cause = std::error::Error::source(&failure);
            while let Some(error) = cause {
                message.push_str(&format!(": {error}"));
                cause = error.source();
            }
            message
        })?;
    if !response.status().is_success() {
        return Err(format!("{url}/health returned HTTP {}", response.status()));
    }
    let body = response.json::<serde_json::Value>().map_err(|failure| {
        format!("{url}/health did not return a valid readiness response: {failure}")
    })?;
    if body["instance_id"] != instance_id {
        return Err(format!(
            "{url}/health answered for a different service instance"
        ));
    }
    if body["status"] != "ready" {
        return Err(format!("{url}/health reported status {}", body["status"]));
    }
    if component.is_some_and(|component| body["component"] != component) {
        return Err(format!(
            "{url}/health answered for a different service component"
        ));
    }
    Ok(())
}

fn healthy(client: &Client, url: &str, instance_id: &str, component: Option<&str>) -> bool {
    readiness(client, url, instance_id, component).is_ok()
}

type UniverseRead = std::thread::JoinHandle<std::result::Result<(), String>>;

fn universe_ready(
    pending: &mut Option<UniverseRead>,
    client: &Client,
    research_url: &str,
    remaining: Duration,
) -> std::result::Result<bool, String> {
    if let Some(read) = pending.take_if(|read| read.is_finished()) {
        return read
            .join()
            .map_err(|_| "Universe startup read stopped unexpectedly".to_string())?
            .map(|()| true);
    }
    if pending.is_some() {
        return Ok(false);
    }
    let request = client
        .post(format!("{research_url}/v1/research/universe/find"))
        .timeout(remaining)
        .json(&serde_json::json!({"scope":{"user_id":"local","workspace_id":"default"},"query":"","limit":1}));
    let read = std::thread::Builder::new()
        .spawn(move || {
            let response = request.send().map_err(|e| e.to_string())?;
            if !response.status().is_success() {
                return Err(format!(
                    "Configured Universe could not be read through research (HTTP {})",
                    response.status()
                ));
            }
            response
                .json::<serde_json::Value>()
                .map_err(|e| e.to_string())?;
            Ok(())
        })
        .map_err(|e| e.to_string())?;
    *pending = Some(read);
    Ok(false)
}

pub(super) fn owned_endpoint_alive(receipt: &ServiceReceipt) -> bool {
    let Some(instance) = &receipt.instance_id else {
        return false;
    };
    let Ok(client) = Client::builder()
        .timeout(Duration::from_millis(500))
        .no_proxy()
        .build()
    else {
        return false;
    };
    receipt
        .host_url
        .as_ref()
        .is_some_and(|url| healthy(&client, url, instance, None))
        || receipt
            .research_url
            .as_ref()
            .is_some_and(|url| healthy(&client, url, instance, Some("research")))
}

fn request(
    mut stream: TcpStream,
    control: &Control,
    receipt: &mut ServiceReceipt,
    clock: &mut StartupClock,
    host_pid: Option<u32>,
) -> Result<Option<bool>> {
    // Accepted sockets can inherit the nonblocking listener mode. This
    // framed control exchange waits for a complete line within its timeout.
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_millis(500)))?;
    stream.set_write_timeout(Some(Duration::from_secs(1)))?;
    let mut line = String::new();
    BufReader::new((&stream).take(4097)).read_line(&mut line)?;
    if line.len() > 4096 {
        return Ok(None);
    }
    let command: store::Command = serde_json::from_str(&line)?;
    if command.token != control.token {
        return Ok(None);
    }
    match command.operation.as_str() {
        "migration" => {
            if receipt.state != "starting"
                || command.instance_id.as_deref() != Some(control.instance_id.as_str())
                || host_pid.is_none()
                || command.pid != host_pid
            {
                return Ok(None);
            }
            clock.migration(command.migration.is_some());
            receipt.migration = command.migration;
        }
        "status" | "shutdown" => {}
        _ => return Ok(None),
    }
    serde_json::to_writer(&mut stream, receipt)?;
    stream.write_all(b"\n")?;
    Ok((command.operation == "shutdown").then_some(command.force))
}

pub(super) fn run(data_dir: &Path, instance_id: &str) -> Result<()> {
    let store = Store::open(data_dir)?;
    let _owner = store
        .owner_lock()?
        .ok_or("A service supervisor already owns this data directory")?;
    let config = store.config()?.ok_or("Missing service configuration")?;
    let _runtime_lease = super::runtime::lease(config.runtime_root.as_deref())?;
    if config.instance_id != instance_id {
        return Err("Service startup identity changed".into());
    }
    let mut receipt = initial(&config);
    receipt.supervisor_pid = Some(std::process::id());
    store.write("receipt.json", &receipt)?;
    if let Err(error) = platform::prepare_supervisor() {
        receipt.state = "failed".into();
        receipt.error = Some(super::error("supervisor_platform", error.to_string()));
        store.write("receipt.json", &receipt)?;
        return Err(error);
    }
    let _workspace = match super::workspace::supervise(&config) {
        Ok(lease) => lease,
        Err(error) => {
            receipt.state = "failed".into();
            receipt.error = Some(super::error("workspace_unavailable", error.to_string()));
            store.write("receipt.json", &receipt)?;
            return Err(error);
        }
    };
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    listener.set_nonblocking(true)?;
    let control = Control {
        instance_id: instance_id.into(),
        address: listener.local_addr()?,
        token: uuid::Uuid::new_v4().to_string(),
    };
    store.write("control.json", &control)?;
    let client = Client::builder()
        .timeout(Duration::from_millis(500))
        .no_proxy()
        .build()?;
    let mut children = Vec::new();
    let mut stopping = false;
    let mut forced = false;
    let started = Instant::now();
    let mut startup = StartupClock::new(started);
    let startup_timeout = Duration::from_secs(config.startup_timeout_secs);
    let mut universe_read = None;
    match spawn(&config, &store, "host", &control) {
        Ok(child) => children.push(child),
        Err(failure) => {
            receipt.state = "failed".into();
            receipt.error = Some(error(
                "service_spawn",
                format!("Could not start host: {failure}"),
            ));
            stopping = true;
        }
    }
    receipt.processes = children.iter().map(|child| child.receipt(false)).collect();
    store.write("receipt.json", &receipt)?;
    let mut last_probe = started - Duration::from_secs(1);
    let mut last_maintenance = started - Duration::from_secs(1);
    let mut maintenance_reported = false;
    loop {
        let mut changed = false;
        for child in &mut children {
            if child.refresh()? {
                changed = true;
                let exit = child.exit.unwrap();
                let mut evidence = lifecycle_record(
                    &config,
                    &store,
                    "child_exited",
                    child.name,
                    child.child.id(),
                );
                evidence.insert("exit_code".into(), serde_json::json!(exit.code()));
                evidence.insert("exit_status".into(), exit.to_string().into());
                evidence.insert(
                    "exit_code_hex".into(),
                    serde_json::json!(exit.code().map(|code| format!("0x{:08x}", code as u32))),
                );
                evidence.insert("stopping".into(), stopping.into());
                evidence.insert("stop_requested".into(), child.stopping.into());
                log_lifecycle(&evidence);
                if !stopping {
                    receipt.state = "failed".into();
                    let mut failure = error(
                        "service_exited",
                        format!(
                            "{} exited unexpectedly ({}). See {}",
                            child.name,
                            child.exit.unwrap(),
                            store
                                .root
                                .join("logs")
                                .join(format!("{}.log", child.name))
                                .display()
                        ),
                    );
                    failure.details = evidence;
                    receipt.error = Some(failure);
                    stopping = true;
                }
            }
        }
        if platform::interrupted() && !stopping {
            stopping = true;
            receipt.state = "stopping".into();
            changed = true;
        }
        if stopping && receipt.migration.take().is_some() {
            startup.migration(false);
            changed = true;
        }
        receipt.processes = children
            .iter()
            .map(|child| child.receipt(receipt.state == "ready"))
            .collect();
        match listener.accept() {
            Ok((stream, peer)) if peer.ip().is_loopback() => {
                let migration = receipt.migration.clone();
                let host_pid = children
                    .iter()
                    .find(|child| child.name == "host" && child.exit.is_none() && !child.stopping)
                    .map(|child| child.child.id());
                match request(stream, &control, &mut receipt, &mut startup, host_pid) {
                    Ok(Some(force)) => {
                        let mut evidence = lifecycle_record(
                            &config,
                            &store,
                            "shutdown_accepted",
                            "supervisor",
                            std::process::id(),
                        );
                        evidence.insert("force".into(), force.into());
                        log_lifecycle(&evidence);
                        stopping = true;
                        forced |= force;
                        if receipt.state != "failed" {
                            receipt.state = "stopping".into();
                        }
                        changed = true;
                    }
                    Ok(None) => {}
                    Err(error) => eprintln!("Service control request failed: {error}"),
                }
                changed |= migration != receipt.migration;
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(error.into()),
        }
        if !stopping
            && receipt.state == "starting"
            && receipt.migration.is_none()
            && (universe_read.is_some() || last_probe.elapsed() >= Duration::from_millis(250))
        {
            last_probe = Instant::now();
            let host_readiness = if universe_read.is_some() {
                Ok(())
            } else {
                readiness(
                    &client,
                    receipt.host_url.as_deref().unwrap(),
                    instance_id,
                    None,
                )
            };
            let host_ready = host_readiness.is_ok();
            // Research reads Host capabilities before it can serve requests.
            if host_ready
                && !children.iter().any(|child| child.name == "research")
                && startup.elapsed() < startup_timeout
            {
                match spawn(&config, &store, "research", &control) {
                    Ok(child) => children.push(child),
                    Err(failure) => {
                        receipt.state = "failed".into();
                        receipt.error = Some(error(
                            "service_spawn",
                            format!("Could not start research: {failure}"),
                        ));
                        stopping = true;
                    }
                }
                changed = true;
            }
            let research_started = children.iter().any(|child| child.name == "research");
            let research_readiness = if universe_read.is_some() {
                Ok(())
            } else if !stopping && host_ready && research_started {
                readiness(
                    &client,
                    receipt.research_url.as_deref().unwrap(),
                    instance_id,
                    Some("research"),
                )
            } else {
                Err("Research has not started while waiting for Host readiness".into())
            };
            let remaining = startup_timeout.saturating_sub(startup.elapsed());
            if !stopping
                && research_readiness.is_ok()
                && (config.universe.is_none() || !remaining.is_zero())
            {
                let ready = match config.universe {
                    Some(_) => universe_ready(
                        &mut universe_read,
                        &client,
                        receipt.research_url.as_deref().unwrap(),
                        remaining,
                    ),
                    None => Ok(true),
                };
                match ready {
                    Ok(false) => {}
                    Ok(true) => {
                        receipt.state = "ready".into();
                        changed = true;
                    }
                    Err(failure) => {
                        receipt.state = "failed".into();
                        receipt.error = Some(error("universe_unavailable", failure));
                        stopping = true;
                        changed = true;
                    }
                }
            } else if !stopping && remaining.is_zero() {
                receipt.state = "failed".into();
                let (component, reason) = if let Err(reason) = host_readiness {
                    ("Host", reason)
                } else if let Err(reason) = research_readiness {
                    ("Research", reason)
                } else {
                    ("Universe", "the initial read did not finish".into())
                };
                let mut failure = error(
                    "startup_timeout",
                    format!(
                        "{component} did not become ready within {} seconds: {reason}. Research {}. Logs: {}",
                        config.startup_timeout_secs,
                        if research_started { "was started" } else { "was not started" },
                        store.root.join("logs").display()
                    ),
                );
                failure
                    .details
                    .insert("waiting_for".into(), component.to_lowercase().into());
                failure
                    .details
                    .insert("host_ready".into(), host_ready.into());
                failure
                    .details
                    .insert("research_started".into(), research_started.into());
                failure.retryable = component == "Universe";
                receipt.error = Some(failure);
                stopping = true;
                changed = true;
            }
        }
        if stopping {
            if receipt.migration.take().is_some() {
                startup.migration(false);
                changed = true;
            }
            // Stop domain dispatch before draining Harness. Existing models/tools
            // finish at the host's own save boundary, independent of UI lifetime.
            let research_alive = children
                .iter()
                .any(|child| child.name == "research" && child.exit.is_none());
            for child in &mut children {
                if child.name == "research" || !research_alive || forced {
                    if child.exit.is_none() && (!child.stopping || forced) {
                        if child.name == "research" && !forced {
                            if last_maintenance.elapsed() >= Duration::from_secs(1) {
                                last_maintenance = Instant::now();
                                if research_shutdown(&client, &config, &control.token) {
                                    child.stopping = true;
                                    changed = true;
                                } else if !maintenance_reported {
                                    eprintln!("Waiting for the owned research process to accept maintenance; inspect research.log if its installed version lacks the maintenance endpoint");
                                    maintenance_reported = true;
                                }
                            }
                        } else {
                            child.interrupt(forced)?;
                            changed = true;
                        }
                    }
                }
            }
            if children.iter().all(|child| child.exit.is_some()) {
                if receipt.state != "failed" {
                    receipt.state = "stopped".into();
                }
                if forced && receipt.error.is_none() {
                    receipt.error = Some(error("forced_shutdown", "Services were forcibly terminated; unresolved execution requires reconciliation"));
                }
                receipt.processes = children.iter().map(|child| child.receipt(false)).collect();
                store.write("receipt.json", &receipt)?;
                break;
            }
        }
        if changed {
            receipt.processes = children
                .iter()
                .map(|child| child.receipt(receipt.state == "ready"))
                .collect();
            store.write("receipt.json", &receipt)?;
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepted_nonblocking_control_socket_receives_a_split_command() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, _) = listener.accept().unwrap();
        // BSD-derived accept implementations can inherit the listener's mode.
        server.set_nonblocking(true).unwrap();
        client.write_all(b"{\"token\":\"fixture\",").unwrap();
        let reply = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            client.write_all(b"\"operation\":\"status\"}\n").unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut line = String::new();
            BufReader::new(client).read_line(&mut line).unwrap();
            serde_json::from_str::<ServiceReceipt>(&line).unwrap()
        });
        let control = Control {
            instance_id: "retained-service".into(),
            address: listener.local_addr().unwrap(),
            token: "fixture".into(),
        };
        let mut receipt = ServiceReceipt {
            state: "ready".into(),
            instance_id: Some(control.instance_id.clone()),
            ..Default::default()
        };
        let mut clock = StartupClock::new(Instant::now());
        assert_eq!(
            request(server, &control, &mut receipt, &mut clock, None).unwrap(),
            None
        );
        assert_eq!(reply.join().unwrap().instance_id, receipt.instance_id);
    }
}
