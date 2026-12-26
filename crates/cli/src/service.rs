//! Local product lifecycle. Research and model loops remain in their owners.
mod access;
mod binding;
mod config;
mod platform;
mod runtime;
mod state_relocation;
mod store;
mod supervisor;
mod workspace;

pub(crate) use platform::prepare_cli_stdio;

use aros_protocol::{ErrorInfo, ServiceReceipt};
use binding::Binding;
use clap::{Args, Subcommand};
use std::{
    error::Error,
    fs::{File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
use store::{Control, Store};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

pub(crate) fn client_state_dir(explicit: Option<&Path>) -> Result<PathBuf> {
    let selected = config::selected_data_dir(explicit)?;
    Ok(local_data(&selected)?.0.join("client"))
}

fn local_data(selected: &Path) -> Result<(PathBuf, Binding)> {
    let source = config::directory(selected)?;
    let root = aros_state_layout::resolve_state_directory(&source)?;
    let binding = Binding::for_paths(&[selected, &source, &root])?;
    binding.open(&root)?;
    Ok((root, binding))
}

#[derive(Subcommand)]
pub enum ServiceCommand {
    /// Start the common host and research worker independently of this CLI.
    Up(UpArgs),
    /// Read this data directory's managed instance identity and state.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Stop only this managed instance, preserving its research and settings.
    Down {
        #[arg(long)]
        json: bool,
        /// Seconds to wait for graceful research and Harness shutdown.
        #[arg(long, default_value_t = 120, value_parser = clap::value_parser!(u64).range(1..=3600))]
        timeout: u64,
        /// Force remaining owned processes only after the graceful timeout.
        #[arg(long)]
        force: bool,
    },
    #[command(
        about = "Move stopped control state outside research files while preserving existing references"
    )]
    RelocateState {
        #[arg(long)]
        destination: PathBuf,
        #[arg(long)]
        json: bool,
    },
    #[command(
        about = "Read filesystem access supported by the selected Host without starting services"
    )]
    AccessSupport(access::AccessSupportArgs),
    #[command(hide = true)]
    Supervise {
        #[arg(long)]
        instance_id: String,
    },
}

#[derive(Args, Default)]
pub struct UpArgs {
    /// Human identity for this personal installation's inbox and conversation attribution.
    #[arg(long, env = "ORIGO_PERSONAL_USER_ID")]
    personal_user_id: Option<String>,
    /// Qiushi Engine CLI installation directory.
    #[arg(long)]
    runtime: Option<PathBuf>,
    /// Choose the research directory on first start. Later starts reuse the saved workspace.
    #[arg(long)]
    workspace: Option<PathBuf>,
    /// Local program access outside the workspace. This does not extend file commands or mounts.
    /// Omit to keep the saved mode (initially read_write).
    #[arg(long, value_name = "none|read|read_write")]
    external_access: Option<aros_protocol::ExternalAccess>,
    #[arg(long, env = "ORIGO_HOST_BINARY")]
    host_binary: Option<PathBuf>,
    /// Independent background execution supervisor selected for this instance.
    #[arg(long, env = "ORIGO_EXECUTION_SUPERVISOR")]
    execution_supervisor: Option<PathBuf>,
    #[arg(long, env = "ORIGO_PYTHON")]
    python: Option<PathBuf>,
    /// Repository root, research package root, or source directory; otherwise use the installed module.
    #[arg(long, env = "ORIGO_RESEARCH_ROOT")]
    research_root: Option<PathBuf>,
    /// Optional Universe executable. It is invoked by research, not a resident service.
    #[arg(long, env = "ORIGO_UNIVERSE_BINARY")]
    universe: Option<PathBuf>,
    /// Host loopback port; omit to retain the saved port, or use zero for a new available port.
    #[arg(long)]
    port: Option<u16>,
    /// Research loopback port; omit to retain the saved port, or use zero for a new available port.
    #[arg(long)]
    research_port: Option<u16>,
    #[arg(long, default_value_t = 60, value_parser = clap::value_parser!(u64).range(1..=600))]
    startup_timeout: u64,
    #[arg(long)]
    json: bool,
}

