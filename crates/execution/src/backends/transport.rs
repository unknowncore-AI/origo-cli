use crate::{platform, Result};
use std::{
    fs::File,
    io::{Read, Write},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};
pub(crate) struct Output {
    pub success: bool,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub truncated: bool,
}
/// Bounded control RPC. Killing this connection never means its remote job was
/// cancelled; callers reconcile by native identity after an ambiguous outcome.
pub(crate) fn run(
    command: &mut Command,
    input: Option<Vec<u8>>,
    limit: usize,
    timeout: Duration,
) -> Result<Output> {
    run_with_environment(command, input, limit, timeout, environment())
}

pub(crate) fn environment() -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    let mut environment = Vec::new();
    for name in [
        "PATH",
        "HOME",
        "USER",
        "LANG",
        "LC_ALL",
        "SSH_AUTH_SOCK",
        "TMPDIR",
        "TEMP",
        "TMP",
        "SystemRoot",
        "WINDIR",
        "COMSPEC",
        "PATHEXT",
        "USERPROFILE",
        // Windows OpenSSH resolves its system configuration during startup,
        // including `ssh -V`; omitting this exits before any connection.
        "ProgramData",
        "DOCKER_CONFIG",
    ] {
        if let Some(value) = std::env::var_os(name) {
            environment.push((name.into(), value));
        }
    }
    environment
}

/// Non-transport probes use the job's restricted environment, not credentials
/// and host HOME intentionally available to SSH/Docker connection commands.
pub(crate) fn run_with_environment(
    command: &mut Command,
    input: Option<Vec<u8>>,
    limit: usize,
    timeout: Duration,
    environment: Vec<(std::ffi::OsString, std::ffi::OsString)>,
) -> Result<Output> {
    run_io(
        command,
        input,
        Capture::Memory(limit),
        timeout,
        environment,
        false,
    )
}

/// Docker's stdio daemon proxy treats request-side EOF as a disconnected
/// caller. Keep that pipe open until the bounded HTTP response has closed.
pub(crate) fn run_open_input(
    command: &mut Command,
    input: Vec<u8>,
    limit: usize,
    timeout: Duration,
) -> Result<Output> {
    run_io(
        command,
        Some(input),
        Capture::Memory(limit),
        timeout,
        environment(),
        true,
    )
}

/// Recover output to disk without a response-size ceiling or total deadline.
/// The timeout applies only while the transport produces no output.
pub(crate) fn run_to_files(
    command: &mut Command,
    stdout: File,
    stderr: File,
    limit: Option<u64>,
    idle_timeout: Duration,
) -> Result<Output> {
    run_io(
        command,
        None,
        Capture::Files(stdout, stderr, limit),
        idle_timeout,
        environment(),
        false,
    )
}

enum Capture {
    Memory(usize),
    Files(File, File, Option<u64>),
}

