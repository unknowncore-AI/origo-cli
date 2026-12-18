use crate::Result;
use portable_pty::MasterPty;
use std::time::Duration;

/// Unix PTYs are nonblocking so cancellation can bound final tail capture.
/// Poll their native readiness between bursts instead of repeatedly reading
/// an empty pipe. ConPTY's reader already blocks until bytes or native closure.
pub(crate) struct Readiness {
    #[cfg(unix)]
    fd: Option<std::os::fd::OwnedFd>,
}

impl Readiness {
    pub(crate) fn new(master: &dyn MasterPty) -> Result<Self> {
        #[cfg(unix)]
        {
            use std::os::fd::FromRawFd;
            let fd = master
                .as_raw_fd()
                .map(|fd| {
                    let owned = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
                    if owned < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(owned) })
                })
                .transpose()?;
            Ok(Self { fd })
        }
        #[cfg(not(unix))]
        {
            let _ = master;
            Ok(Self {})
        }
    }

    pub(crate) fn wait(&self, timeout: Duration) -> Result<()> {
        #[cfg(unix)]
        if let Some(fd) = &self.fd {
            use std::os::fd::AsRawFd;
            let mut event = libc::pollfd {
                fd: fd.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let status = unsafe {
                libc::poll(
                    &mut event,
                    1,
                    timeout.as_millis().min(i32::MAX as u128) as i32,
                )
            };
            if status < 0 {
                let error = std::io::Error::last_os_error();
                if error.kind() != std::io::ErrorKind::Interrupted {
                    return Err(error.into());
                }
            }
            return Ok(());
        }
        // The native ConPTY path never reaches WouldBlock; retain the previous
        // bounded idle behavior for a backend without a pollable descriptor.
        std::thread::sleep(timeout.min(Duration::from_millis(10)));
        Ok(())
    }
}
