//! Docker's native interactive TTY, attached by the detached execution owner.
//! The local CLI is a byte transport; container inspect owns process status.
use super::{container, transport, BackendConfig};
use crate::terminal_queue as queue;
use crate::terminal_log::CapturedOutput;
use crate::{
    platform, process::now, storage, terminal_log::OutputLog, ExecutionError, LocalExecutor, Result,
};
use aros_protocol::{AssetRef, ExecutionReceipt, ExecutionStatus, TerminalRequest, TerminalSize};
use sha2::{Digest, Sha256};
use std::{
    io::{self, BufReader, Read, Write},
    path::Path,
    process::Stdio,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    thread,
    time::{Duration, Instant},
};

pub(crate) fn resize(
    dir: &Path,
    id: &str,
    size: TerminalSize,
) -> Result<queue::TerminalCommandWait<TerminalSize>> {
    if size.pixel_width != 0 || size.pixel_height != 0 {
        return Err(ExecutionError::Unsupported(
            "container daemon exposes character dimensions, not pixel dimensions",
        ));
    }
    queue::submit(dir, id, None, Some(size))
}

pub(crate) fn run(
    executor: &LocalExecutor,
    backend: &BackendConfig,
    request: &TerminalRequest,
    cwd: &Path,
    dir: &Path,
    receipt: &mut ExecutionReceipt,
    slot: Option<usize>,
) -> Result<()> {
    // Receipt observers also take owner.lock; they are not input owners. This
    // dedicated exclusive lease is held only by the original terminal worker.
    let control_owner = crate::process::open_lock(&dir.join("terminal-owner.lock"))?;
    fs2::FileExt::lock_exclusive(&control_owner)?;
    queue::initialize(dir, &request.size)?;
    let log = OutputLog::create(dir, request.execution.max_output_bytes)?;
    crate::job_control::await_admission(dir, receipt)?;
    if dir.join("cancel").exists() {
        receipt.status = ExecutionStatus::Cancelled;
        receipt.completed_at = Some(now());
        return storage::write_json(&dir.join("receipt.json"), receipt);
    }
    let mut execution = request.execution.clone();
    execution
        .env
        .entry("TERM".into())
        .or_insert_with(|| "xterm-256color".into());
    let native = container::create(
        executor,
        backend,
        &execution,
        cwd,
        dir,
        receipt,
        slot,
        Some(&request.size),
    )?;
    if dir.join("cancel").exists() {
        *receipt = container::cancel(backend, dir, receipt)?;
        return Ok(());
    }
    // Pipes leave control bytes and UTF-8 untouched. There is only one user
    // PTY: the daemon's TTY inside the exact pinned image.
    let mut command = container::command(backend);
    command
        .args(["system", "dial-stdio"])
        .env_clear()
        .envs(transport::environment())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = platform::ChildProcess::spawn_with_input(&mut command)?;
    let stop = Arc::new(AtomicBool::new(false));
    let mut input = InputPipe {
        pipe: child.take_stdin()?,
        stop: stop.clone(),
    };
    let mut output = BufReader::new(child.take_stdout()?);
    let mut diagnostic = child.take_stderr()?;
    let output_log = log.clone();
    let limit = execution.max_output_bytes;
    // Upgrade before starting, so no initial byte can be lost. A direct daemon
    // attach has no CLI EscapeProxy. The daemon itself still reserves its
    // documented Ctrl-P/Ctrl-Q detach sequence; an ended stream is not replayed.
    let header=format!("POST /containers/{native}/attach?stream=1&stdin=1&stdout=1&stderr=1&logs=0 HTTP/1.1\r\nHost: localhost\r\nConnection: Upgrade\r\nUpgrade: tcp\r\nContent-Length: 0\r\n\r\n");
    if let Err(error) = input
        .write_all(header.as_bytes())
        .and_then(|()| input.flush())
    {
        let _ = child.terminate(true);
        let _ = child.wait();
        return Err(error.into());
    }
    let (attached, attachment) = mpsc::sync_channel(1);
    let output_stop = stop.clone();
    let reader = thread::spawn(move || -> Result<CapturedOutput> {
        let handshake = attach_header(&mut output, &output_stop);
        let _ = attached.send(handshake.as_ref().map(|_| ()).map_err(ToString::to_string));
        handshake?;
        capture_output(output, output_log, limit, &output_stop)
    });
    let diagnostic_stop = stop.clone();
    let errors = thread::spawn(move || -> std::io::Result<Vec<u8>> {
        let mut data = Vec::new();
        let mut buf = [0; 4096];
        let mut stopping = None;
        loop {
            if diagnostic_stop.load(Ordering::Acquire)
                && stopping.get_or_insert_with(Instant::now).elapsed() >= Duration::from_millis(200)
            {
                break;
            }
            let n = match diagnostic.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    if diagnostic_stop.load(Ordering::Acquire) {
                        break;
                    }
                    thread::sleep(Duration::from_millis(10));
                    continue;
                }
                Err(error) => return Err(error),
            };
            let keep = n.min(4096usize.saturating_sub(data.len()));
            data.extend_from_slice(&buf[..keep]);
        }
        Ok(data)
    });
    let input_stop = stop.clone();
    let input_dir = dir.to_owned();
    let input_backend = backend.clone();
    let input_native = native.clone();
    let commands = thread::spawn(move || -> Result<()> {
        loop {
            let closed = input_stop.load(Ordering::Acquire);
            let worked = queue::consume(&input_dir, &mut input, closed, |size| {
                container::api_post(
                    &input_backend,
                    &format!(
                        "/containers/{input_native}/resize?h={}&w={}",
                        size.rows, size.cols
                    ),
                    &serde_json::Value::Null,
                )?;
                Ok(())
            })?;
            if closed && !worked {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(10));
        }
    });
    let result = (|| -> Result<()> {
        attachment
            .recv_timeout(Duration::from_secs(15))
            .map_err(|_| super::invalid("container terminal attach handshake not confirmed"))?
            .map_err(super::invalid)?;
        crate::job_control::await_admission(dir, receipt)?;
        if dir.join("cancel").exists() {
            *receipt = container::cancel(backend, dir, receipt)?;
            return Ok(());
        }
        container::api_post(
            backend,
            &format!("/containers/{native}/start"),
            &serde_json::Value::Null,
        )?;
        let startup = Instant::now();
        let mut active_since = None;
        let mut stopping = None;
        let mut suspension = crate::job_control::Suspension::default();
        let mut last_observe = Instant::now() - Duration::from_secs(1);
        loop {
            let current = receipt.clone();
            suspension.update(dir, receipt, |pause| container::suspend(backend, &current, pause), stopping.is_some() || dir.join("cancel").exists())?;
            if dir.join("cancel").exists() && stopping.is_none() {
                stopping = Some(ExecutionStatus::Cancelled);
                container::stop(backend, receipt)?;
            } else if stopping.is_none()
                && active_since.is_some_and(|start: Instant| {
                    execution
                        .timeout_ms
                        .is_some_and(|limit| suspension.running_elapsed(start.elapsed()) >= Duration::from_millis(limit))
                })
            {
                stopping = Some(ExecutionStatus::TimedOut);
                container::stop(backend, receipt)?;
            }
            if last_observe.elapsed() >= Duration::from_millis(200) {
                let current = container::receipt_from_inspect(backend, receipt)?;
                if current.status == ExecutionStatus::Running && active_since.is_none() {
                    *receipt = current;
                    storage::write_json(&dir.join("receipt.json"), receipt)?;
                    queue::accepting(dir, true)?;
                    active_since = Some(Instant::now());
                }
                last_observe = Instant::now();
            }
            if child.exited()? {
                let current = container::receipt_from_inspect(backend, receipt)?;
                if !current.status.is_terminal() {
                    return Err(super::invalid("container terminal transport exited; native execution retained; input is unavailable"));
                }
                *receipt = current;
                if let Some(cause) = stopping {
                    receipt.status = cause;
                }
                break;
            }
            if active_since.is_none() && startup.elapsed() > Duration::from_secs(15) {
                return Err(super::invalid(
                    "container terminal startup not confirmed; native identity retained",
                ));
            }
            if commands.is_finished() {
                return Err(super::invalid("container terminal input owner stopped"));
            }
            thread::sleep(Duration::from_millis(10));
        }
        Ok(())
    })();
    // Retain the local leader/job identity until descendants are stopped.
    // This only closes the transport: the independently owned container stays
    // queryable/cancellable, and uncertain input is never replayed.
    let _ = child.terminate(true);
    let _ = child.wait();
    stop.store(true, Ordering::Release);
    let _ = queue::accepting(dir, false);
    let command_result = commands
        .join()
        .map_err(|_| super::invalid("terminal input worker panicked"))?;
    let output_result = reader
        .join()
        .map_err(|_| super::invalid("terminal output worker panicked"))?;
    let diagnostic = errors
        .join()
        .map_err(|_| super::invalid("terminal diagnostics worker panicked"))??;
    result?;
    command_result?;
    let captured = output_result?;
    let (size, truncated) = log.snapshot(&dir.join("stdout"))?;
    receipt.stdout = Some(AssetRef {
        asset_id: format!("execution:{}:stdout", execution.execution_id),
        uri: format!("execution://{}/stdout", execution.execution_id),
        media_type: "application/octet-stream".into(),
        sha256: Some(match captured.sha256 {
            Some(digest) => digest,
            None => storage::file_sha256(&dir.join("stdout"))?,
        }),
        size_bytes: Some(size),
    });
    receipt.stderr = None;
    receipt.stdout_truncated = truncated || !captured.eof;
    if !diagnostic.is_empty() && receipt.status != ExecutionStatus::Completed {
        receipt.error = Some(String::from_utf8_lossy(&diagnostic).trim().to_owned());
    }
    receipt.completed_at.get_or_insert_with(now);
    storage::write_json(
        &dir.join("terminal-drained.json"),
        &serde_json::json!({"completed_at":now()}),
    )?;
    storage::write_json(&dir.join("receipt.json"), receipt)
}