fn run_io(
    command: &mut Command,
    input: Option<Vec<u8>>,
    capture: Capture,
    timeout: Duration,
    environment: Vec<(std::ffi::OsString, std::ffi::OsString)>,
    keep_input_open: bool,
) -> Result<Output> {
    command.env_clear().envs(environment);
    command
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = if input.is_some() {
        platform::ChildProcess::spawn_with_input(command)?
    } else {
        platform::ChildProcess::spawn(command)?
    };
    let writer = input.map(|data| {
        crate::process_input::InputWriter::start(child.take_stdin()?, data, keep_input_open)
            .map_err(crate::ExecutionError::from)
    }).transpose()?;
    let out = child.take_stdout()?;
    let err = child.take_stderr()?;
    let idle_timeout = matches!(&capture, Capture::Files(..));
    let (out_sink, err_sink) = match capture {
        Capture::Memory(limit) => (Sink::Memory(limit), Sink::Memory(limit)),
        Capture::Files(out, err, limit) => (Sink::File(out, limit), Sink::File(err, limit)),
    };
    let mut stdout = Collector::new(out, out_sink);
    let mut stderr = Collector::new(err, err_sink);
    let started = Instant::now();
    let mut progressed_at = started;
    let mut status = None;
    let result = (|| -> Result<_> {
        loop {
            let progressed = stdout.drain()? | stderr.drain()?;
            if progressed {
                progressed_at = Instant::now();
            }
            if status.is_none() && child.exited()? {
                // The native owner retains the POSIX leader or Windows job
                // identity until all local transport descendants are stopped.
                // This does not signal the independently owned remote job.
                child.terminate(true)?;
                status = Some(child.wait()?);
            }
            if let Some(status) = status.filter(|_| stdout.eof && stderr.eof) {
                return Ok(status);
            }
            let elapsed = if idle_timeout {
                progressed_at.elapsed()
            } else {
                started.elapsed()
            };
            if elapsed >= timeout {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "backend control connection timed out; remote execution state is not inferred",
                )
                .into());
            }
            if !progressed {
                thread::sleep(Duration::from_millis(10));
            }
        }
    })();
    // On Windows job termination also releases any blocked stdin write. Unix
    // stdin is nonblocking so an escaped process cannot retain the writer.
    if result.is_err() && status.is_none() {
        let _ = child.terminate(true);
        let _ = child.wait();
    }
    let input_result = writer.map(|writer| writer.finish()).transpose();
    let output_status = result?;
    if output_status.success() {
        input_result?;
    }
    let (stdout, out_cut) = stdout.finish()?;
    let (stderr, err_cut) = stderr.finish()?;
    Ok(Output {
        success: output_status.success(),
        stdout,
        stderr,
        truncated: out_cut || err_cut,
    })
}
enum Sink {
    Memory(usize),
    File(File, Option<u64>),
}

struct Collector<R> {
    source: R,
    sink: Sink,
    kept: Vec<u8>,
    retained: u64,
    cut: bool,
    eof: bool,
}

impl<R: Read> Collector<R> {
    fn new(source: R, sink: Sink) -> Self {
        Self {
            source,
            sink,
            kept: Vec::new(),
            retained: 0,
            cut: false,
            eof: false,
        }
    }

