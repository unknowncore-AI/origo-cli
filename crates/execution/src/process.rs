use crate::{platform, storage, ExecutionError, Result, Workspace};
use aros_protocol::{AssetRef, ExecutionReceipt, ExecutionRequest, ExecutionStatus, TerminalSize};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

const POLL: Duration = Duration::from_millis(10);
const TERMINATION_GRACE: Duration = Duration::from_millis(200);

pub use aros_protocol::{OutputChunk, OutputStream};

enum ReceiptRead {
    Snapshot,
    Refresh,
    Control(u64),
}

/// One workspace binding and private execution-receipt directory.
/// Clones and reopened handles observe the same execution identities.
/// Closing a handle does not stop its executions.
#[derive(Clone, Debug)]
pub struct LocalExecutor {
    pub(crate) workspace: Workspace,
    pub(crate) state_root: PathBuf,
    pub(crate) options: std::sync::Arc<crate::ExecutorOptions>,
    pub(crate) index: std::sync::Arc<std::sync::Mutex<rusqlite::Connection>>,
    pub(crate) pdf_renderer: std::sync::Arc<crate::product_worker::ProductPythonBinding>,
    pub(crate) research_environment:
        std::sync::Arc<std::sync::OnceLock<aros_protocol::ExecutionEnvironmentRef>>,
    pub(crate) local_resources:
        std::sync::Arc<std::sync::OnceLock<crate::resources::binding::PoolBinding>>,
    pub(crate) process_owner: Option<std::sync::Arc<crate::process_owner::ProcessOwner>>,
}

#[derive(Serialize, Deserialize)]
struct Binding {
    workspace_root: PathBuf,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub(crate) enum ExecutionIo {
    #[default]
    Pipes,
    Background,
    Stdio,
    Terminal {
        size: TerminalSize,
    },
}

pub(crate) enum Reservation {
    Existing(ExecutionReceipt),
    New(ReservedExecution),
}

pub(crate) struct ReservedExecution {
    pub directory: PathBuf,
    pub cwd: PathBuf,
    pub owner: File,
    pub receipt: ExecutionReceipt,
}

impl LocalExecutor {
    pub fn open(workspace_root: impl AsRef<Path>, state_root: impl AsRef<Path>) -> Result<Self> {
        let config_path = state_root.as_ref().join("executor-options.json");
        let options = if config_path.exists() {
            storage::read_json(&config_path)?
        } else {
            crate::ExecutorOptions::default()
        };
        Self::open_with_options(workspace_root, state_root, options)
    }

