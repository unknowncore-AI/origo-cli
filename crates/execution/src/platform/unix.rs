use crate::Result;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};

#[cfg(target_os = "linux")]
fn bind_control_process_to_parent(command: &mut Command) {
    let parent = std::process::id() as libc::pid_t;
    unsafe {
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) != 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::getppid() != parent {
                return Err(io::Error::from_raw_os_error(libc::ESRCH));
            }
            Ok(())
        });
    }
}

#[cfg(target_os = "linux")]
type ControlLaunch = Box<dyn FnOnce() + Send>;

#[cfg(target_os = "linux")]
fn control_launcher() -> io::Result<std::sync::mpsc::Sender<ControlLaunch>> {
    use std::sync::{mpsc, Mutex};
    static LAUNCHER: Mutex<Option<mpsc::Sender<ControlLaunch>>> = Mutex::new(None);
    let mut launcher = LAUNCHER
        .lock()
        .map_err(|_| io::Error::other("control launcher lock poisoned"))?;
    if let Some(sender) = launcher.as_ref() {
        return Ok(sender.clone());
    }
    let (sender, receiver) = mpsc::channel::<ControlLaunch>();
    std::thread::Builder::new()
        .name("control-launcher".into())
        .spawn(move || {
            for launch in receiver {
                launch();
            }
        })?;
    *launcher = Some(sender.clone());
    Ok(sender)
}

#[cfg(target_os = "linux")]
pub fn spawn_control_process<T, F>(mut command: Command, spawn: F) -> io::Result<T>
where
    T: Send + 'static,
    F: FnOnce(Command) -> io::Result<T> + Send + 'static,
{
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    control_launcher()?
        .send(Box::new(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                bind_control_process_to_parent(&mut command);
                spawn(command)
            }));
            let _ = sender.send(result);
        }))
        .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "control launcher stopped"))?;
    let result = receiver
        .recv()
        .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "control launch reply lost"))?;
    match result {
        Ok(result) => result,
        Err(error) => std::panic::resume_unwind(error),
    }
}

pub(crate) struct ChildProcess {
    child: Child,
    reaped: bool,
}

impl ChildProcess {
    pub(crate) fn spawn(command: &mut Command) -> Result<Self> {
        command.process_group(0);
        Ok(Self {
            child: command.spawn()?,
            reaped: false,
        })
    }

    pub(crate) fn spawn_with_input(command: &mut Command) -> Result<Self> {
        command.stdin(Stdio::piped());
        Self::spawn(command)
    }

    pub(crate) fn take_stdin(&mut self) -> Result<File> {
        let pipe: OwnedFd = self.child.stdin.take().expect("stdin was piped").into();
        nonblocking(File::from(pipe))
    }

    pub(crate) fn id(&self) -> u32 {
        self.child.id()
    }

    pub(crate) fn take_stdout(&mut self) -> Result<File> {
        let pipe: OwnedFd = self.child.stdout.take().expect("stdout was piped").into();
        nonblocking(File::from(pipe))
    }

    pub(crate) fn take_stderr(&mut self) -> Result<File> {
        let pipe: OwnedFd = self.child.stderr.take().expect("stderr was piped").into();
        nonblocking(File::from(pipe))
    }

    pub(crate) fn exited(&mut self) -> Result<bool> {
        exited(self.child.id())
    }

    pub(crate) fn terminate(&self, force: bool) -> Result<()> {
        let signal = if force { libc::SIGKILL } else { libc::SIGTERM };
        // The leader remains unreaped until group cleanup, reserving its PID.
        signal_group(self.child.id() as libc::pid_t, signal)
    }

    pub(crate) fn suspend(&self, paused: bool) -> Result<bool> {
        // The supervisor retains the unreaped leader, so this process group
        // cannot be confused with a recycled PID from a previous execution.
        let signal = if paused { libc::SIGSTOP } else { libc::SIGCONT };
        if unsafe { libc::kill(-(self.child.id() as libc::pid_t), signal) } == 0 {
            if paused { stopped(self.child.id()) } else { Ok(true) }
        } else {
            Err(io::Error::last_os_error().into())
        }
    }