fn attach_header(reader: &mut impl Read, stop: &AtomicBool) -> Result<()> {
    let mut header = Vec::new();
    while header.len() < 8192 {
        let mut byte = [0];
        match reader.read(&mut byte) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "container attach closed before its response",
                )
                .into())
            }
            Ok(_) => header.push(byte[0]),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                if stop.load(Ordering::Acquire) {
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "container attach stopped",
                    )
                    .into());
                }
                thread::sleep(Duration::from_millis(10));
                continue;
            }
            Err(error) => return Err(error.into()),
        }
        if header.ends_with(b"\r\n\r\n") {
            let line = header
                .split(|byte| *byte == b'\n')
                .next()
                .unwrap_or_default();
            let status = std::str::from_utf8(line)
                .ok()
                .and_then(|line| line.split_whitespace().nth(1))
                .and_then(|code| code.parse::<u16>().ok());
            return if matches!(status, Some(101 | 200)) {
                Ok(())
            } else {
                Err(super::invalid(format!(
                    "container native attach rejected: {}",
                    String::from_utf8_lossy(line).trim()
                )))
            };
        }
    }
    Err(super::invalid(
        "container attach header exceeded 8192 bytes",
    ))
}

struct InputPipe<W> {
    pipe: W,
    stop: Arc<AtomicBool>,
}
impl<W: Write> Write for InputPipe<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        loop {
            if self.stop.load(Ordering::Acquire) {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "container input closed",
                ));
            }
            match self.pipe.write(bytes) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(2));
                }
                result => return result,
            }
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        self.pipe.flush()
    }
}