pub(super) fn error(code: &str, message: impl Into<String>) -> ErrorInfo {
    ErrorInfo {
        code: code.into(),
        message: message.into(),
        ..Default::default()
    }
}

fn empty(data_dir: &Path) -> ServiceReceipt {
    ServiceReceipt {
        state: "stopped".into(),
        data_dir: data_dir.to_string_lossy().into_owned(),
        workspace_root: config::default_workspace(data_dir)
            .unwrap_or_else(|_| data_dir.join("workspace"))
            .to_string_lossy()
            .into_owned(),
        ..Default::default()
    }
}

fn observe(data_dir: &Path) -> Result<ServiceReceipt> {
    let path = data_dir.join("service/receipt.json");
    let Some(mut receipt): Option<ServiceReceipt> = store::read(&path)? else {
        return Ok(empty(data_dir));
    };
    let control = store::read::<Control>(&data_dir.join("service/control.json"))?;
    if let Some(control) = control.filter(|c| Some(&c.instance_id) == receipt.instance_id.as_ref())
    {
        if let Ok(current) = store::contact(&control, "status", false) {
            return Ok(current);
        }
        if !matches!(receipt.state.as_str(), "stopped" | "failed") {
            receipt = store::read::<ServiceReceipt>(&path)?
                .filter(|saved| saved.instance_id == receipt.instance_id)
                .unwrap_or(receipt);
        }
    }
    if !matches!(receipt.state.as_str(), "stopped" | "failed") {
        receipt.state = "unknown".into();
        receipt.error = Some(error("supervisor_unreachable", "The recorded supervisor is unavailable. No recorded PID was signalled; inspect the managed logs and any surviving instance before restarting."));
    }
    receipt.data_dir = data_dir.to_string_lossy().into_owned();
    Ok(receipt)
}

pub fn local_host(data_dir: Option<&Path>) -> Result<(String, PathBuf)> {
    let selected = config::selected_data_dir(data_dir)?;
    let (root, binding) = local_data(&selected)?;
    let current = observe(&root)?;
    let ready = if current.state == "ready" {
        current
    } else {
        up(
            &root,
            &binding,
            &UpArgs {
                startup_timeout: 60,
                ..Default::default()
            },
        )?
    };
    if ready.state != "ready" {
        return Err(ready
            .error
            .map(|err| err.message)
            .unwrap_or_else(|| format!("Research service is {}", ready.state))
            .into());
    }
    ready
        .host_url
        .map(|url| (url, selected))
        .ok_or_else(|| "Local research address is missing".into())
}

