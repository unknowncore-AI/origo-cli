use crate::process::{now, ExecutionIo, Reservation, ReservedExecution};
use crate::terminal_log::{CapturedOutput, OutputLog};
use crate::terminal_queue as queue;
#[cfg(unix)]
use crate::platform::signal_group;
use crate::{
    storage, ExecutionError, LocalExecutor, Result, TerminalAttachment, TerminalInputReceipt,
    TerminalInputRequest, TerminalRequest, TerminalSize,
};
use aros_protocol::{
    AssetRef, ExecutionLimits, ExecutionReceipt, ExecutionRequest, ExecutionStatus,
};
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const POLL: Duration = Duration::from_millis(10);
const GRACE: Duration = Duration::from_millis(200);
const MAX_INPUT: usize = 64 * 1024;

pub(crate) fn requires_admission(executor: &LocalExecutor, request: &ExecutionRequest) -> bool {
    executor.uses_user_environment() || has_resource_request(request)
}

pub(crate) fn has_resource_request(request: &ExecutionRequest) -> bool {
    request.resources.is_some() || request.limits != ExecutionLimits::default()
}

#[derive(Serialize, Deserialize)]
struct InputRecord {
    sha256: String,
    receipt: Option<TerminalInputReceipt>,
}

struct TerminalControl {
    master: Mutex<Option<Box<dyn MasterPty + Send>>>,
    writer: Mutex<Option<Box<dyn Write + Send>>>,
    accepting: AtomicBool,
    closing: AtomicBool,
    stop_reader: AtomicBool,
    output_error: Mutex<Option<String>>,
}

impl TerminalControl {
    fn close(&self) {
        self.closing.store(true, Ordering::Release);
        self.accepting.store(false, Ordering::Release);
        // On Windows ClosePseudoConsole can wait for its output to drain. The
        // reader stays alive, independently of the master and writer mutexes.
        let master = self.master.lock().unwrap().take();
        drop(master);
        self.writer.lock().unwrap().take();
        self.stop_reader.store(true, Ordering::Release);
    }

    fn writable(&self) -> bool {
        self.accepting.load(Ordering::Acquire) && !self.closing.load(Ordering::Acquire)
    }
}

impl LocalExecutor {
    /// Create an interactive execution. Reusing its identity never starts a
    /// second terminal, and pipe/terminal requests cannot replace one another.
    pub fn create_terminal(&self, request: TerminalRequest) -> Result<ExecutionReceipt> {
        self.prepare_terminal(request)?.launch()
    }

    pub fn prepare_terminal(&self, request: TerminalRequest) -> Result<crate::PreparedExecution> {
        validate_size(&request.size)?;
        if request.execution.stdin.is_some() {
            return Err(crate::backends::invalid("terminal input uses TerminalInputRequest after terminal creation; ExecutionRequest.stdin is for pipe processes"));
        }
        // Reopening an accepted execution uses its pinned backend/environment,
        // even if today's catalog no longer offers that route.
        if self
            .execution_dir(&request.execution.execution_id)?
            .join("request.json")
            .exists()
        {
            return match self.reserve(
                &request.execution,
                ExecutionIo::Terminal {
                    size: request.size.clone(),
                },
            )? {
                Reservation::Existing(receipt) => Ok(crate::PreparedExecution::existing(receipt)),
                Reservation::New(_) => {
                    unreachable!("registered execution is never removed during observation")
                }
            };
        }
        let backend = self.selected_backend(&request.execution)?;
        if !matches!(backend, crate::BackendConfig::Ssh { .. }) {
            if matches!(backend, crate::BackendConfig::Container { .. })
                && (request.size.pixel_width != 0 || request.size.pixel_height != 0)
            {
                return Err(ExecutionError::Unsupported(
                    "container daemon exposes character dimensions, not pixel dimensions",
                ));
            }
            return self.prepare_detached(
                request.execution,
                ExecutionIo::Terminal { size: request.size },
            );
        }
        let reserved = match self.reserve(
            &request.execution,
            ExecutionIo::Terminal {
                size: request.size.clone(),
            },
        )? {
            Reservation::Existing(receipt) => {
                return Ok(crate::PreparedExecution::existing(receipt));
            }
            Reservation::New(reserved) => reserved,
        };
        let executor = self.clone();
        Ok(crate::PreparedExecution::new(
            reserved.directory.clone(),
            reserved.receipt.clone(),
            move || executor.launch_remote_terminal(request, reserved),
        ))
    }

