use crate::{
    background::Launch,
    process::{now, open_lock, ExecutionIo, Reservation},
    storage, BackendConfig, ExecutionError, ExecutorOptions, LocalExecutor, Result,
};
use aros_protocol::{ExecutionReceipt, ExecutionRequest, ExecutionStatus};
use fs2::FileExt;
use std::{
    collections::BTreeMap,
    fs::{File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};

const BOOTSTRAP: &str = "AROS_EXECUTION_STDIO_BOOTSTRAP";

pub struct PreparedStdio {
    command: Command,
    guard: StdioGuard,
}

impl PreparedStdio {
    pub fn direct(command: Command) -> Self {
        Self {
            command,
            guard: StdioGuard { owned: None },
        }
    }

    pub fn into_parts(self) -> (Command, StdioGuard) {
        (self.command, self.guard)
    }
}

pub struct StdioGuard {
    owned: Option<OwnedStdio>,
}

struct OwnedStdio {
    directory: PathBuf,
    owner: Option<File>,
    launch: Option<File>,
    runtime: Option<File>,
    client: Option<File>,
}

impl StdioGuard {
    pub fn is_supervised(&self) -> bool {
        self.owned.is_some()
    }

    pub fn started(&mut self) -> Result<()> {
        let Some(owned) = &mut self.owned else {
            return Ok(());
        };
        owned.owner.take();
        let started = Instant::now();
        loop {
            if owned.directory.join("supervisor-ready.json").exists() {
                owned.launch.take();
                owned.runtime.take();
                return Ok(());
            }
            let receipt: ExecutionReceipt =
                storage::read_json(&owned.directory.join("receipt.json"))?;
            if receipt.status.is_terminal() || started.elapsed() >= Duration::from_secs(10) {
                mark_cancelled(&owned.directory)?;
                owned.launch.take();
                return Err(std::io::Error::other(
                    "stdio supervisor did not acknowledge ownership; inspect its execution receipt",
                )
                .into());
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    pub fn cancel(&self) -> Result<()> {
        if let Some(owned) = &self.owned {
            mark_cancelled(&owned.directory)?;
        }
        Ok(())
    }

    pub fn admitted(&self) -> Result<bool> {
        let Some(owned) = &self.owned else { return Ok(true) };
        let receipt: ExecutionReceipt = storage::read_json(&owned.directory.join("receipt.json"))?;
        if receipt.status.is_terminal() || receipt.status == ExecutionStatus::Unknown {
            return Err(std::io::Error::other(receipt.error.unwrap_or_else(|| {
                format!("stdio process stopped before connection: {:?}", receipt.status)
            })).into());
        }
        Ok(receipt.started_at.is_some())
    }
}

impl Drop for StdioGuard {
    fn drop(&mut self) {
        let Some(owned) = self.owned.take() else {
            return;
        };
        if owned.owner.is_some() {
            if let Ok(mut receipt) =
                storage::read_json::<ExecutionReceipt>(&owned.directory.join("receipt.json"))
            {
                receipt.status = ExecutionStatus::Cancelled;
                receipt.completed_at = Some(now());
                let _ = storage::write_json(&owned.directory.join("receipt.json"), &receipt);
            }
        } else {
            let _ = mark_cancelled(&owned.directory);
        }
    }
}

impl LocalExecutor {
    pub fn prepare_stdio(
        &self,
        command: &[String],
        cwd: &Path,
        environment: &BTreeMap<String, String>,
    ) -> Result<PreparedStdio> {
        let relative = cwd.strip_prefix(self.workspace.root()).map_err(|_| {
            std::io::Error::other("stdio working directory is outside its research workspace")
        })?;
        let request = ExecutionRequest {
            execution_id: format!("stdio-{}", uuid::Uuid::new_v4().simple()),
            command: command.to_vec(),
            cwd: if relative.as_os_str().is_empty() {
                ".".into()
            } else {
                relative.to_string_lossy().into()
            },
            env: environment.clone(),
            ..Default::default()
        };
        match self.selected_backend(&request)? {
            BackendConfig::Local { .. } if !cfg!(target_os = "linux") || self.installed_supervisor_program()?.is_none() => {
                return self
                    .prepare_process(command, cwd, environment)
                    .map(PreparedStdio::direct)
            }
            BackendConfig::Local { .. } | BackendConfig::Container { .. } => (),
            BackendConfig::Ssh { .. } => {
                return Err(ExecutionError::Unsupported(
                    "persistent stdio on the SSH execution backend",
                ))
            }
        }
        let program = self.supervisor_program()?;
        let runtime_root = crate::background::runtime_root(&program)?;
        let runtime = runtime_root
            .as_deref()
            .map(crate::lease_runtime)
            .transpose()?;
        let recorded = recorded_request(&request);
        let reserved = match self.reserve(&recorded, ExecutionIo::Stdio)? {
            Reservation::New(value) => value,
            Reservation::Existing(_) => {
                return Err(ExecutionError::ExecutionConflict(request.execution_id))
            }
        };
        let mut guard = StdioGuard {
            owned: Some(OwnedStdio {
                directory: reserved.directory.clone(),
                owner: Some(reserved.owner),
                launch: None,
                client: None,
                runtime,
            }),
        };
        let owned = guard.owned.as_mut().unwrap();
        let launch = open_lock(&reserved.directory.join("launch.lock"))?;
        FileExt::lock_exclusive(&launch)?;
        owned.launch = Some(launch);
        let client = open_lock(&reserved.directory.join("stdio-client.lock"))?;
        FileExt::lock_exclusive(&client)?;
        owned.client = Some(client);
        storage::write_json(
            &reserved.directory.join("supervisor.json"),
            &Launch {
                workspace_root: self.workspace.root().into(),
                options: ExecutorOptions {
                    software_catalog: None,
                    ..(*self.options).clone()
                },
                runtime_root,
                process_grants: (*self.workspace.process_grants).clone(),
                process_aliases: (*self.workspace.process_aliases).clone(),
            },
        )?;
        let mut command = Command::new(program);
        command
            .args(["--stdio", "--state-root"])
            .arg(&self.state_root)
            .arg("--execution-id")
            .arg(&request.execution_id)
            .current_dir(self.workspace.root())
            .env_clear()
            .envs(crate::process::base_environment(self.workspace.root()))
            .env(BOOTSTRAP, serde_json::to_string(&request)?);
        Ok(PreparedStdio { command, guard })
    }
}

fn recorded_request(request: &ExecutionRequest) -> ExecutionRequest {
    let mut recorded = request.clone();
    recorded.command.truncate(1);
    recorded.env.clear();
    recorded.stdin = None;
    recorded
}

fn mark_cancelled(directory: &Path) -> Result<()> {
    let receipt: ExecutionReceipt = storage::read_json(&directory.join("receipt.json"))?;
    if receipt.status.is_terminal() {
        return Ok(());
    }
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(directory.join("cancel"))
    {
        Ok(mut file) => {
            file.write_all(now().as_bytes())?;
            file.sync_all()?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => (),
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

struct ClientWatch {
    done: Arc<AtomicBool>,
    task: Option<thread::JoinHandle<()>>,
}

impl ClientWatch {
    fn start(directory: PathBuf) -> Result<Self> {
        let client = open_lock(&directory.join("stdio-client.lock"))?;
        let done = Arc::new(AtomicBool::new(false));
        let finished = done.clone();
        let task = thread::Builder::new()
            .name("stdio-client".into())
            .spawn(move || {
                while !finished.load(Ordering::Acquire) {
                    match FileExt::try_lock_exclusive(&client) {
                        Err(error) if crate::platform::lock_is_contended(&error) => (),
                        _ => {
                            let _ = mark_cancelled(&directory);
                            return;
                        }
                    }
                    thread::sleep(Duration::from_millis(20));
                }
            })?;
        Ok(Self {
            done,
            task: Some(task),
        })
    }
}

impl Drop for ClientWatch {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Release);
        if let Some(task) = self.task.take() {
            let _ = task.join();
        }
    }
}

pub fn run_stdio_supervisor(state_root: &Path, execution_id: &str) -> Result<i32> {
    let state_root = std::fs::canonicalize(state_root)?;
    let directory = crate::process::execution_directory(&state_root, execution_id)?;
    let bootstrap = std::env::var(BOOTSTRAP)
        .map_err(|_| std::io::Error::other("stdio launch input is unavailable"))?;
    std::env::remove_var(BOOTSTRAP);
    let request: ExecutionRequest = serde_json::from_str(&bootstrap)?;
    if request.execution_id != execution_id {
        return Err(ExecutionError::ExecutionConflict(execution_id.into()));
    }
    let launch: Launch = storage::read_json(&directory.join("supervisor.json"))?;
    let _runtime_lease = launch
        .runtime_root
        .as_deref()
        .map(crate::lease_runtime)
        .transpose()?;
    let mut executor =
        LocalExecutor::open_with_options(launch.workspace_root, &state_root, launch.options)?
            .with_process_grants(
                &launch.process_grants.read_only,
                &launch.process_grants.read_write,
            )?;
    executor.workspace.process_aliases = Arc::new(launch.process_aliases);
    let directory = executor.execution_dir(execution_id)?;
    let _owner = open_lock(&directory.join("owner.lock"))?;
    FileExt::lock_exclusive(&_owner)?;
    let mut receipt: ExecutionReceipt = storage::read_json(&directory.join("receipt.json"))?;
    let recorded = executor.execution_request(execution_id)?;
    if executor.execution_io(&directory)? != ExecutionIo::Stdio
        || receipt.status != ExecutionStatus::Queued
        || directory.join("supervisor-ready.json").exists()
        || !crate::process::same_request(&recorded, &recorded_request(&request))
    {
        return Err(ExecutionError::Unsupervised(execution_id.into()));
    }
    let backend = executor.stored_backend(&directory)?;
    let cwd = executor.workspace.resolve_existing(&request.cwd)?;
    executor.process_owner = Some(Arc::new(crate::process_owner::ProcessOwner::new()?));
    let _watch = ClientWatch::start(directory.clone())?;
    storage::write_json(
        &directory.join("supervisor-ready.json"),
        &serde_json::json!({
            "pid": std::process::id(), "execution_id": execution_id, "started_at": now()
        }),
    )?;
    if let Err(error) =
        executor.backend_dispatch(&backend, &request, &cwd, &directory, &mut receipt)
    {
        receipt.status = if receipt.backend_execution_id.is_some() {
            ExecutionStatus::Unknown
        } else {
            ExecutionStatus::Failed
        };
        receipt.completed_at = receipt.status.is_terminal().then(now);
        receipt.error = Some(error.to_string());
        storage::write_json(&directory.join("receipt.json"), &receipt)?;
    }
    if matches!(backend, BackendConfig::Container { .. }) && receipt.status.is_terminal() {
        crate::backends::container::purge(&backend, &directory, &receipt)?;
    }
    Ok(if receipt.status == ExecutionStatus::Completed {
        0
    } else {
        receipt.exit_code.filter(|code| *code != 0).unwrap_or(1)
    })
}