    /// Read the workspace already bound to this execution state before preparing files.
    pub fn bound_workspace(state_root: &Path) -> Result<Option<PathBuf>> {
        match storage::read_json::<Binding>(&state_root.join("workspace.json")) {
            Ok(binding) => Ok(Some(binding.workspace_root)),
            Err(ExecutionError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    pub fn open_with_options(
        workspace_root: impl AsRef<Path>,
        state_root: impl AsRef<Path>,
        mut options: crate::ExecutorOptions,
    ) -> Result<Self> {
        options.validate()?;
        ensure_state_available(state_root.as_ref())?;
        fs::create_dir_all(state_root.as_ref())?;
        let state_root = fs::canonicalize(state_root)?;
        let dispatch = lock_dispatch(&state_root)?;
        let bound = Self::bound_workspace(&state_root)?;
        let mut workspace = match &bound {
            Some(root) => {
                let workspace = Workspace::open_existing(workspace_root)?;
                if root != workspace.root() {
                    return Err(ExecutionError::InvalidPath(
                        "execution state belongs to a different workspace".into(),
                    ));
                }
                workspace
            }
            None => Workspace::open(workspace_root)?,
        };
        let (policy, aliases) = options.policy.bind(workspace.root(), &state_root)?;
        options.policy = policy;
        workspace.process_policy = std::sync::Arc::new(options.policy.clone());
        workspace.process_aliases = std::sync::Arc::new(aliases);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&state_root, fs::Permissions::from_mode(0o700))?;
        }
        if bound.is_none() {
            storage::write_json(
                &state_root.join("workspace.json"),
                &Binding {
                    workspace_root: workspace.root().into(),
                },
            )?;
        }
        fs::create_dir_all(state_root.join("executions"))?;
        if !state_root.join("executor-id").exists() {
            storage::atomic_write(
                &state_root.join("executor-id"),
                uuid::Uuid::new_v4().simple().to_string().as_bytes(),
            )?;
        }
        drop(dispatch);
        crate::backends::bind_workspace_networks(&mut options, &workspace, &state_root)?;
        let index = crate::index::open(&state_root)?;
        let local_resources = std::sync::OnceLock::new();
        if let Some(binding) = crate::resources::binding::restore(workspace.root(), &state_root)? {
            let _ = local_resources.set(binding);
        }
        let executor = Self {
            workspace,
            options: std::sync::Arc::new(options),
            index: std::sync::Arc::new(std::sync::Mutex::new(index)),
            pdf_renderer: std::sync::Arc::default(),
            research_environment: std::sync::Arc::default(),
            local_resources: std::sync::Arc::new(local_resources),
            process_owner: None,
            state_root,
        };
        Ok(executor)
    }

    pub fn workspace(&self) -> &Workspace {
        &self.workspace
    }

    pub(crate) fn dispatch_lock(&self) -> Result<File> {
        lock_dispatch(&self.state_root)
    }

    /// Durable identity of this execution ledger, reused across reopen. Shared
    /// control stores use it to avoid replaying work on a different local ledger.
    pub fn identity(&self) -> Result<String> {
        Ok(fs::read_to_string(self.state_root.join("executor-id"))?)
    }

    /// Persist intent before spawning. A repeated ID must have the same request;
    /// it always returns the original record and never dispatches again.
    pub fn start(&self, request: ExecutionRequest) -> Result<ExecutionReceipt> {
        self.prepare_start(request)?.launch()
    }

    pub fn prepare_start(&self, request: ExecutionRequest) -> Result<crate::PreparedExecution> {
        #[cfg(target_os = "linux")]
        if !self.execution_dir(&request.execution_id)?.join("request.json").try_exists()?
            && self.installed_supervisor_program()?.is_some()
        {
            return self.prepare_detached(request, ExecutionIo::Pipes);
        }
        let reservation = self.reserve(&request, ExecutionIo::Pipes)?;
        let reserved = match reservation {
            Reservation::Existing(receipt) => {
                return Ok(crate::PreparedExecution::existing(receipt));
            }
            Reservation::New(reserved) => reserved,
        };
        let executor = self.clone();
        Ok(crate::PreparedExecution::new(
            reserved.directory.clone(),
            reserved.receipt.clone(),
            move || executor.launch_pipes(request, reserved),
        ))
    }

    pub(crate) fn launch_pipes(
        &self,
        request: ExecutionRequest,
        reserved: ReservedExecution,
    ) -> Result<ExecutionReceipt> {
        let ReservedExecution {
            directory,
            cwd,
            owner,
            receipt,
        } = reserved;
        let executor = self.clone();
        let backend = self.stored_backend(&directory)?;
        let directory_copy = directory.clone();
        let receipt_copy = receipt.clone();
        let spawn = thread::Builder::new()
            .name(format!("exec-{}", request.execution_id))
            .spawn(move || {
                let _owner = owner;
                let mut receipt = receipt_copy;
                if let Err(error) = executor.backend_dispatch(
                    &backend,
                    &request,
                    &cwd,
                    &directory_copy,
                    &mut receipt,
                ) {
                    receipt.status = if matches!(backend, crate::BackendConfig::Local { .. })
                        || receipt.backend_execution_id.is_none()
                    {
                        ExecutionStatus::Failed
                    } else {
                        ExecutionStatus::Unknown
                    };
                    receipt.error = Some(error.to_string());
                    receipt.completed_at = receipt.status.is_terminal().then(now);
                    let _ = storage::write_json(&directory_copy.join("receipt.json"), &receipt);
                }
            });
        if let Err(error) = spawn {
            let mut failed = receipt;
            failed.status = ExecutionStatus::Failed;
            failed.error = Some(error.to_string());
            failed.completed_at = Some(now());
            storage::write_json(&directory.join("receipt.json"), &failed)?;
            return Ok(failed);
        }
        Ok(receipt)
    }

    /// Pipe and PTY processes use the same identity reservation and private
    /// receipt owner. The I/O mode is immutable for a registered execution.
    pub(crate) fn reserve(
        &self,
        request: &ExecutionRequest,
        io: ExecutionIo,
    ) -> Result<Reservation> {
        let directory = self.execution_dir(&request.execution_id)?;
        if request
            .command
            .first()
            .is_none_or(|program| program.is_empty())
        {
            return Err(ExecutionError::EmptyCommand);
        }
        let dispatch = self.dispatch_lock()?;
        if self.state_root.join("purged-executions").join(&request.execution_id).exists() {
            return Err(ExecutionError::ExecutionConflict(request.execution_id.clone()));
        }
        fs::create_dir_all(&directory)?;
        let request_path = directory.join("request.json");
        if request_path.exists() {
            let stored: ExecutionRequest = storage::read_json(&request_path)?;
            if !same_request(&stored, request) || self.execution_io(&directory)? != io {
                return Err(ExecutionError::ExecutionConflict(
                    request.execution_id.clone(),
                ));
            }
            // Request identity is immutable once published. Remote observation
            // may wait for transport IO; it must not hold user-wide admission.
            drop(dispatch);
            return self
                .receipt_observed(&request.execution_id)?
                .map(Reservation::Existing)
                .ok_or_else(|| ExecutionError::NotFound(request.execution_id.clone()));
        }
        let backend = self.selected_backend(request)?;
        backend.validate_request(request, matches!(io, ExecutionIo::Terminal { .. }))?;
        let effective = self.options.policy.apply(request, &backend);
        backend.validate_request(&effective, matches!(io, ExecutionIo::Terminal { .. }))?;
        crate::write_scope::validate_request(self, request, &backend)?;
        if !matches!(io, ExecutionIo::Terminal { .. })
            || crate::terminal::requires_admission(self, &effective)
        {
            self.validate_resources(&backend, &effective)?;
        }
        let remote = matches!(backend, crate::BackendConfig::Ssh { .. });
        let cwd = self.execution_directory_path(&backend, &request.cwd)?;
        if !remote && !cwd.is_dir() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotADirectory,
                "execution cwd is not a directory",
            )
            .into());
        }
        #[cfg(unix)]
        File::open(self.state_root.join("executions"))?.sync_all()?;
        let owner = open_lock(&directory.join("owner.lock"))?;
        FileExt::lock_exclusive(&owner)?;
        storage::write_json(&directory.join("io.json"), &io)?;
        storage::write_json(&directory.join("backend.json"), &backend)?;
        if let Some(environment) = self.configured_environment(request)? {
            storage::write_json(&directory.join("environment.json"), &environment)?;
        } else if directory.join("environment.json").exists() {
            fs::remove_file(directory.join("environment.json"))?;
        }
        self.index_request(request)?;
        storage::write_json(&request_path, &request)?;
        let mut receipt = new_receipt(&request);
        receipt.backend_id = Some(backend.id().to_owned());
        receipt.workspace_root = Some(backend.workspace_root(self.workspace.root()));
        storage::write_json(&directory.join("receipt.json"), &receipt)?;
        Ok(Reservation::New(ReservedExecution {
            directory,
            cwd,
            owner,
            receipt,
        }))
    }

    pub(crate) fn execution_io(&self, directory: &Path) -> Result<ExecutionIo> {
        match storage::read_json(&directory.join("io.json")) {
            Ok(mode) => Ok(mode),
            Err(ExecutionError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                Ok(ExecutionIo::Pipes)
            }
            Err(error) => Err(error),
        }
    }

    /// Original accepted request, independent of current Run settings or
    /// backend discovery. Reading it does not contact the execution target.
    pub fn execution_request(&self, id: &str) -> Result<ExecutionRequest> {
        let directory = self.execution_dir(id)?;
        storage::read_json(&directory.join("request.json")).map_err(|error| match error {
            ExecutionError::Io(error) if error.kind() == std::io::ErrorKind::NotFound =>
                ExecutionError::NotFound(id.into()),
            other => other,
        })
    }

    /// Returns a durable receipt. Lost ownership becomes Unknown, retaining the
    /// PID and evidence; it does not imply that an external process has stopped.
    pub fn receipt(&self, execution_id: &str) -> Result<Option<ExecutionReceipt>> {
        self.observe_receipt(execution_id, ReceiptRead::Refresh)
    }

    /// Last persisted state and immutable ownership, without contacting an
    /// external backend. Local owner loss is still observed. Use `receipt` for
    /// an explicit native refresh; a snapshot does not assert remote liveness.
    pub fn receipt_snapshot(&self, execution_id: &str) -> Result<Option<ExecutionReceipt>> {
        self.observe_receipt(execution_id, ReceiptRead::Snapshot)
    }

    /// Return last persisted state and schedule a coalesced native refresh for
    /// active remote work. Polling many jobs never waits for any one transport;
    /// callers wanting a synchronous native observation can still use receipt().
    pub fn receipt_observed(&self, execution_id: &str) -> Result<Option<ExecutionReceipt>> {
        let receipt = self.receipt_snapshot(execution_id)?;
        if receipt.as_ref().is_some_and(|r| !r.status.is_terminal()) {
            crate::observations::refresh(self, execution_id)?;
        }
        Ok(receipt)
    }

    pub(crate) fn deliver_control(&self, execution_id: &str, sequence: u64) -> Result<()> {
        self.observe_receipt(execution_id, ReceiptRead::Control(sequence))?;
        Ok(())
    }

    fn observe_receipt(&self, execution_id: &str, read: ReceiptRead) -> Result<Option<ExecutionReceipt>> {
        let directory = self.execution_dir(execution_id)?;
        if !directory.join("request.json").exists() {
            return Ok(None);
        }
        let receipt_path = directory.join("receipt.json");
        let mut receipt = match storage::read_json::<ExecutionReceipt>(&receipt_path) {
            Ok(receipt) => receipt,
            Err(ExecutionError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                new_receipt(&storage::read_json::<ExecutionRequest>(
                    &directory.join("request.json"),
                )?)
            }
            Err(error) => return Err(error),
        };
        if receipt.status.is_terminal() {
            return Ok(Some(receipt));
        }
        let backend = self.stored_backend(&directory)?;
        let deliver_ssh = matches!(read, ReceiptRead::Control(_))
            && matches!(backend, crate::BackendConfig::Ssh { .. })
            && receipt.backend_execution_id.is_some();
        if !deliver_ssh && directory.join("supervisor.json").exists() {
            let launch = open_lock(&directory.join("launch.lock"))?;
            match FileExt::try_lock_exclusive(&launch) {
                Err(error) if platform::lock_is_contended(&error) => return Ok(Some(receipt)),
                Err(error) => return Err(error.into()),
                Ok(()) => (),
            }
        }
        if !matches!(backend, crate::BackendConfig::Local { .. }) {
            if matches!(read, ReceiptRead::Snapshot) {
                return Ok(Some(receipt));
            }
            let owner = open_lock(&directory.join("owner.lock"))?;
            let claim = if deliver_ssh {
                FileExt::lock_exclusive(&owner)
            } else {
                FileExt::try_lock_exclusive(&owner)
            };
            match claim {
                Ok(()) => {
                    receipt = storage::read_json(&receipt_path)?;
                    if receipt.status.is_terminal() {
                        return Ok(Some(receipt));
                    }
                    // A detached backend remains queryable after this host's
                    // initial dispatch owner has gone; never redispatch it.
                    // A Host can exit after saving cancellation but before
                    // delivering it. The same execution owner resumes that
                    // intent; never restart the job or infer that it stopped.
                    let cancelled = directory.join("cancel").exists();
                    let intent = if !cancelled || matches!(read, ReceiptRead::Control(_)) {
                        crate::job_control::intent(&directory)?
                    } else {
                        None
                    };
                    if let ReceiptRead::Control(sequence) = read {
                        if intent.as_ref().map(|current| current.sequence) != Some(sequence) {
                            return Ok(Some(receipt));
                        }
                    }
                    let observation = if cancelled {
                        self.external_cancel(&backend, &directory, &receipt)
                    } else if let Some(intent) = intent {
                        match backend {
                            crate::BackendConfig::Ssh { .. } => crate::backends::ssh::control(&backend, &directory, &receipt, intent.action),
                            _ => crate::backends::container::control(&backend, &directory, &receipt, intent.action),
                        }
                    } else {
                        self.external_receipt(&backend, &directory, &receipt)
                    };
                    match observation {
                        Ok(observed) => return Ok(Some(observed)),
                        Err(error) => {
                            receipt.status = ExecutionStatus::Unknown;
                            receipt.error = Some(format!("backend control unavailable: {error}"));
                            storage::write_json(&receipt_path, &receipt)?;
                            return Ok(Some(receipt));
                        }
                    }
                }
                Err(error) if platform::lock_is_contended(&error) => return Ok(Some(receipt)),
                Err(error) => return Err(error.into()),
            }
        }
        if receipt.status == ExecutionStatus::Unknown {
            return Ok(Some(receipt));
        }
        let owner = open_lock(&directory.join("owner.lock"))?;
        match FileExt::try_lock_exclusive(&owner) {
            Ok(()) => {
                // The supervisor may have committed between the first read and unlock.
                match storage::read_json(&receipt_path) {
                    Ok(current) => receipt = current,
                    Err(ExecutionError::Io(error))
                        if error.kind() == std::io::ErrorKind::NotFound => (),
                    Err(error) => return Err(error),
                }
                if !receipt.status.is_terminal() {
                    receipt.status = ExecutionStatus::Unknown;
                    receipt.error = Some("execution supervisor is absent; reconcile the original execution before taking further action".into());
                    storage::write_json(&receipt_path, &receipt)?;
                }
            }
            Err(error) if platform::lock_is_contended(&error) => (),
            Err(error) => return Err(error.into()),
        }
        Ok(Some(receipt))
    }

    /// A bounded observation wait. Reaching its deadline never cancels the job.
    pub fn wait(&self, execution_id: &str, duration: Duration) -> Result<ExecutionReceipt> {
        let started = Instant::now();
        let directory = self.execution_dir(execution_id)?;
        let remote = !matches!(self.stored_backend(&directory)?, crate::BackendConfig::Local { .. });
        loop {
            let receipt = self.receipt_snapshot(execution_id)?
                .ok_or_else(|| ExecutionError::NotFound(execution_id.into()))?;
            if remote && !receipt.status.is_terminal() {
                crate::observations::refresh(self, execution_id)?;
            }
            if receipt.status.is_terminal()
                || (!remote && receipt.status == ExecutionStatus::Unknown)
                || started.elapsed() >= duration
            {
                return Ok(receipt);
            }
            let poll = if remote { Duration::from_millis(100) } else { POLL };
            thread::sleep(poll.min(duration.saturating_sub(started.elapsed())));
        }
    }

    /// Persist cancellation and schedule remote delivery without waiting for
    /// native control IO. The returned receipt is the last actual state, not a
    /// claim that the process has already stopped. Local owners read the marker.
    pub fn request_cancel(&self, execution_id: &str) -> Result<ExecutionReceipt> {
        let (receipt, backend) = self.prepare_cancellation(execution_id)?;
        if backend.is_some_and(|backend| !matches!(backend, crate::BackendConfig::Local { .. })) {
            crate::observations::cancel(self, execution_id)?;
        }
        Ok(receipt)
    }

    /// Requests cancellation and waits for the native delivery attempt. Observe
    /// this or a subsequent receipt for the actual terminal state.
    pub fn cancel(&self, execution_id: &str) -> Result<ExecutionReceipt> {
        let (receipt, backend) = self.prepare_cancellation(execution_id)?;
        let Some(backend) = backend else { return Ok(receipt) };
        let directory = self.execution_dir(execution_id)?;
        if !matches!(backend, crate::BackendConfig::Local { .. }) {
            let owner = open_lock(&directory.join("owner.lock"))?;
            // Serialize with an in-flight native observation after persisting
            // intent, so that observation cannot swallow a late cancellation.
            FileExt::lock_exclusive(&owner)?;
            let current: ExecutionReceipt = storage::read_json(&directory.join("receipt.json"))?;
            if current.status.is_terminal() {
                return Ok(current);
            }
            return match self.external_cancel(&backend, &directory, &current) {
                Ok(receipt) => Ok(receipt),
                Err(error) => {
                    let mut receipt = current;
                    receipt.status = ExecutionStatus::Unknown;
                    receipt.error = Some(format!("backend cancellation unavailable: {error}"));
                    storage::write_json(&directory.join("receipt.json"), &receipt)?;
                    Err(error)
                }
            };
        }
        self.required_receipt(execution_id)
    }

    fn prepare_cancellation(&self, execution_id: &str) -> Result<(ExecutionReceipt, Option<crate::BackendConfig>)> {
        let receipt = self.receipt_snapshot(execution_id)?
            .ok_or_else(|| ExecutionError::NotFound(execution_id.into()))?;
        if receipt.status.is_terminal() {
            return Ok((receipt, None));
        }
        let directory = self.execution_dir(execution_id)?;
        let backend = self.stored_backend(&directory)?;
        if receipt.status == ExecutionStatus::Unknown
            && matches!(backend, crate::BackendConfig::Local { .. })
        {
            return Err(ExecutionError::Unsupervised(execution_id.into()));
        }
        // The first request owns the timestamp. Concurrent/repeated cancellation
        // does not race to replace the same marker on Windows.
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(directory.join("cancel"))
        {
            Ok(mut marker) => {
                marker.write_all(now().as_bytes())?;
                marker.sync_all()?;
                #[cfg(unix)]
                File::open(&directory)?.sync_all()?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => (),
            Err(error) => return Err(error.into()),
        }
        self.resource_notify();
        Ok((receipt, Some(backend)))
    }

    pub fn read_output(
        &self,
        execution_id: &str,
        stream: OutputStream,
        offset: u64,
        max_bytes: usize,
    ) -> Result<OutputChunk> {
        let receipt = self.receipt_snapshot(execution_id)?
            .ok_or_else(|| ExecutionError::NotFound(execution_id.into()))?;
        let directory = self.execution_dir(execution_id)?;
        if self.execution_io(&directory)? == ExecutionIo::Stdio {
            return Err(ExecutionError::Unsupported("stdio execution output belongs to its connected client and is not recorded"));
        }
        let backend = self.stored_backend(&directory)?;
        if matches!(backend, crate::BackendConfig::Ssh { .. }) {
            // SSH owns these bytes remotely. Its paged read changes no local
            // receipt and can proceed while observation/cancellation owns the
            // execution lock. Falling back to absent local files would invent
            // EOF and can discard the caller's remaining output.
            if let Some(output) = self.external_output(
                &backend, &directory, execution_id, stream, offset, max_bytes,
            )? {
                return Ok(output);
            }
        } else if matches!(backend, crate::BackendConfig::Container { .. }) {
            // A completed capture is already an immutable local asset. PTYs
            // combine both streams and legitimately have no stderr asset.
            let finalized = receipt.status.is_terminal() && receipt.stdout.is_some()
                && (receipt.stderr.is_some()
                    || matches!(self.execution_io(&directory)?, ExecutionIo::Terminal { .. }));
            if !finalized {
                let owner = open_lock(&directory.join("owner.lock"))?;
                let owns = if receipt.status.is_terminal() {
                    // Another reader may be publishing the recovered final
                    // log. Its provisional local file cannot establish EOF.
                    FileExt::lock_exclusive(&owner)?;
                    true
                } else {
                    match FileExt::try_lock_exclusive(&owner) {
                        Ok(()) => true,
                        Err(error) if platform::lock_is_contended(&error) => false,
                        Err(error) => return Err(error.into()),
                    }
                };
                if owns {
                    self.external_output(&backend, &directory, execution_id, stream, offset, max_bytes)?;
                }
            }
        }
        let path = directory.join(stream.as_str());
        let mut file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let retained = match stream {
                    OutputStream::Stdout => receipt.stdout.is_some(),
                    OutputStream::Stderr => receipt.stderr.is_some(),
                };
                if retained {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        format!(
                            "retained {} output is missing for execution {execution_id}",
                            stream.as_str()
                        ),
                    )
                    .into());
                }
                return Ok(OutputChunk {
                    data: Vec::new(),
                    offset,
                    next_offset: offset,
                    total_bytes: 0,
                    truncated: false,
                });
            }
            Err(error) => return Err(error.into()),
        };
        let total_bytes = file.metadata()?.len();
        file.seek(SeekFrom::Start(offset))?;
        let mut data = Vec::new();
        // Appends after this observation belong to a subsequent page. Reading
        // beyond it would return a cursor larger than the advertised total.
        file.take((max_bytes as u64).min(total_bytes.saturating_sub(offset)))
            .read_to_end(&mut data)?;
        let next_offset = offset.saturating_add(data.len() as u64);
        Ok(OutputChunk {
            data,
            offset,
            next_offset,
            total_bytes,
            truncated: next_offset < total_bytes,
        })
    }

    pub(crate) fn required_receipt(&self, id: &str) -> Result<ExecutionReceipt> {
        self.receipt(id)?
            .ok_or_else(|| ExecutionError::NotFound(id.into()))
    }

    pub(crate) fn execution_dir(&self, id: &str) -> Result<PathBuf> {
        execution_directory(&self.state_root, id)
    }
}