fn up(data_dir: &Path, binding: &Binding, args: &UpArgs) -> Result<ServiceReceipt> {
    let store = Store::open(data_dir)?;
    let operation = store.operation_lock()?;
    if aros_state_layout::resolve_state_directory(data_dir)? != data_dir {
        return Err("Control state moved while this command was waiting; repeat service up".into());
    }
    let old = store.config()?;
    binding.verify(data_dir, old.as_ref())?;
    let existing = observe(data_dir)?;
    if matches!(existing.state.as_str(), "ready" | "starting") {
        let config = old.ok_or("The running instance has no saved startup configuration")?;
        if !config::same_requested(args, &config)? {
            return Err("This data directory already has a running instance with different configuration; stop it explicitly before changing startup paths or ports.".into());
        }
        if existing.state == "ready" {
            return Ok(existing);
        }
        drop(operation);
        return wait_for_startup(&store, &config, None, None);
    }
    let Some(owner) = store.owner_lock()? else {
        return Err("A supervisor still owns this data directory; read service status before starting another instance.".into());
    };
    if supervisor::owned_endpoint_alive(&existing) {
        return Err("A matching managed service remains reachable without its supervisor. Refusing to start a second owner; inspect service status and logs.".into());
    }
    let previous_access = old
        .as_ref()
        .and_then(|value| value.external_access)
        .unwrap_or(aros_protocol::ExternalAccess::ReadWrite);
    let executions = args
        .external_access
        .filter(|access| *access != previous_access)
        .map(|_| {
            aros_execution::lease_offline_execution_state(&data_dir.join("host/execution"))
                .map_err(|error| format!("Cannot change filesystem access: {error}"))
        })
        .transpose()?;
    let mut config = config::resolve(data_dir, args, old.as_ref())?;
    let _runtime_lease = runtime::lease(config.runtime_root.as_deref())?;
    let initial = old.is_none()
        && aros_execution::LocalExecutor::bound_workspace(&data_dir.join("host/execution"))?
            .is_none();
    let (_workspace_start, workspace_owner) = workspace::prepare_start(
        &config.workspace,
        &mut config.workspace_identity,
        initial.then_some(&store),
    )?;
    config::prepare_workspace(&config)?;
    store.write("config.json", &config)?;
    if initial {
        std::fs::remove_file(store.root.join(workspace::PENDING_OWNER))?;
    }
    binding.remember(&config)?;
    drop(executions);
    let initial = supervisor::initial(&config);
    store.write("receipt.json", &initial)?;
    let process = (|| -> Result<Child> {
        std::fs::create_dir_all(store.root.join("logs"))?;
        let log = OpenOptions::new()
            .create(true)
            .append(true)
            .open(store.root.join("logs/supervisor.log"))?;
        let mut command = Command::new(std::env::current_exe()?);
        command
            .env_remove("ORIGO_HOST")
            .arg("--data-dir")
            .arg(&config.data_dir)
            .args(["service", "supervise", "--instance-id", &config.instance_id])
            .current_dir(&config.data_dir)
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log);
        platform::detach(&mut command)?;
        drop(workspace_owner);
        drop(owner);
        Ok(command.spawn()?)
    })();
    let process = match process {
        Ok(process) => process,
        Err(failure) => {
            let mut receipt = initial;
            receipt.state = "failed".into();
            receipt.error = Some(error("supervisor_start", failure.to_string()));
            store.write("receipt.json", &receipt)?;
            return Ok(receipt);
        }
    };
    wait_for_startup(&store, &config, Some(process), Some(operation))
}

fn wait_for_startup(
    store: &Store,
    config: &config::Config,
    mut process: Option<Child>,
    mut operation: Option<File>,
) -> Result<ServiceReceipt> {
    let contact_timeout = Duration::from_secs(config.startup_timeout_secs + 5);
    let mut last_contact = Instant::now();
    loop {
        let receipt = observe(&config.data_dir)?;
        if receipt.instance_id.as_deref() != Some(config.instance_id.as_str()) {
            return Err("Service startup was replaced by another instance".into());
        }
        if matches!(receipt.state.as_str(), "ready" | "failed" | "stopped") {
            return Ok(receipt);
        }
        if receipt.state != "unknown" {
            // The supervisor has accepted lifetime ownership. Do not hold the
            // operation lock while waiting for readiness or a long migration.
            operation.take();
            last_contact = Instant::now();
        }
        let exited = match process.as_mut() {
            Some(process) => process.try_wait()?.map(|status| (process.id(), status)),
            None => None,
        };
        if let Some((pid, status)) = exited {
            let _operation = match operation.take() {
                Some(lock) => lock,
                None => store.operation_lock()?,
            };
            let mut receipt = observe(&config.data_dir)?;
            if receipt.instance_id.as_deref() != Some(config.instance_id.as_str()) {
                return Err("Service startup was replaced by another instance".into());
            }
            if matches!(receipt.state.as_str(), "ready" | "failed" | "stopped") {
                return Ok(receipt);
            }
            receipt.state = "failed".into();
            receipt.migration = None;
            receipt.supervisor_pid = Some(pid);
            receipt.error = Some(error(
                "supervisor_exited",
                format!(
                    "Supervisor exited ({status}); inspect {}",
                    store.root.join("logs/supervisor.log").display()
                ),
            ));
            store.write("receipt.json", &receipt)?;
            return Ok(receipt);
        }
        if last_contact.elapsed() >= contact_timeout {
            let mut receipt = receipt;
            receipt.error = Some(error("supervisor_unreachable", "The service supervisor did not respond. Startup was not confirmed; no shutdown was requested. Read service status and supervisor.log."));
            return Ok(receipt);
        }
        std::thread::sleep(Duration::from_millis(80));
    }
}