    fn launch_remote_terminal(
        &self,
        request: TerminalRequest,
        reserved: ReservedExecution,
    ) -> Result<ExecutionReceipt> {
        let ReservedExecution { directory, cwd, owner, receipt } = reserved;
        let executor = self.clone();
        let backend = self.stored_backend(&directory)?;
        let directory_copy = directory.clone();
        let mut receipt_copy = receipt.clone();
        let spawn = thread::Builder::new()
            .name(format!("pty-{}", request.execution.execution_id))
            .spawn(move || {
                let _owner = owner;
                let result = executor.terminal_dispatch(
                    &backend,
                    &request,
                    &cwd,
                    &directory_copy,
                    &mut receipt_copy,
                );
                if let Err(error) = result {
                    receipt_copy.status = if receipt_copy.backend_execution_id.is_some() {
                        ExecutionStatus::Unknown
                    } else {
                        ExecutionStatus::Failed
                    };
                    receipt_copy.error = Some(error.to_string());
                    receipt_copy.completed_at = receipt_copy.status.is_terminal().then(now);
                    let _ =
                        storage::write_json(&directory_copy.join("receipt.json"), &receipt_copy);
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

    pub(crate) fn terminal_dispatch(
        &self,
        backend: &crate::BackendConfig,
        request: &TerminalRequest,
        cwd: &Path,
        directory: &Path,
        receipt: &mut ExecutionReceipt,
    ) -> Result<()> {
        let mut selected_request = request.clone();
        selected_request.execution = self.options.policy.apply(&request.execution, backend);
        let request = &selected_request;
        if directory.join("cancel").exists() {
            receipt.status = ExecutionStatus::Cancelled;
            receipt.completed_at = Some(now());
            return storage::write_json(&directory.join("receipt.json"), receipt);
        }
        if matches!(backend, crate::BackendConfig::Ssh { .. }) {
            return crate::backends::ssh::start_terminal(backend, request, directory, receipt);
        }
        let capacity = if requires_admission(self, &request.execution) {
            let Some(capacity) = self.admit(backend, &request.execution, directory, receipt)?
            else {
                return Ok(());
            };
            Some(capacity)
        } else {
            None
        };
        let (backend, mut execution) =
            self.activate_environment(backend, &request.execution, cwd, directory, receipt)?;
        self.apply_resource_environment(&backend, &mut execution, receipt);
        let selected = TerminalRequest {
            execution,
            size: request.size.clone(),
        };
        match backend {
            crate::BackendConfig::Container { .. } => crate::backends::container_terminal::run(
                self,
                &backend,
                &selected,
                cwd,
                directory,
                receipt,
                capacity.as_ref().map(|capacity| capacity.slot),
            ),
            _ => supervise(&selected, &self.workspace, cwd, directory, receipt, self.process_owner.as_deref()),
        }
    }

    /// Observe a byte page without owning the terminal lifetime. Reopening this
    /// host's executor can reattach. Local, SSH and container terminal owners
    /// survive Host process exit; their original command receipts remain durable.
    pub fn attach_terminal(
        &self,
        id: &str,
        cursor: u64,
        max_bytes: usize,
    ) -> Result<TerminalAttachment> {
        let (directory, initial_size) = self.terminal_directory(id)?;
        let backend = self.stored_backend(&directory)?;
        if matches!(backend, crate::BackendConfig::Ssh { .. }) {
            if self.receipt_snapshot(id)?.is_some_and(|receipt| receipt.backend_execution_id.is_none()) {
                // A paused pre-dispatch terminal has no remote output owner.
                // Use the ordinary empty queued view without waiting for Resume
                // to release the launch lock or inventing a remote registration.
                return queue::attach(self, &directory, id, cursor, max_bytes, initial_size);
            }
            // Serialize the projection with receipt/cancel and initial registration.
            let owner = crate::process::open_lock(&directory.join("owner.lock"))?;
            fs2::FileExt::lock_exclusive(&owner)?;
            return crate::backends::ssh::attach_terminal(
                &backend, &directory, id, cursor, max_bytes,
            );
        }
        queue::attach(self, &directory, id, cursor, max_bytes, initial_size)
    }

    /// Input is identified independently of transport reconnects. A durable
    /// pending record is never retried automatically after an uncertain write.
    /// Receipts record bytes accepted by the backend input transport, not bytes
    /// consumed by a shell (container input passes through its native attach).
    pub fn write_terminal(
        &self,
        id: &str,
        request: TerminalInputRequest,
    ) -> Result<TerminalInputReceipt> {
        self.submit_terminal_input(id, request)?.wait()
    }

    /// Submit input once. Local/container receipts can be observed separately
    /// while the native terminal waits for stdin; SSH retains its transport call.
    pub fn submit_terminal_input(
        &self,
        id: &str,
        request: TerminalInputRequest,
    ) -> Result<queue::TerminalCommandWait<TerminalInputReceipt>> {
        let (directory, _) = self.terminal_directory(id)?;
        self.execution_dir(&request.input_id)?; // same portable ID alphabet
        if request.data.len() > MAX_INPUT {
            return Err(invalid("terminal input exceeds 65536 bytes"));
        }
        let backend = self.stored_backend(&directory)?;
        if matches!(backend, crate::BackendConfig::Ssh { .. }) {
            return crate::backends::ssh::write_terminal(&backend, &directory, id, &request)
                .map(queue::TerminalCommandWait::completed);
        }
        // Older releases stored completed local input receipts here. Their
        // bytes retain the same identity after moving the owner out of Host.
        let old_path = directory
            .join("terminal-input")
            .join(format!("{}.json", request.input_id));
        if let Some(receipt) = existing_input(&old_path, &storage::sha256(&request.data))? {
            return Ok(queue::TerminalCommandWait::completed(receipt));
        }
        queue::submit(&directory, id, Some(request), None)
    }

    pub fn resize_terminal(&self, id: &str, size: TerminalSize) -> Result<TerminalSize> {
        self.submit_terminal_resize(id, size)?.wait()
    }

    pub fn submit_terminal_resize(
        &self,
        id: &str,
        size: TerminalSize,
    ) -> Result<queue::TerminalCommandWait<TerminalSize>> {
        validate_size(&size)?;
        let (directory, _) = self.terminal_directory(id)?;
        let backend = self.stored_backend(&directory)?;
        if matches!(backend, crate::BackendConfig::Ssh { .. }) {
            return crate::backends::ssh::resize_terminal(&backend, &directory, id, &size)
                .map(queue::TerminalCommandWait::completed);
        }
        if matches!(backend, crate::BackendConfig::Container { .. }) {
            return crate::backends::container_terminal::resize(&directory, id, size);
        }
        queue::submit(&directory, id, None, Some(size))
    }

    /// Request terminal cancellation. Transport disconnection does not call it.
    pub fn close_terminal(&self, id: &str) -> Result<ExecutionReceipt> {
        self.terminal_directory(id)?;
        self.cancel(id)
    }

    /// Accept an explicit terminal close without waiting for remote control IO.
    /// The terminal's existing execution owner delivers the durable cancellation.
    pub fn request_close_terminal(&self, id: &str) -> Result<ExecutionReceipt> {
        self.terminal_directory(id)?;
        self.request_cancel(id)
    }

    fn terminal_directory(&self, id: &str) -> Result<(PathBuf, TerminalSize)> {
        let directory = self.execution_dir(id)?;
        if !directory.join("request.json").is_file() {
            return Err(ExecutionError::NotFound(id.into()));
        }
        match self.execution_io(&directory)? {
            ExecutionIo::Terminal { size } => Ok((directory, size)),
            ExecutionIo::Pipes | ExecutionIo::Background | ExecutionIo::Stdio => {
                Err(invalid("execution does not own an interactive terminal"))
            }
        }
    }
}

fn existing_input(path: &Path, digest: &str) -> Result<Option<TerminalInputReceipt>> {
    let record: InputRecord = match storage::read_json(path) {
        Ok(record) => record,
        Err(ExecutionError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(None)
        }
        Err(error) => return Err(error),
    };
    if record.sha256 != digest {
        return Err(invalid("input ID already has different content"));
    }
    match record.receipt {
        Some(receipt) => Ok(Some(receipt)),
        None => Err(
            io::Error::other("input may have been written; pending input is not replayed").into(),
        ),
    }
}

fn supervise(
    request: &TerminalRequest,
    workspace: &crate::Workspace,
    cwd: &Path,
    directory: &Path,
    receipt: &mut ExecutionReceipt,
    owner: Option<&crate::process_owner::ProcessOwner>,
) -> Result<()> {
    let control_owner = crate::process::open_lock(&directory.join("terminal-owner.lock"))?;
    fs2::FileExt::lock_exclusive(&control_owner)?;
    queue::initialize(directory, &request.size)?;
    let log = OutputLog::create(directory, request.execution.max_output_bytes)?;
    // Preserve the legacy input location for old completed receipt reads.
    fs::create_dir_all(directory.join("terminal-input"))?;
    crate::job_control::await_admission(directory, receipt)?;
    if directory.join("cancel").exists() {
        receipt.status = ExecutionStatus::Cancelled;
        receipt.completed_at = Some(now());
        return storage::write_json(&directory.join("receipt.json"), receipt);
    }
    let pair = portable_pty::native_pty_system()
        .openpty(pty_size(&request.size))
        .map_err(pty_error)?;
    #[cfg(unix)]
    if let Some(fd) = pair.master.as_raw_fd() {
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            return Err(io::Error::last_os_error().into());
        }
    }
    let reader = pair.master.try_clone_reader().map_err(pty_error)?;
    let readiness = crate::terminal_readiness::Readiness::new(pair.master.as_ref())?;
    let writer = terminal_writer(pair.master.as_ref())?;
    let root = workspace.root();
    let mut execution = crate::write_scope::prepare_request(workspace, &request.execution)?;
    let argv = workspace.with_write_scope(execution.write_scope.as_ref())?.scoped_argv_with_env(&execution.command, &mut execution.env, true)?;
    let mut command = CommandBuilder::new(crate::platform::command_path(Path::new(&argv[0])));
    command.args(&argv[1..]);
    command.cwd(crate::platform::command_path(cwd));
    command.env_clear();
    for (name, value) in crate::process::base_environment(root) {
        command.env(name, value);
    }
    command.env("TERM", "xterm-256color");
    for (name, value) in &execution.env {
        command.env(name, value);
    }
    let mut resource_launch =
        crate::resources::native::LocalLaunch::begin(directory, receipt.resources.is_some(), owner)?;
    #[cfg(windows)]
    let native_job = crate::platform::windows_pause::TerminalJob::new()?;
    #[cfg(windows)]
    native_job.wrap(&mut command)?;
    #[allow(unused_mut)]
    let mut child = pair.slave.spawn_command(command).map_err(pty_error)?;
    #[cfg(windows)]
    {
        let admitted = child.as_raw_handle()
            .ok_or_else(|| io::Error::other("terminal child has no process handle").into())
            .and_then(|handle| native_job.admit(handle));
        if let Err(error) = admitted {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error);
        }
    }
    drop(pair.slave);
    let control = Arc::new(TerminalControl {
        master: Mutex::new(Some(pair.master)),
        writer: Mutex::new(Some(writer)),
        accepting: AtomicBool::new(cfg!(unix)),
        closing: AtomicBool::new(false),
        stop_reader: AtomicBool::new(false),
        output_error: Mutex::new(None),
    });
    let mut process = TerminalProcess {
        child,
        control: control.clone(),
        reaped: false,
        #[cfg(windows)]
        cached_exit: None,
        #[cfg(windows)]
        native_job,
    };
    resource_launch.spawned(process.child.process_id())?;
    let read_control = control.clone();
    let read_log = log.clone();
    let limit = request.execution.max_output_bytes;
    let reader = thread::Builder::new()
        .name(format!("pty-output-{}", request.execution.execution_id))
        .spawn(move || capture(reader, readiness, read_control, read_log, limit))?;
    let mut reader = Some(reader);
    let mut captured = None;
    receipt.pid = process.child.process_id();
    receipt.started_at = Some(now());
    receipt.status = ExecutionStatus::Running;
    storage::write_json(&directory.join("receipt.json"), receipt)?;
    let input_control = control.clone();
    let input_directory = directory.to_owned();
    let commands = thread::Builder::new()
        .name(format!("pty-input-{}", request.execution.execution_id))
        .spawn(move || consume_commands(&input_directory, input_control))?;
    let mut commands = Some(commands);
    let started = Instant::now();
    let timeout = request.execution.timeout_ms.map(Duration::from_millis);
    let mut stopping: Option<(ExecutionStatus, Instant)> = None;
    let mut suspension = crate::job_control::Suspension::default();
    let mut killed = false;
    while !process.exited()? {
        suspension.update(directory, receipt, |pause| {
            match owner {
                Some(owner) => owner.suspend(pause, |paused| process.suspend(paused)),
                None => process.suspend(pause),
            }
        }, stopping.is_some() || directory.join("cancel").exists())?;
        if commands
            .as_ref()
            .is_some_and(|commands| commands.is_finished())
        {
            commands
                .take()
                .unwrap()
                .join()
                .map_err(|_| io::Error::other("terminal input owner panicked"))??;
        }
        if let Some(error) = control.output_error.lock().unwrap().take() {
            return Err(io::Error::other(error).into());
        }
        if reader.as_ref().is_some_and(|reader| reader.is_finished()) {
            captured = Some(
                reader
                    .take()
                    .unwrap()
                    .join()
                    .map_err(|_| io::Error::other("terminal output reader panicked"))??,
            );
        }
        if stopping.is_none() {
            let cause = if directory.join("cancel").exists() {
                Some(ExecutionStatus::Cancelled)
            } else if timeout.is_some_and(|limit| suspension.running_elapsed(started.elapsed()) >= limit) {
                Some(ExecutionStatus::TimedOut)
            } else {
                None
            };
            if let Some(cause) = cause {
                control.closing.store(true, Ordering::Release);
                control.accepting.store(false, Ordering::Release);
                process.terminate(false)?;
                stopping = Some((cause, Instant::now()));
            }
        }
        if !killed
            && stopping
                .as_ref()
                .is_some_and(|(_, since)| since.elapsed() >= GRACE)
        {
            process.terminate(true)?;
            killed = true;
        }
        thread::sleep(POLL);
    }
    process.terminate(true).map_err(|error| {
        io::Error::other(format!("terminal process-group cleanup after exit: {error}"))
    })?;
    let status = process.child.wait()?;
    process.reaped = true;
    resource_launch.finish()?;
    control.close();
    if let Some(commands) = commands {
        commands
            .join()
            .map_err(|_| io::Error::other("terminal input owner panicked"))??;
    }
    if let Some(reader) = reader {
        captured = Some(
            reader
                .join()
                .map_err(|_| io::Error::other("terminal output reader panicked"))??,
        );
    }
    if let Some(error) = control.output_error.lock().unwrap().take() {
        return Err(io::Error::other(error).into());
    }
    let (size, truncated) = log.snapshot(&directory.join("stdout"))?;
    let captured = captured.expect("terminal output owner was joined");
    receipt.stdout = Some(AssetRef {
        asset_id: format!("execution:{}:stdout", request.execution.execution_id),
        uri: format!("execution://{}/stdout", request.execution.execution_id),
        media_type: "application/octet-stream".into(),
        sha256: Some(match captured.sha256 {
            Some(digest) => digest,
            None => storage::file_sha256(&directory.join("stdout"))?,
        }),
        size_bytes: Some(size),
    });
    receipt.stderr = None; // A terminal intentionally merges both output streams.
    receipt.stdout_truncated = truncated || !captured.eof;
    receipt.exit_code = if status.signal().is_some() {
        None
    } else {
        Some(status.exit_code() as i32)
    };
    receipt.status = stopping
        .map(|(cause, _)| cause)
        .unwrap_or(if status.success() {
            ExecutionStatus::Completed
        } else {
            ExecutionStatus::Failed
        });
    if !status.success() {
        receipt.error = Some(status.to_string());
    }
    receipt.completed_at = Some(now());
    storage::write_json(&directory.join("receipt.json"), receipt)
}

/// Input runs independently of output and lifecycle observation: a full native
/// input pipe must not prevent cancellation or draining the terminal output.
fn consume_commands(directory: &Path, control: Arc<TerminalControl>) -> Result<()> {
    let mut accepting = false;
    let mut writer = TerminalWriter(control.clone());
    loop {
        let closed = control.closing.load(Ordering::Acquire);
        let current = control.writable();
        if accepting != current {
            queue::accepting(directory, current)?;
            accepting = current;
        }
        let worked = queue::consume(directory, &mut writer, closed, |size| {
            let master = control.master.lock().unwrap();
            if !control.writable() {
                return Err(disconnected());
            }
            master
                .as_ref()
                .ok_or_else(disconnected)?
                .resize(pty_size(size))
                .map_err(pty_error)
        })?;
        if closed && !worked {
            return Ok(());
        }
        thread::sleep(POLL);
    }
}

struct TerminalWriter(Arc<TerminalControl>);

impl Write for TerminalWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        loop {
            if !self.0.writable() {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "terminal input is closed",
                ));
            }
            let result = {
                let mut writer = self.0.writer.lock().unwrap();
                writer.as_mut().ok_or_else(|| {
                    io::Error::new(io::ErrorKind::BrokenPipe, "terminal input is closed")
                })?.write(bytes)
            };
            match result {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    // Full native input buffers are backpressure, not a failed
                    // command. Lifecycle/cancellation is observed independently
                    // and closes this writer; no termination-grace deadline
                    // truncates an otherwise valid input request.
                    thread::sleep(POLL);
                }
                result => return result,
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn capture(
    mut reader: Box<dyn Read + Send>,
    readiness: crate::terminal_readiness::Readiness,
    control: Arc<TerminalControl>,
    log: OutputLog,
    limit: Option<u64>,
) -> Result<CapturedOutput> {
    let mut buffer = [0; 16 * 1024];
    let mut stopping = None;
    let mut saving = true;
    let mut pending = Vec::with_capacity(256 * 1024);
    let mut digest = limit.is_none().then(Sha256::new);
    let mut flush = |pending: &mut Vec<u8>, saving: &mut bool| {
        if *saving && !pending.is_empty() {
            if let Err(error) = log.append(pending, limit) {
                *control.output_error.lock().unwrap() = Some(error.to_string());
                *saving = false;
                // Continue draining during teardown, including ClosePseudoConsole.
            } else if let Some(digest) = &mut digest {
                digest.update(&*pending);
            }
        }
        pending.clear();
    };
    #[cfg(windows)]
    let mut startup_cursor = StartupCursor::default();
    let result = (|| {
        loop {
            if control.stop_reader.load(Ordering::Acquire) {
                let since = stopping.get_or_insert_with(Instant::now);
                if since.elapsed() >= GRACE {
                    return Ok(false);
                }
            }
            match reader.read(&mut buffer) {
                Ok(0) => return Ok(true),
                Ok(length) => {
                    #[cfg(windows)]
                    let bytes = {
                        let (bytes, respond) = startup_cursor.feed(&buffer[..length]);
                        if respond {
                            // portable-pty requests inherited cursor state. There
                            // may be no attached UI yet: this is a new empty screen.
                            let result = control
                                .writer
                                .lock()
                                .unwrap()
                                .as_mut()
                                .ok_or_else(|| {
                                    io::Error::new(
                                        io::ErrorKind::BrokenPipe,
                                        "terminal input closed",
                                    )
                                })
                                .and_then(|writer| writer.write_all(b"\x1b[1;1R"));
                            if let Err(error) = result {
                                *control.output_error.lock().unwrap() = Some(error.to_string());
                            } else {
                                control.accepting.store(true, Ordering::Release);
                            }
                        }
                        bytes
                    };
                    #[cfg(unix)]
                    let bytes = &buffer[..length];
                    if saving && !bytes.is_empty() {
                        pending.extend_from_slice(&bytes);
                        // Nonblocking PTYs combine the currently available burst.
                        // ConPTY's blocking reader publishes each read immediately.
                        if cfg!(windows) || pending.len() >= 256 * 1024 {
                            flush(&mut pending, &mut saving);
                        }
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => (),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    flush(&mut pending, &mut saving);
                    if stopping.is_some() {
                        return Ok(false);
                    }
                    readiness.wait(GRACE)?;
                }
                #[cfg(windows)]
                Err(error) if error.kind() == io::ErrorKind::BrokenPipe => return Ok(true),
                Err(error) => return Err(error.into()),
            }
        }
    })();
    flush(&mut pending, &mut saving);
    result.map(|eof| CapturedOutput {
        eof,
        sha256: digest.map(|digest| format!("{:x}", digest.finalize())),
    })
}

struct TerminalProcess {
    child: Box<dyn Child + Send + Sync>,
    control: Arc<TerminalControl>,
    reaped: bool,
    #[cfg(windows)]
    cached_exit: Option<portable_pty::ExitStatus>,
    #[cfg(windows)]
    native_job: crate::platform::windows_pause::TerminalJob,
}

impl TerminalProcess {
    fn suspend(&self, _paused: bool) -> Result<bool> {
        #[cfg(unix)]
        {
            let pid = self.child.process_id().ok_or_else(|| io::Error::other("terminal child has no PID"))? as libc::pid_t;
            let signal = if _paused { libc::SIGSTOP } else { libc::SIGCONT };
            let master = self.control.master.lock().unwrap();
            if let Some(group) = master.as_ref().and_then(|master| master.process_group_leader()) {
                if group != pid && group > 0 && unsafe { libc::getsid(group) } == pid { signal_group(group, signal)?; }
            }
            signal_group(pid, signal)?;
            if _paused { crate::platform::process_stopped(pid as u32) } else { Ok(true) }
        }
        #[cfg(windows)]
        { self.native_job.suspend(_paused) }
    }
    fn exited(&mut self) -> Result<bool> {
        #[cfg(unix)]
        {
            crate::platform::process_exited(
                self.child
                    .process_id()
                    .ok_or_else(|| io::Error::other("terminal child has no PID"))?,
            )
        }
        #[cfg(windows)]
        {
            self.cached_exit = self.child.try_wait()?;
            Ok(self.cached_exit.is_some())
        }
    }

    fn terminate(&mut self, _force: bool) -> Result<()> {
        if self.reaped {
            return Ok(());
        }
        #[cfg(unix)]
        {
            let pid = self
                .child
                .process_id()
                .ok_or_else(|| io::Error::other("terminal child has no PID"))?
                as libc::pid_t;
            let signal = if _force { libc::SIGKILL } else { libc::SIGTERM };
            let master = self.control.master.lock().unwrap();
            if let Some(foreground) = master
                .as_ref()
                .and_then(|master| master.process_group_leader())
            {
                if foreground != pid && foreground > 0 && unsafe { libc::getsid(foreground) } == pid
                {
                    signal_group(foreground, signal)?;
                }
            }
            signal_group(pid, signal)
        }
        #[cfg(windows)]
        {
            // A completed leader may leave descendants holding the ConPTY.
            // End the retained tree before closing and draining its console.
            self.native_job.terminate()?;
            self.control.close();
            Ok(())
        }
    }
}

/// Consume only ConPTY's initial cursor-inheritance request, including when it
/// spans OS reads. Later application queries remain in the terminal byte stream.
#[cfg(any(windows, test))]
#[derive(Default)]
struct StartupCursor {
    pending: Vec<u8>,
    answered: bool,
}

#[cfg(any(windows, test))]
impl StartupCursor {
    fn feed(&mut self, bytes: &[u8]) -> (Vec<u8>, bool) {
        if self.answered {
            return (bytes.to_vec(), false);
        }
        let mut data = std::mem::take(&mut self.pending);
        data.extend_from_slice(bytes);
        let query = b"\x1b[6n";
        if let Some(position) = data.windows(query.len()).position(|window| window == query) {
            data.drain(position..position + query.len());
            self.answered = true;
            return (data, true);
        }
        let suffix = (1..query.len())
            .rev()
            .find(|&length| data.ends_with(&query[..length]))
            .unwrap_or(0);
        self.pending = data.split_off(data.len() - suffix);
        (data, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn terminal_group_cleanup_preserves_a_completed_exit_status() {
        // An ordinary PTY, without a filesystem sandbox, reproduces Darwin's
        // zombie-only process group after the child exits and before wait().
        let pair = portable_pty::native_pty_system()
            .openpty(PtySize {
                rows: 24,
                cols: 80,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let writer = terminal_writer(pair.master.as_ref()).unwrap();
        let mut command = CommandBuilder::new("/bin/sh");
        command.args(["-c", "exit 7"]);
        let child = pair.slave.spawn_command(command).unwrap();
        drop(pair.slave);
        let control = Arc::new(TerminalControl {
            master: Mutex::new(Some(pair.master)),
            writer: Mutex::new(Some(writer)),
            accepting: AtomicBool::new(false),
            closing: AtomicBool::new(false),
            stop_reader: AtomicBool::new(false),
            output_error: Mutex::new(None),
        });
        let mut process = TerminalProcess {
            child,
            control,
            reaped: false,
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        while !process.exited().unwrap() {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        process.terminate(true).unwrap();
        assert_eq!(process.child.wait().unwrap().exit_code(), 7);
        process.reaped = true;
    }

    #[test]
    fn conpty_startup_cursor_query_can_span_reads_without_consuming_later_queries() {
        let mut startup = StartupCursor::default();
        assert_eq!(startup.feed(b"screen\x1b["), (b"screen".to_vec(), false));
        assert_eq!(startup.feed(b"6"), (Vec::new(), false));
        assert_eq!(
            startup.feed(b"nready\x1b[6n"),
            (b"ready\x1b[6n".to_vec(), true)
        );
        assert_eq!(startup.feed(b"\x1b[6n"), (b"\x1b[6n".to_vec(), false));
    }
}

impl Drop for TerminalProcess {
    fn drop(&mut self) {
        if !self.reaped {
            let _ = self.terminate(true);
            let _ = self.child.wait();
        }
        self.control.close();
    }
}

fn validate_size(size: &TerminalSize) -> Result<()> {
    if size.rows == 0
        || size.cols == 0
        || size.rows > i16::MAX as u16
        || size.cols > i16::MAX as u16
    {
        return Err(invalid(
            "terminal rows and columns must be between 1 and 32767",
        ));
    }
    Ok(())
}

fn pty_size(size: &TerminalSize) -> PtySize {
    PtySize {
        rows: size.rows,
        cols: size.cols,
        pixel_width: size.pixel_width,
        pixel_height: size.pixel_height,
    }
}

#[cfg(unix)]
fn terminal_writer(master: &dyn MasterPty) -> Result<Box<dyn Write + Send>> {
    use std::os::fd::FromRawFd;
    // portable-pty's Unix writer injects newline + EOT in Drop. Our close is
    // process cancellation, and unrequested bytes must not enter the input
    // stream (or be echoed after the final process output).
    let fd = master
        .as_raw_fd()
        .ok_or_else(|| io::Error::other("native PTY has no descriptor"))?;
    let duplicate = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    if duplicate < 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(Box::new(unsafe { fs::File::from_raw_fd(duplicate) }))
}

#[cfg(windows)]
fn terminal_writer(master: &dyn MasterPty) -> Result<Box<dyn Write + Send>> {
    master.take_writer().map_err(pty_error)
}

fn pty_error(error: impl std::fmt::Display) -> ExecutionError {
    io::Error::other(error.to_string()).into()
}
fn invalid(message: &str) -> ExecutionError {
    io::Error::new(io::ErrorKind::InvalidInput, message).into()
}
fn disconnected() -> ExecutionError {
    io::Error::new(io::ErrorKind::NotConnected, "terminal input is closed").into()
}