    pub(crate) fn wait(&mut self) -> Result<ExitStatus> {
        let status = self.child.wait()?;
        self.reaped = true;
        Ok(status)
    }
}

/// Callers retain the original leader or verify the terminal foreground group
/// belongs to its session before signalling. Pipes and PTYs share Darwin's
/// distinction between a denied live group and a group containing only zombies.
pub(crate) fn signal_group(group: libc::pid_t, signal: i32) -> Result<()> {
    if unsafe { libc::kill(-group, signal) } == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ESRCH) {
        return Ok(());
    }
    // Darwin skips zombies in killpg1 and can return EPERM when no live member
    // remains. Prove the entire group has exited; a dead leader alone does not
    // justify ignoring a permission failure for its surviving descendants.
    #[cfg(target_os = "macos")]
    if error.raw_os_error() == Some(libc::EPERM) && exited_group(group as u32) {
        return Ok(());
    }
    Err(error.into())
}

impl Drop for ChildProcess {
    fn drop(&mut self) {
        if !self.reaped {
            let _ = self.terminate(true);
            let _ = self.child.wait();
        }
    }
}

fn nonblocking(file: File) -> Result<File> {
    let fd = file.as_raw_fd();
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(file)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn stopped(pid: u32) -> Result<bool> {
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let result = unsafe { libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, libc::WSTOPPED | libc::WNOHANG | libc::WNOWAIT) };
    if !wait_result(result)? { return Ok(false); }
    #[cfg(target_os = "linux")]
    { Ok(unsafe { info.si_pid() } != 0 && info.si_code == libc::CLD_STOPPED) }
    #[cfg(target_os = "macos")]
    { Ok(info.si_pid != 0 && info.si_code == libc::CLD_STOPPED) }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) fn stopped(_pid: u32) -> Result<bool> {
    Err(crate::ExecutionError::Unsupported("process stop observation for this Unix platform"))
}

/// Linux exposes si_pid through libc's union accessor.
#[cfg(target_os = "linux")]
pub(crate) fn exited(pid: u32) -> Result<bool> {
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let result = unsafe {
        libc::waitid(
            libc::P_PID,
            pid,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if !wait_result(result)? {
        return Ok(false);
    }
    Ok(unsafe { info.si_pid() } != 0
        && matches!(info.si_code, libc::CLD_EXITED | libc::CLD_KILLED | libc::CLD_DUMPED))
}

/// Darwin leaves siginfo untouched when WNOHANG finds no exited child, so it
/// must be zeroed before each call. Its public si_pid is a field, not the Linux
/// union accessor. WNOWAIT keeps the leader available for later wait/reaping.
#[cfg(target_os = "macos")]
pub(crate) fn exited(pid: u32) -> Result<bool> {
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let result = unsafe {
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if !wait_result(result)? {
        return Ok(false);
    }
    // A child identity alone is not an exit witness: a stopped or continued
    // event must never trigger the supervisor's final process-group cleanup.
    Ok(info.si_pid != 0
        && matches!(info.si_code, libc::CLD_EXITED | libc::CLD_KILLED | libc::CLD_DUMPED))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) fn exited(_pid: u32) -> Result<bool> {
    Err(crate::ExecutionError::Unsupported(
        "exit observation for this Unix platform",
    ))
}

fn wait_result(result: i32) -> Result<bool> {
    if result == 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    if error.kind() == io::ErrorKind::Interrupted {
        return Ok(false);
    }
    Err(error.into())
}

pub(crate) fn lock_directory(path: &Path) -> Result<File> {
    let directory = File::open(path)?;
    fs2::FileExt::lock_exclusive(&directory)?;
    Ok(directory)
}

pub(crate) fn atomic_replace(temporary: &Path, target: &Path) -> Result<()> {
    std::fs::rename(temporary, target)?;
    Ok(())
}

/// Inspect the reserved group after Darwin rejects signalling it. proc_listpids
/// and proc_pidinfo are libproc's native process-group/status interfaces.
#[cfg(target_os = "macos")]
fn exited_group(pgid: u32) -> bool {
    const PROC_PGRP_ONLY: u32 = 2;
    let needed = unsafe { libc::proc_listpids(PROC_PGRP_ONLY, pgid, std::ptr::null_mut(), 0) };
    if needed <= 0 {
        return false;
    }
    let mut pids = vec![0_i32; (needed as usize).div_ceil(std::mem::size_of::<i32>())];
    let bytes = pids.len() * std::mem::size_of::<i32>();
    let written = unsafe {
        libc::proc_listpids(PROC_PGRP_ONLY, pgid, pids.as_mut_ptr().cast(), bytes as i32)
    };
    if written <= 0 || written as usize >= bytes {
        return false;
    }
    pids.truncate(written as usize / std::mem::size_of::<i32>());
    for pid in pids.into_iter().filter(|pid| *pid > 0) {
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of_val(&info) as i32;
        let read = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                0,
                (&mut info as *mut libc::proc_bsdinfo).cast(),
                size,
            )
        };
        if read == 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
            continue;
        }
        if read != size || (info.pbi_pgid == pgid && info.pbi_status != libc::SZOMB) {
            return false;
        }
    }
    true
}