fn capture_output(
    mut reader: impl Read,
    log: OutputLog,
    limit: Option<u64>,
    stop: &AtomicBool,
) -> Result<CapturedOutput> {
    let mut bytes = [0; 16384];
    let mut pending = Vec::with_capacity(256 * 1024);
    let mut failure = None;
    let mut progressed = false;
    let mut stopping = None;
    let mut digest = limit.is_none().then(Sha256::new);
    let mut flush = |pending: &mut Vec<u8>| {
        if failure.is_none() && !pending.is_empty() {
            if let Err(error) = log.append(pending, limit) {
                failure = Some(error);
            } else if let Some(digest) = &mut digest {
                digest.update(&*pending);
            }
        }
        pending.clear();
    };
    let result = loop {
        if stop.load(Ordering::Acquire)
            && stopping.get_or_insert_with(Instant::now).elapsed() >= Duration::from_millis(200)
        {
            break Ok(false);
        }
        match reader.read(&mut bytes) {
            Ok(0) => break Ok(true),
            Ok(n) => {
                progressed = true;
                pending.extend_from_slice(&bytes[..n]);
                if pending.len() >= 256 * 1024 {
                    flush(&mut pending);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => (),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                flush(&mut pending);
                if stop.load(Ordering::Acquire) {
                    break Ok(false);
                }
                if !std::mem::take(&mut progressed) {
                    thread::sleep(Duration::from_millis(10));
                }
            }
            Err(error) => break Err(error.into()),
        }
    };
    flush(&mut pending);
    failure.map_or(result, Err).map(|eof| CapturedOutput {
        eof,
        sha256: digest.map(|digest| format!("{:x}", digest.finalize())),
    })
}