    fn drain(&mut self) -> std::io::Result<bool> {
        if self.eof {
            return Ok(false);
        }
        let mut progressed = false;
        let mut buffer = [0; 16384];
        // Bound each stream's work so a continuous stdout never starves
        // stderr, process exit or the actual transport deadline.
        for _ in 0..16 {
            let n = match self.source.read(&mut buffer) {
                Ok(0) => {
                    self.eof = true;
                    break;
                }
                Ok(n) => n,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) => return Err(error),
            };
            progressed = true;
            let count = match &mut self.sink {
                Sink::Memory(limit) => {
                    let count = n.min(limit.saturating_sub(self.kept.len()));
                    self.kept.extend_from_slice(&buffer[..count]);
                    count
                }
                Sink::File(file, limit) => {
                    let count = limit.map_or(n, |limit| {
                        limit.saturating_sub(self.retained).min(n as u64) as usize
                    });
                    file.write_all(&buffer[..count])?;
                    count
                }
            };
            self.retained += count as u64;
            self.cut |= count < n;
        }
        Ok(progressed)
    }

    fn finish(self) -> std::io::Result<(Vec<u8>, bool)> {
        if let Sink::File(file, _) = self.sink {
            file.sync_all()?;
        }
        Ok((self.kept, self.cut))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn control_rpc_does_not_wait_for_inherited_output_after_parent_exit() {
        let started = Instant::now();
        let output = run(
            Command::new("sh").args(["-c", "sleep 2 & printf response"]),
            None,
            1024,
            Duration::from_millis(250),
        )
        .unwrap();
        assert!(output.success);
        assert_eq!(output.stdout, b"response");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "control pipe retained past deadline: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn control_input_roundtrips_and_blocked_input_obeys_the_deadline() {
        let data = vec![b'x'; 2 * 1024 * 1024];
        let output = run(
            &mut Command::new("cat"),
            Some(data.clone()),
            data.len(),
            Duration::from_secs(5),
        )
        .unwrap();
        assert!(output.success && !output.truncated);
        assert_eq!(output.stdout, data);
        let output = run_open_input(
            Command::new("sh").args(["-c", "IFS= read -r request; printf '%s' \"$request\""]),
            b"request\n".to_vec(),
            1024,
            Duration::from_secs(2),
        )
        .unwrap();
        assert!(output.success);
        assert_eq!(output.stdout, b"request");
        let started = Instant::now();
        let error = run(
            Command::new("sh").args(["-c", "sleep 10"]),
            Some(data),
            1024,
            Duration::from_millis(200),
        )
        .err()
        .expect("blocked transport input must time out");
        assert!(
            matches!(error, crate::ExecutionError::Io(ref error) if error.kind() == std::io::ErrorKind::TimedOut)
        );
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn file_capture_keeps_active_output_beyond_the_idle_timeout() {
        let directory = tempfile::tempdir().unwrap();
        let stdout = directory.path().join("stdout");
        let stderr = directory.path().join("stderr");
        let output = run_to_files(
            Command::new("sh").args([
                "-c",
                "for n in 1 2 3 4 5; do printf chunk; sleep 0.35; done; printf final >&2",
            ]),
            File::create(&stdout).unwrap(),
            File::create(&stderr).unwrap(),
            None,
            Duration::from_secs(1),
        )
        .unwrap();
        assert!(output.success);
        assert!(!output.truncated);
        assert!(output.stdout.is_empty() && output.stderr.is_empty());
        assert_eq!(std::fs::read(stdout).unwrap(), b"chunkchunkchunkchunkchunk");
        assert_eq!(std::fs::read(stderr).unwrap(), b"final");
    }

    #[test]
    fn file_capture_stops_an_idle_transport_and_finishes_its_readers() {
        let directory = tempfile::tempdir().unwrap();
        let stdout = directory.path().join("stdout");
        let Err(error) = run_to_files(
            Command::new("sh").args(["-c", "printf partial; sleep 10"]),
            File::create(&stdout).unwrap(),
            File::create(directory.path().join("stderr")).unwrap(),
            Some(4),
            Duration::from_millis(300),
        ) else {
            panic!("idle transport must time out");
        };
        assert!(
            matches!(error, crate::ExecutionError::Io(ref error) if error.kind() == std::io::ErrorKind::TimedOut)
        );
        assert_eq!(std::fs::read(stdout).unwrap(), b"part");
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;

    #[test]
    fn control_input_is_hidden_and_deadline_terminates_its_job() {
        let call = |mode: &str, input: Vec<u8>, timeout| {
            let mut environment = environment();
            environment.push(("AROS_TRANSPORT_FIXTURE".into(), mode.into()));
            run_with_environment(
                Command::new(std::env::current_exe().unwrap()).args([
                    "--exact",
                    "backends::transport::windows_tests::control_child",
                    "--ignored",
                    "--nocapture",
                ]),
                Some(input),
                4096,
                timeout,
                environment,
            )
        };
        let output = call("echo", b"payload".to_vec(), Duration::from_secs(5)).unwrap();
        assert!(
            output.success,
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("input=payload"));
        let started = Instant::now();
        let error = call(
            "wait",
            vec![b'x'; 2 * 1024 * 1024],
            Duration::from_millis(250),
        )
        .err()
        .expect("blocked input must stop with its transport job");
        assert!(
            matches!(error, crate::ExecutionError::Io(ref error) if error.kind() == std::io::ErrorKind::TimedOut)
        );
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    #[ignore = "native child process launched by the transport test"]
    fn control_child() {
        #[link(name = "kernel32")]
        extern "system" {
            fn GetConsoleWindow() -> *mut std::ffi::c_void;
        }
        assert!(
            unsafe { GetConsoleWindow() }.is_null(),
            "transport created a console"
        );
        match std::env::var("AROS_TRANSPORT_FIXTURE").unwrap().as_str() {
            "echo" => {
                let mut input = String::new();
                std::io::stdin().read_to_string(&mut input).unwrap();
                println!("input={input}");
            }
            "wait" => thread::sleep(Duration::from_secs(60)),
            mode => panic!("unknown transport fixture {mode}"),
        }
    }
}