#[cfg(all(test, target_os = "macos"))]
mod darwin_tests {
    use super::*;
    #[test]
    fn group_cleanup_preserves_a_completed_exit_status() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "exit 7"]);
        let mut child = ChildProcess::spawn(&mut command).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !child.exited().unwrap() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        child.terminate(true).unwrap();
        assert_eq!(child.wait().unwrap().code(), Some(7));
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod wait_tests {
    use super::*;
    use std::io::Write;
    use std::time::{Duration, Instant};

    fn observe(pid: u32, options: i32) -> (i32, i32, i32) {
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let result = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                options | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        assert_eq!(result, 0, "waitid: {}", io::Error::last_os_error());
        #[cfg(target_os = "linux")]
        {
            unsafe { (info.si_pid(), info.si_code, info.si_status()) }
        }
        #[cfg(target_os = "macos")]
        {
            (info.si_pid, info.si_code, info.si_status)
        }
    }

    #[test]
    fn stopped_and_continued_children_keep_their_identity_until_exit() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "kill -STOP $$; read token; exit 7"]);
        let mut child = ChildProcess::spawn_with_input(&mut command).unwrap();
        let mut input = child.take_stdin().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let stop = loop {
            let event = observe(child.id(), libc::WSTOPPED);
            if event.0 != 0 {
                break event;
            }
            assert!(Instant::now() < deadline, "child did not stop: {event:?}");
            std::thread::sleep(Duration::from_millis(5));
        };
        let exit_while_stopped = observe(child.id(), libc::WEXITED);
        eprintln!("native child {}: stopped(pid,code,status)={stop:?}; exit query while stopped={exit_while_stopped:?}", child.id());
        assert_eq!(stop.1, libc::CLD_STOPPED);
        assert_eq!(stop.2, libc::SIGSTOP);
        assert!(stopped(child.id()).unwrap());
        assert!(
            !child.exited().unwrap(),
            "stopped child was reported as exited: {exit_while_stopped:?}"
        );

        assert!(child.suspend(false).unwrap());
        let deadline = Instant::now() + Duration::from_secs(5);
        let continued = loop {
            let event = observe(child.id(), libc::WCONTINUED);
            if event.0 != 0 {
                break event;
            }
            assert!(
                Instant::now() < deadline,
                "child did not continue: {event:?}"
            );
            std::thread::sleep(Duration::from_millis(5));
        };
        eprintln!(
            "native child {}: continued(pid,code,status)={continued:?}",
            child.id()
        );
        assert_eq!(continued.1, libc::CLD_CONTINUED);
        assert!(!stopped(child.id()).unwrap());
        assert!(!child.exited().unwrap());

        input.write_all(b"finish\n").unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !child.exited().unwrap() {
            assert!(Instant::now() < deadline, "resumed child did not exit");
            std::thread::sleep(Duration::from_millis(5));
        }
        let exit = observe(child.id(), libc::WEXITED);
        eprintln!(
            "native child {}: exited(pid,code,status)={exit:?}",
            child.id()
        );
        assert_eq!(exit, (child.id() as i32, libc::CLD_EXITED, 7));
        child.terminate(true).unwrap();
        assert_eq!(child.wait().unwrap().code(), Some(7));
    }
}