pub(crate) fn execution_directory(state_root: &Path, id: &str) -> Result<PathBuf> {
    if id.is_empty()
        || id.len() > 128
        || !id.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
    {
        return Err(ExecutionError::InvalidExecutionId);
    }
    Ok(state_root.join("executions").join(id))
}

fn ensure_state_available(state: &Path) -> Result<()> {
    aros_state_layout::ensure_control_state_available(state)
        .map_err(|error| std::io::Error::other(error).into())
}

fn lock_dispatch(state: &Path) -> Result<File> {
    ensure_state_available(state)?;
    let lock = open_lock(&state.join("dispatch.lock"))?;
    FileExt::lock_exclusive(&lock)?;
    ensure_state_available(state)?;
    Ok(lock)
}

pub(crate) fn open_lock(path: &Path) -> Result<File> {
    Ok(OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?)
}

pub(crate) fn new_receipt(request: &ExecutionRequest) -> ExecutionReceipt {
    ExecutionReceipt {
        execution_id: request.execution_id.clone(),
        run_id: request.run_id.clone(),
        tool_call_id: request.tool_call_id.clone(),
        ..ExecutionReceipt::default()
    }
}

pub(crate) fn now() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .expect("UTC timestamp is representable")
}

pub(crate) enum ProcessMode<'a> {
    Local,
    Container(&'a crate::BackendConfig),
    Preparation { scratch: &'a Path, pooled: bool },
}

pub(crate) fn supervise(
    request: &ExecutionRequest,
    workspace: &Workspace,
    cwd: &Path,
    directory: &Path,
    receipt: &mut ExecutionReceipt,
    mode: ProcessMode<'_>,
    owner: Option<&crate::process_owner::ProcessOwner>,
) -> Result<()> {
    let cancel = directory.join("cancel");
    let launch_directory = directory;
    let (container, directory, pooled) = match mode {
        ProcessMode::Local => (None, directory, receipt.resources.is_some()),
        ProcessMode::Container(backend) => (Some(backend), directory, false),
        ProcessMode::Preparation { scratch, pooled } => (None, scratch, pooled),
    };
    // Container create/environment preparation can finish after Pause arrived.
    // Its attach/start command must still wait before launching native work.
    crate::job_control::await_admission(directory, receipt)?;
    if cancel.exists() {
        return crate::job_control::cancel_before_start(directory, receipt);
    }
    let root = workspace.root();
    let mut request = if container.is_none() { crate::write_scope::prepare_request(workspace, request)? } else { request.clone() };
    let scoped = workspace.with_write_scope(request.write_scope.as_ref())?;
    let argv = if container.is_none() { scoped.scoped_argv_with_env(&request.command, &mut request.env, false)? } else { request.command.clone() };
    let streaming = storage::read_json::<ExecutionIo>(&directory.join("io.json"))? == ExecutionIo::Stdio;
    let mut command = Command::new(&argv[0]);
    command
        .args(&argv[1..])
        .current_dir(cwd)
        .stdin(if streaming { Stdio::inherit() } else { Stdio::null() })
        .stdout(if streaming { Stdio::inherit() } else { Stdio::piped() })
        .stderr(if streaming { Stdio::inherit() } else { Stdio::piped() });
    // Host API credentials do not become ambient child environment. Scientific
    // environments can pass their exact PATH/library settings in request.env.
    command.env_clear();
    command.envs(base_environment(root)).envs(&request.env);
    crate::backends::apply_limits(&mut command, &request.limits)?;
    let mut resource_launch =
        crate::resources::native::LocalLaunch::begin(launch_directory, pooled, owner)?;
    let input = request.stdin.as_ref().filter(|_| !streaming);
    let mut process = if input.is_some() {
        platform::ChildProcess::spawn_with_input(&mut command)?
    } else {
        platform::ChildProcess::spawn(&mut command)?
    };
    let input = input.map(|input| {
        crate::process_input::InputWriter::start(process.take_stdin()?, input.as_bytes().to_vec(), false)
            .map_err(ExecutionError::from)
    }).transpose()?;
    resource_launch.spawned(Some(process.id()))?;
    receipt.pid = container.is_none().then(|| process.id());
    receipt.started_at = Some(now());
    receipt.status = ExecutionStatus::Running;
    storage::write_json(&directory.join("receipt.json"), receipt)?;
    let mut capture = if streaming {
        None
    } else {
        Some((
            Capture::new(process.take_stdout()?, directory.join("stdout"), request.max_output_bytes)?,
            Capture::new(process.take_stderr()?, directory.join("stderr"), request.max_output_bytes)?,
        ))
    };
    let started = Instant::now();
    let mut timeout = request.timeout_ms.map(Duration::from_millis);
    let mut stopping: Option<(ExecutionStatus, Instant)> = None;
    let mut suspension = crate::job_control::Suspension::default();
    let mut killed = false;
    loop {
        let output_progress = match &mut capture {
            Some((stdout, stderr)) => stdout.drain()? | stderr.drain()?,
            None => false,
        };
        if process.exited()? {
            break;
        }
        if container.is_none() {
            suspension.update(directory, receipt, |pause| {
                match owner {
                    Some(owner) => owner.suspend(pause, |paused| process.suspend(paused)),
                    None => process.suspend(pause),
                }
            }, stopping.is_some() || cancel.exists())?;
        } else if let Some(backend) = container {
            let current = receipt.clone();
            suspension.update(directory, receipt, |pause| crate::backends::container::suspend(backend, &current, pause), stopping.is_some() || cancel.exists())?;
        }
        if stopping.is_none() {
            let cause = if cancel.exists() {
                Some(ExecutionStatus::Cancelled)
            } else if crate::runtime_limit::expired(directory, suspension.running_elapsed(started.elapsed()), &mut timeout)? {
                Some(ExecutionStatus::TimedOut)
            } else {
                None
            };
            if let Some(cause) = cause {
                if let Some(backend) = container {
                    crate::backends::container::stop(backend, receipt)?;
                }
                process.terminate(false)?;
                stopping = Some((cause, Instant::now()));
            }
        }
        if !killed
            && stopping
                .as_ref()
                .is_some_and(|(_, since)| since.elapsed() >= TERMINATION_GRACE)
        {
            process.terminate(true)?;
            killed = true;
        }
        if !output_progress {
            thread::sleep(POLL);
        }
    }
    // The backend still holds the original process identity (an unreaped POSIX
    // leader or Windows handles). Lingering descendants end with the command.
    process.terminate(true)?;
    let status = process.wait()?;
    resource_launch.finish()?;
    let input_error = input.and_then(|writer| writer.finish().err()).filter(|error| {
        // A command may intentionally stop reading before consuming its whole
        // input. Exit status, cancellation and timeout still decide its result.
        !matches!(error.kind(), std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::Interrupted)
    });
    if let Some((mut stdout, mut stderr)) = capture {
        let drain_started = Instant::now();
        while !(stdout.eof && stderr.eof) && drain_started.elapsed() < TERMINATION_GRACE {
            let output_progress = stdout.drain()? | stderr.drain()?;
            if !output_progress && !(stdout.eof && stderr.eof) {
                thread::sleep(POLL);
            }
        }
        receipt.stdout_truncated = stdout.total > stdout.retained || !stdout.eof;
        receipt.stderr_truncated = stderr.total > stderr.retained || !stderr.eof;
        receipt.stdout = Some(stdout.finish(&request.execution_id, OutputStream::Stdout)?);
        receipt.stderr = Some(stderr.finish(&request.execution_id, OutputStream::Stderr)?);
    }
    receipt.exit_code = status.code();
    receipt.status = stopping
        .map(|(cause, _)| cause)
        .unwrap_or(if status.success() {
            ExecutionStatus::Completed
        } else {
            ExecutionStatus::Failed
        });
    if !status.success() {
        receipt.error = Some(status.to_string());
    } else if let Some(error) = input_error {
        if receipt.status == ExecutionStatus::Completed {
            receipt.status = ExecutionStatus::Failed;
        }
        receipt.error = Some(format!("process input failed: {error}"));
    }
    receipt.completed_at = Some(now());
    if container.is_none() {
        storage::write_json(&directory.join("receipt.json"), receipt)
    } else {
        Ok(())
    }
}

pub(crate) fn base_environment(root: &Path) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    let mut environment = Vec::new();
    if let Some(path) = execution_path(None) {
        environment.push(("PATH".into(), path));
    }
    for name in ["LANG", "LC_ALL", "TZ"] {
        if let Some(value) = std::env::var_os(name) {
            environment.push((name.into(), value));
        }
    }
    #[cfg(windows)]
    {
        // Native applications and Python libraries locate installed settings
        // through these OS directories. Explicit task scopes can override them.
        for name in ["SystemRoot", "ProgramData", "APPDATA", "LOCALAPPDATA", "WINDIR", "COMSPEC", "PATHEXT", "TEMP", "TMP"] {
            if let Some(value) = std::env::var_os(name) {
                environment.push((name.into(), value));
            }
        }
        environment.push(("PYTHONUTF8".into(), "1".into()));
        environment.push(("PYTHONIOENCODING".into(), "utf-8".into()));
        environment.push((
            "USERPROFILE".into(),
            platform::command_path(root).into_os_string(),
        ));
    }
    environment.push((
        "HOME".into(),
        platform::command_path(root).into_os_string(),
    ));
    environment
}