fn stopped_unowned(store: &Store, receipt: &ServiceReceipt) -> Result<Option<ServiceReceipt>> {
    if !matches!(receipt.state.as_str(), "failed" | "unknown") {
        return Ok(None);
    }
    let Some(_owner) = store.owner_lock()? else {
        return Ok(None);
    };
    let Some(mut stopped): Option<ServiceReceipt> = store.read("receipt.json")? else {
        return Ok(None);
    };
    if stopped.instance_id != receipt.instance_id {
        return Err("Service instance changed during shutdown".into());
    }
    if stopped.state == "stopped" {
        return Ok(Some(stopped));
    }
    if stopped.state == "failed"
        && stopped
            .processes
            .iter()
            .any(|process| !matches!(process.state.as_str(), "stopped" | "failed"))
    {
        return Ok(None);
    }
    if supervisor::owned_endpoint_alive(&stopped) {
        return Ok(None);
    }
    if stopped.state != "failed" {
        stopped.error = receipt.error.clone();
        for process in &mut stopped.processes {
            if !matches!(process.state.as_str(), "stopped" | "failed") {
                process.state = "unknown".into();
            }
        }
    }
    stopped.state = "stopped".into();
    stopped.migration = None;
    store.write("receipt.json", &stopped)?;
    Ok(Some(stopped))
}

fn down(data_dir: &Path, binding: &Binding, timeout: u64, force: bool) -> Result<ServiceReceipt> {
    if !data_dir.join("service").exists() {
        return Ok(empty(data_dir));
    }
    let store = Store::open(data_dir)?;
    let _operation = store.operation_lock()?;
    if aros_state_layout::resolve_state_directory(data_dir)? != data_dir {
        return Err(
            "Control state moved while this command was waiting; repeat service down".into(),
        );
    }
    binding.open(data_dir)?;
    let current = observe(data_dir)?;
    if current.state == "stopped" {
        return Ok(current);
    }
    if let Some(stopped) = stopped_unowned(&store, &current)? {
        return Ok(stopped);
    }
    let Some(control) = store.read::<Control>("control.json")? else {
        return Ok(current);
    };
    if control.instance_id != current.instance_id.as_deref().unwrap_or_default() {
        return Err("Service control identity does not match its receipt".into());
    }
    let mut deadline = Instant::now() + Duration::from_secs(timeout);
    let mut forced = false;
    let mut acknowledged = false;
    let mut contact_error = None;
    loop {
        // A lost response does not establish whether the supervisor received the
        // command. Shutdown is idempotent; retry it until acknowledged or timed out.
        if !acknowledged {
            match store::contact(&control, "shutdown", forced) {
                Ok(_) => {
                    acknowledged = true;
                    contact_error = None;
                }
                Err(error) => contact_error = Some(error.to_string()),
            }
        }
        let receipt = observe(data_dir)?;
        if receipt.state == "stopped" {
            return Ok(receipt);
        }
        if let Some(stopped) = stopped_unowned(&store, &receipt)? {
            return Ok(stopped);
        }
        if Instant::now() >= deadline {
            if force && !forced {
                forced = true;
                acknowledged = false;
                contact_error = None;
                deadline = Instant::now() + Duration::from_secs(10);
            } else {
                let mut receipt = receipt;
                let phase = if forced { "Forced" } else { "Graceful" };
                let mut message = format!("{phase} shutdown did not complete before its timeout.");
                if let Some(error) = contact_error {
                    message.push_str(&format!(
                        " The shutdown request was not acknowledged: {error}."
                    ));
                }
                receipt.error = Some(error("shutdown_pending", message));
                return Ok(receipt);
            }
        }
        std::thread::sleep(Duration::from_millis(80));
    }
}

