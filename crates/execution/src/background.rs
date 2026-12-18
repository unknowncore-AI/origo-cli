//! A separately owned process keeps the existing execution lease and receipts
//! alive while Host/UI processes leave. It never creates a second job ledger.
use crate::{
    process::{now, open_lock, ExecutionIo, Reservation},
    storage, BackendConfig, ExecutionError, ExecutorOptions, LocalExecutor, Result,
};
use aros_protocol::{ExecutionReceipt, ExecutionRequest, ExecutionStatus};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use std::{
    fs::OpenOptions,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

#[derive(Serialize, Deserialize)]
pub(crate) struct Launch {
    pub workspace_root: PathBuf,
    pub options: ExecutorOptions,
    #[serde(default)]
    pub runtime_root: Option<PathBuf>,
    #[serde(default)]
    pub process_grants: crate::policy::ProcessGrants,
    #[serde(default)]
    pub process_aliases: Vec<crate::policy::ProcessPathAlias>,
}

impl LocalExecutor {
    pub fn execution_is_detached(&self, id: &str) -> Result<bool> {
        let directory = self.execution_dir(id)?;
        Ok(matches!(self.execution_io(&directory)?, ExecutionIo::Pipes | ExecutionIo::Background | ExecutionIo::Terminal { .. })
            && directory.join("supervisor-ready.json").try_exists()?)
    }

    /// Cancel an accepted background intent even before its dispatcher starts.
    /// Registration shares the launch lock and immutable request identity. It
    /// needs no usable backend, environment, resources or installed supervisor.
    /// If launch won the reservation, ordinary cancellation owns the outcome.
    pub fn cancel_pending(&self, request: ExecutionRequest) -> Result<ExecutionReceipt> {
        let directory = self.execution_dir(&request.execution_id)?;
        if request.command.first().is_none_or(|program| program.is_empty()) {
            return Err(ExecutionError::EmptyCommand);
        }
        let dispatch = self.dispatch_lock()?;
        let request_path = directory.join("request.json");
        if request_path.exists() {
            let stored: ExecutionRequest = storage::read_json(&request_path)?;
            if !crate::process::same_request(&stored, &request) {
                return Err(ExecutionError::ExecutionConflict(request.execution_id));
            }
            drop(dispatch);
            return self.cancel(&request.execution_id);
        }
        std::fs::create_dir_all(&directory)?;
        #[cfg(unix)]
        std::fs::File::open(self.state_root.join("executions"))?.sync_all()?;
        let owner = open_lock(&directory.join("owner.lock"))?;
        FileExt::lock_exclusive(&owner)?;
        storage::write_json(&directory.join("io.json"), &ExecutionIo::Background)?;
        let mut receipt = crate::process::new_receipt(&request);
        receipt.status = ExecutionStatus::Cancelled;
        receipt.completed_at = Some(now());
        // Publishing request.json makes the registration visible. Publish its
        // terminal result first so no late dispatcher can observe Queued here.
        storage::write_json(&directory.join("receipt.json"), &receipt)?;
        self.index_request(&request)?;
        storage::write_json(&request_path, &request)?;
        Ok(receipt)
    }

    pub(crate) fn supervisor_program(&self) -> Result<PathBuf> {
        self.installed_supervisor_program()?.ok_or(ExecutionError::Unsupported("background jobs need the installed aros-execution-supervisor; set executor background_supervisor or AROS_EXECUTION_SUPERVISOR explicitly"))
    }

    pub(crate) fn installed_supervisor_program(&self) -> Result<Option<PathBuf>> {
        let configured = self
            .options
            .background_supervisor
            .clone()
            .or_else(|| std::env::var_os("AROS_EXECUTION_SUPERVISOR").map(PathBuf::from));
        let path = configured.as_ref().cloned()
            .unwrap_or(std::env::current_exe()?.with_file_name(if cfg!(windows) {
                "aros-execution-supervisor.exe"
            } else {
                "aros-execution-supervisor"
            }));
        if !path.is_file() {
            if configured.is_none() {
                return Ok(None);
            }
            return Err(ExecutionError::Unsupported("background jobs need the installed aros-execution-supervisor; set executor background_supervisor or AROS_EXECUTION_SUPERVISOR explicitly"));
        }
        Ok(Some(std::fs::canonicalize(path)?))
    }

    /// Register once, transfer the same execution lease to a detached process,
    /// and wait for its durable ownership acknowledgement before returning.
    pub fn start_background(&self, request: ExecutionRequest) -> Result<ExecutionReceipt> {
        self.prepare_background(request)?.launch()
    }

    pub fn prepare_background(&self, request: ExecutionRequest) -> Result<crate::PreparedExecution> {
        let existing = self.execution_dir(&request.execution_id)?;
        if existing.join("request.json").exists() {
            let stored: ExecutionRequest = storage::read_json(&existing.join("request.json"))?;
            if !crate::process::same_request(&stored, &request)
                || matches!(self.execution_io(&existing)?, ExecutionIo::Terminal { .. } | ExecutionIo::Stdio)
            {
                return Err(ExecutionError::ExecutionConflict(request.execution_id));
            }
            return self.required_receipt(&request.execution_id)
                .map(crate::PreparedExecution::existing);
        }
        self.prepare_detached(request, ExecutionIo::Background)
    }

    pub(crate) fn prepare_detached(
        &self,
        request: ExecutionRequest,
        io: ExecutionIo,
    ) -> Result<crate::PreparedExecution> {
        let program = self.supervisor_program()?;
        let runtime_root = runtime_root(&program)?;
        let _runtime_lease = runtime_root
            .as_deref()
            .map(crate::lease_runtime)
            .transpose()?;
        let reserved = match self.reserve(&request, io)? {
            Reservation::Existing(receipt) => {
                return Ok(crate::PreparedExecution::existing(receipt));
            }
            Reservation::New(reserved) => reserved,
        };
        let executor = self.clone();
        Ok(crate::PreparedExecution::new(
            reserved.directory.clone(),
            reserved.receipt.clone(),
            move || {
                let _runtime_lease = _runtime_lease;
                executor.launch_detached(request, reserved, program, runtime_root, None)
            },
        ))
    }

    pub(crate) fn launch_detached(
        &self,
        request: ExecutionRequest,
        reserved: crate::process::ReservedExecution,
        program: PathBuf,
        runtime_root: Option<PathBuf>,
        launch_lock: Option<std::fs::File>,
    ) -> Result<ExecutionReceipt> {
        let directory = &reserved.directory;
        let launch_lock = match launch_lock {
            Some(launch_lock) => launch_lock,
            None => {
                let launch_lock = open_lock(&directory.join("launch.lock"))?;
                FileExt::lock_exclusive(&launch_lock)?;
                launch_lock
            }
        };
        storage::write_json(
            &directory.join("supervisor.json"),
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
        let log = OpenOptions::new()
            .create(true)
            .append(true)
            .open(directory.join("supervisor.log"))?;
        let mut command = Command::new(program);
        command
            .arg("--state-root")
            .arg(&self.state_root)
            .arg("--execution-id")
            .arg(&request.execution_id)
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log);
        let mut child = match detach(&mut command).and_then(|breakaway| {
            command.spawn().map_err(|error| {
                if breakaway {
                    std::io::Error::new(error.kind(), format!("CreateProcessW with CREATE_BREAKAWAY_FROM_JOB failed: {error}. The parent Windows Job must permit breakaway for the supervisor to outlive its launcher; start the Host outside a restrictive launcher Job."))
                } else { error }
            })
        }) {
            Ok(child) => child,
            Err(error) => {
                let mut receipt = reserved.receipt;
                receipt.status = ExecutionStatus::Failed;
                receipt.error = Some(format!("background supervisor did not start: {error}"));
                receipt.completed_at = Some(now());
                storage::write_json(&directory.join("receipt.json"), &receipt)?;
                return Ok(receipt);
            }
        };
        drop(reserved.owner);
        let started = Instant::now();
        let mut startup_exit = None;
        let mut acknowledgement_timed_out = false;
        while !directory.join("supervisor-ready.json").exists() {
            if let Some(status) = child.try_wait()? {
                startup_exit = Some(status);
                break;
            }
            if started.elapsed() >= Duration::from_secs(10) {
                acknowledgement_timed_out = true;
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let _ = thread::Builder::new()
            .name("background-owner-reap".into())
            .spawn(move || {
                let _ = child.wait();
            });
        if let Some(status) = startup_exit {
            let owner = open_lock(&directory.join("owner.lock"))?;
            match FileExt::try_lock_exclusive(&owner) {
                Ok(()) => {
                    let mut receipt: ExecutionReceipt =
                        storage::read_json(&directory.join("receipt.json"))?;
                    if receipt.status == ExecutionStatus::Queued
                        && !directory.join("supervisor-ready.json").exists()
                        && receipt.pid.is_none()
                        && receipt.started_at.is_none()
                        && receipt.backend_execution_id.is_none()
                    {
                        receipt.status = ExecutionStatus::Failed;
                        receipt.completed_at = Some(now());
                        receipt.error = Some(format!(
                            "background supervisor exited before ownership acknowledgement: {status}; command was not started"
                        ));
                        storage::write_json(&directory.join("receipt.json"), &receipt)?;
                    }
                }
                Err(error) if crate::platform::lock_is_contended(&error) => (),
                Err(error) => return Err(error.into()),
            }
        }
        drop(launch_lock);
        if acknowledgement_timed_out {
            return Err(std::io::Error::other("background supervisor has not acknowledged ownership; inspect the retained execution").into());
        }
        self.receipt(&request.execution_id)?
            .ok_or_else(|| ExecutionError::NotFound(request.execution_id))
    }
}

/// Internal binary entry. A persisted request is dispatched only while Queued
/// and before any previous ownership acknowledgement. Unknown is never replayed.
pub fn run_background_supervisor(state_root: &Path, execution_id: &str) -> Result<()> {
    supervise_background(state_root, execution_id, false)
}

pub fn take_over_queued_execution(state_root: &Path, execution_id: &str) -> Result<()> {
    supervise_background(state_root, execution_id, true)
}

fn unstarted(receipt: &ExecutionReceipt, directory: &Path) -> Result<bool> {
    Ok(matches!(receipt.status, ExecutionStatus::Queued | ExecutionStatus::Paused)
        && receipt.pid.is_none()
        && receipt.started_at.is_none()
        && receipt.backend_execution_id.is_none()
        && !directory.join("resource-launch.json").try_exists()?
        && !directory.join("terminal-meta.json").try_exists()?)
}

fn supervise_background(state_root: &Path, execution_id: &str, take_over: bool) -> Result<()> {
    let state_root = std::fs::canonicalize(state_root)?;
    let directory = crate::process::execution_directory(&state_root, execution_id)?;
    let handoff = if take_over {
        let launch = open_lock(&directory.join("launch.lock"))?;
        FileExt::try_lock_exclusive(&launch)?;
        let receipt = storage::read_json(&directory.join("receipt.json"))?;
        if !unstarted(&receipt, &directory)? {
            return Err(ExecutionError::Unsupervised(execution_id.into()));
        }
        Some(launch)
    } else { None };
    let launch: Launch = storage::read_json(&directory.join("supervisor.json"))?;
    let _runtime_lease = launch
        .runtime_root
        .as_deref()
        .map(crate::lease_runtime)
        .transpose()?;
    let owner = open_lock(&directory.join("owner.lock"))?;
    if take_over {
        match FileExt::try_lock_exclusive(&owner) {
            Ok(()) => (),
            Err(error) if crate::platform::lock_is_contended(&error) => {
                let receipt: ExecutionReceipt = storage::read_json(&directory.join("receipt.json"))?;
                if receipt.status != ExecutionStatus::Paused || !crate::job_control::pause_requested(&directory)? {
                    return Err(ExecutionError::Unsupervised(execution_id.into()));
                }
                FileExt::lock_exclusive(&owner)?;
            }
            Err(error) => return Err(error.into()),
        }
    } else {
        FileExt::lock_exclusive(&owner)?;
    }
    let mut receipt: ExecutionReceipt = storage::read_json(&directory.join("receipt.json"))?;
    if take_over && !unstarted(&receipt, &directory)? {
        return Err(ExecutionError::Unsupervised(execution_id.into()));
    }
    let mut executor =
        LocalExecutor::open_with_options(launch.workspace_root, &state_root, launch.options)?
            .with_process_grants(&launch.process_grants.read_only, &launch.process_grants.read_write)?;
    executor.workspace.process_aliases = std::sync::Arc::new(launch.process_aliases);
    let io = executor.execution_io(&directory)?;
    if !matches!(io, ExecutionIo::Pipes | ExecutionIo::Background | ExecutionIo::Terminal { .. })
        || (!take_over && (receipt.status != ExecutionStatus::Queued
            || directory.join("supervisor-ready.json").exists()))
    {
        return Err(ExecutionError::Unsupervised(execution_id.into()));
    }
    let request: ExecutionRequest = storage::read_json(&directory.join("request.json"))?;
    let backend = executor.stored_backend(&directory)?;
    if take_over {
        if matches!(backend, BackendConfig::Ssh { .. }) {
            return Err(ExecutionError::Unsupported("queued ownership transfer for SSH"));
        }
        executor.release_unstarted_allocation(&directory)?;
        receipt.resources = None;
        storage::write_json(&directory.join("receipt.json"), &receipt)?;
    }
    let cwd = executor.execution_directory_path(&backend, &request.cwd)?;
    executor.process_owner = Some(std::sync::Arc::new(crate::process_owner::ProcessOwner::new()?));
    storage::write_json(
        &directory.join("supervisor-ready.json"),
        &serde_json::json!({
            "pid":std::process::id(),"execution_id":execution_id,"started_at":now()
        }),
    )?;
    drop(handoff);
    let result = match io {
        ExecutionIo::Pipes | ExecutionIo::Background => {
            executor.backend_dispatch(&backend, &request, &cwd, &directory, &mut receipt)
        }
        ExecutionIo::Terminal { size } => executor.terminal_dispatch(
            &backend,
            &aros_protocol::TerminalRequest {
                execution: request,
                size,
            },
            &cwd,
            &directory,
            &mut receipt,
        ),
        ExecutionIo::Stdio => unreachable!(),
    };
    if let Err(error) = &result {
        receipt.status = if matches!(backend, BackendConfig::Local { .. })
            || receipt.backend_execution_id.is_none()
        {
            ExecutionStatus::Failed
        } else {
            ExecutionStatus::Unknown
        };
        receipt.error = Some(error.to_string());
        receipt.completed_at = receipt.status.is_terminal().then(now);
        storage::write_json(&directory.join("receipt.json"), &receipt)?;
    }
    result
}

pub(crate) fn runtime_root(program: &Path) -> Result<Option<PathBuf>> {
    if let Some(root) = std::env::var_os("AROS_RUNTIME_ROOT") {
        return Ok(Some(std::fs::canonicalize(root)?));
    }
    Ok(program
        .ancestors()
        .skip(1)
        .find(|root| root.join("bin/origo").is_file())
        .map(Path::to_owned))
}

#[cfg(unix)]
fn detach(command: &mut Command) -> std::io::Result<bool> {
    use std::os::unix::process::CommandExt;
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    Ok(false)
}
#[cfg(windows)]
fn detach(command: &mut Command) -> std::io::Result<bool> {
    use std::os::windows::process::CommandExt;
    use windows_sys::Win32::System::{
        JobObjects::IsProcessInJob,
        Threading::{
            GetCurrentProcess, CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP,
            DETACHED_PROCESS,
        },
    };
    let mut in_job = 0;
    if unsafe { IsProcessInJob(GetCurrentProcess(), std::ptr::null_mut(), &mut in_job) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    // Console detachment alone does not escape a parent's kill-on-close Job.
    // An installation whose parent Job forbids breakaway fails explicitly.
    let breakaway = if in_job != 0 {
        CREATE_BREAKAWAY_FROM_JOB
    } else {
        0
    };
    command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | breakaway);
    Ok(in_job != 0)
}