pub(crate) fn execution_path(research_python: Option<&Path>) -> Option<std::ffi::OsString> {
    let inherited = std::env::var_os("PATH");
    #[cfg(not(windows))]
    {
        let _ = research_python;
        inherited
    }
    #[cfg(windows)]
    {
        let mut paths: Vec<_> = inherited
            .as_ref()
            .map(|path| std::env::split_paths(path).collect())
            .unwrap_or_default();
        let configured = std::env::var_os("AROS_RESEARCH_PYTHON").map(PathBuf::from);
        if let Some(python) = research_python
            .or(configured.as_deref())
            .filter(|path| path.is_file())
        {
            if let Some(bin) = python.parent() {
                let bin = platform::command_path(bin);
                paths.retain(|path| path != &bin);
                paths.insert(0, bin);
            }
        }
        // Git for Windows can be installed without exporting Bash on PATH.
        // Add only existing Git entrypoints, after the caller's own commands.
        let mut git = Vec::new();
        for bin in &paths {
            if bin.join("git.exe").is_file() {
                if let Some(root) = bin.parent() {
                    git.push(root.join("bin"));
                }
            }
        }
        for name in ["ProgramFiles", "ProgramW6432", "ProgramFiles(x86)"] {
            if let Some(root) = std::env::var_os(name) {
                git.push(PathBuf::from(root).join("Git/bin"));
            }
        }
        if let Some(root) = std::env::var_os("LOCALAPPDATA") {
            git.push(PathBuf::from(root).join("Programs/Git/bin"));
        }
        for bin in git {
            if bin.join("bash.exe").is_file() && !paths.contains(&bin) {
                paths.push(bin);
            }
        }
        std::env::join_paths(paths).ok().or(inherited)
    }
}

