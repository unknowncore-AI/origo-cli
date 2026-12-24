use crate::Result;

#[cfg(target_os = "linux")]
mod pause;

#[derive(Debug)]
pub(crate) struct ProcessOwner {
    #[cfg(target_os = "linux")]
    thread: libc::pid_t,
    #[cfg(target_os = "linux")]
    paused: std::sync::Mutex<pause::PausedTree>,
}

#[cfg(target_os = "linux")]
pub(crate) fn enable_subreaper() -> Result<()> {
    if unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

impl ProcessOwner {
    pub(crate) fn new() -> Result<Self> {
        #[cfg(target_os = "linux")]
        {
            enable_subreaper()?;
            Ok(Self {
                thread: unsafe { libc::syscall(libc::SYS_gettid) as libc::pid_t },
                paused: std::sync::Mutex::default(),
            })
        }
        #[cfg(not(target_os = "linux"))]
        Ok(Self {})
    }

    pub(crate) fn pid(&self) -> Option<u32> {
        cfg!(target_os = "linux").then(std::process::id)
    }

    pub(crate) fn suspend(&self, paused: bool, mut group: impl FnMut(bool) -> Result<bool>) -> Result<bool> {
        #[cfg(target_os = "linux")]
        {
            let mut tree = self.paused.lock()
                .map_err(|_| std::io::Error::other("execution pause owner lock poisoned"))?;
            if !paused {
                let descendants = tree.resume();
                let main = group(false);
                return descendants.and(main);
            }
            let result = group(true).and_then(|stopped| {
                if stopped { tree.pause() } else { Ok(false) }
            });
            if let Err(error) = result {
                let descendants = tree.resume();
                let main = group(false);
                descendants.and(main)?;
                return Err(error);
            }
            result
        }
        #[cfg(not(target_os = "linux"))]
        group(paused)
    }

    pub(crate) fn finish(&self) -> Result<()> {
        #[cfg(target_os = "linux")]
        {
            if unsafe { libc::syscall(libc::SYS_gettid) as libc::pid_t } != self.thread {
                return Err(std::io::Error::other(
                    "execution process owner moved to another thread",
                ).into());
            }
            loop {
                if !wait_owned(None, libc::WNOHANG | libc::WNOWAIT)? {
                    return Ok(());
                }
                let mut owned = false;
                for entry in std::fs::read_dir("/proc")? {
                    let entry = entry?;
                    let Some(pid) = entry.file_name().to_str()
                        .and_then(|value| value.parse::<u32>().ok()) else {
                        continue;
                    };
                    if !wait_owned(Some(pid), libc::WNOHANG | libc::WNOWAIT)? {
                        continue;
                    }
                    owned = true;
                    if unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) } != 0 {
                        let error = std::io::Error::last_os_error();
                        if error.raw_os_error() != Some(libc::ESRCH) {
                            return Err(error.into());
                        }
                    }
                    wait_owned(Some(pid), 0)?;
                }
                if !owned {
                    return Err(std::io::Error::other(
                        "owned execution child is absent from the process list",
                    ).into());
                }
            }
        }
        #[cfg(not(target_os = "linux"))]
        Ok(())
    }
}

#[cfg(target_os = "linux")]
fn wait_owned(pid: Option<u32>, flags: i32) -> Result<bool> {
    loop {
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        if unsafe {
            libc::waitid(
                if pid.is_some() { libc::P_PID } else { libc::P_ALL },
                pid.unwrap_or(0),
                &mut info,
                libc::WEXITED | libc::__WNOTHREAD | flags,
            )
        } == 0 {
            return Ok(true);
        }
        let error = std::io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(libc::ECHILD) => return Ok(false),
            _ => return Err(error.into()),
        }
    }
}