fn output(receipt: &ServiceReceipt, json: bool) -> Result<()> {
    if json {
        writeln!(io::stdout().lock(), "{}", serde_json::to_string(receipt)?)?;
    } else {
        let mut output = io::stdout().lock();
        if receipt.instance_id.is_none() && receipt.state == "stopped" && receipt.error.is_none() {
            writeln!(output, "No managed instance recorded.\nData: {}\nDefault workspace: {}",
                receipt.data_dir, receipt.workspace_root)?;
            writeln!(output, "If reopening existing work, check the selected directory and storage first.")?;
            return Ok(());
        }
        writeln!(output, "Research service: {}", receipt.state)?;
        if let Some(id) = &receipt.instance_id {
            writeln!(output, "Instance: {id}")?;
        }
        if let Some(url) = &receipt.host_url {
            writeln!(output, "Host: {url}")?;
        }
        writeln!(
            output,
            "Workspace: {}\nData: {}",
            receipt.workspace_root, receipt.data_dir
        )?;
        if receipt.state == "stopped" && !Path::new(&receipt.workspace_root).is_dir() {
            writeln!(output, "Cannot access the saved workspace. Check the mount and permissions before starting.")?;
        }
        for process in &receipt.processes {
            writeln!(
                output,
                "{}: {}{}",
                process.name,
                process.state,
                process
                    .pid
                    .map(|pid| format!(" (PID {pid})"))
                    .unwrap_or_default()
            )?;
        }
        if let Some(migration) = &receipt.migration {
            writeln!(
                output,
                "Migration: {} {} -> {} ({})",
                migration.component, migration.from_version, migration.to_version, migration.stage
            )?;
        }
        if let Some(error) = &receipt.error {
            writeln!(output, "{}: {}", error.code, error.message)?;
        }
    }
    Ok(())
}

pub fn run(data_dir: Option<PathBuf>, command: ServiceCommand) -> Result<()> {
    let selected = config::selected_data_dir(data_dir.as_deref())?;
    if let ServiceCommand::AccessSupport(args) = command {
        return access::support(&selected, &args);
    }
    if let ServiceCommand::Supervise { instance_id } = command {
        return supervisor::run(
            &aros_state_layout::resolve_state_directory(&config::directory(&selected)?)?,
            &instance_id,
        );
    }
    let json = match &command {
        ServiceCommand::Up(args) => args.json,
        ServiceCommand::Status { json }
        | ServiceCommand::Down { json, .. }
        | ServiceCommand::RelocateState { json, .. } => *json,
        _ => unreachable!(),
    };
    let stop_requested = matches!(&command, ServiceCommand::Down { .. });
    let start_requested = matches!(&command, ServiceCommand::Up(_));
    let result = if let ServiceCommand::RelocateState { destination, .. } = command {
        state_relocation::relocate(&selected, &destination)
    } else {
        local_data(&selected).and_then(|(root, binding)| match command {
            ServiceCommand::Up(args) => up(&root, &binding, &args),
            ServiceCommand::Status { .. } => observe(&root),
            ServiceCommand::Down { timeout, force, .. } => down(&root, &binding, timeout, force),
            _ => unreachable!(),
        })
    };
    let command_failed = result.is_err();
    let receipt = result.unwrap_or_else(|failure| {
        let mut receipt = local_data(&selected)
            .and_then(|(root, _)| observe(&root))
            .unwrap_or_else(|_| ServiceReceipt {
                state: "unknown".into(),
                ..empty(&selected)
            });
        receipt.error = Some(error("service_command", failure.to_string()));
        receipt
    });
    output(&receipt, json)?;
    if command_failed
        || (start_requested && receipt.state != "ready")
        || (stop_requested && receipt.state != "stopped")
        || matches!(
            receipt.state.as_str(),
            "failed" | "unknown" | "starting" | "stopping"
        )
    {
        return Err(receipt
            .error
            .map(|error| error.message)
            .unwrap_or_else(|| format!("Service is {}", receipt.state))
            .into());
    }
    Ok(())
}