pub(crate) fn same_request(stored: &ExecutionRequest, request: &ExecutionRequest) -> bool {
    // Reattaching without a retention preference preserves the accepted
    // policy, including jobs created before the complete-output default.
    let mut request = request.clone();
    if request.max_output_bytes.is_none() {
        request.max_output_bytes = stored.max_output_bytes;
    }
    stored == &request
}

struct Capture<R> {
    source: R,
    output: File,
    digest: Sha256,
    limit: Option<u64>,
    retained: u64,
    total: u64,
    eof: bool,
}

impl<R: Read> Capture<R> {
    fn new(source: R, path: PathBuf, limit: Option<u64>) -> Result<Self> {
        Ok(Self {
            source,
            output: File::create(path)?,
            digest: Sha256::new(),
            limit,
            retained: 0,
            total: 0,
            eof: false,
        })
    }

    fn drain(&mut self) -> Result<bool> {
        let mut buffer = [0u8; 16 * 1024];
        let mut progress = false;
        // Limit work per observation so a chatty process cannot starve timeout
        // and cancellation handling. Progress immediately schedules another
        // observation instead of throttling sustained output with a fixed sleep.
        // Excess bytes are drained, not buffered.
        for _ in 0..16 {
            match self.source.read(&mut buffer) {
                Ok(0) => {
                    self.eof = true;
                    break;
                }
                Ok(length) => {
                    progress = true;
                    self.total = self.total.saturating_add(length as u64);
                    let keep = self.limit.map_or(length, |limit|
                        limit.saturating_sub(self.retained).min(length as u64) as usize);
                    self.output.write_all(&buffer[..keep])?;
                    self.digest.update(&buffer[..keep]);
                    self.retained += keep as u64;
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error.into()),
            }
        }
        Ok(progress)
    }

    fn finish(self, id: &str, stream: OutputStream) -> Result<AssetRef> {
        self.output.sync_all()?;
        Ok(AssetRef {
            asset_id: format!("execution:{id}:{}", stream.as_str()),
            uri: format!("execution://{id}/{}", stream.as_str()),
            media_type: "application/octet-stream".into(),
            sha256: Some(format!("{:x}", self.digest.finalize())),
            size_bytes: Some(self.retained),
        })
    }
}
