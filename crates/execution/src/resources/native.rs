//! Dispatch witnesses close the distinction between a lost supervisor and a
//! finished workload. Uncertain spawn windows keep their reservations.
use crate::{storage, BackendConfig, Result};
use serde::{Deserialize, Serialize};
#[cfg(target_os = "linux")]
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Serialize, Deserialize)]
pub(super) struct Witness {
    pub phase: String,
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_pid: Option<u32>,
}

#[cfg(target_os = "linux")]
pub struct LocalExecutionReaper(PathBuf);

#[cfg(target_os = "linux")]
impl LocalExecutionReaper {
    pub fn prepare(state: &Path, id: &str) -> Result<Option<Self>> {
        use crate::{background::Launch, process::ExecutionIo};

        if !state.join("local-resource-pool.json").try_exists()? {
            return Ok(None);
        }
        let directory = crate::process::execution_directory(state, id)?;
        let backend_path = directory.join("backend.json");
        let io_path = directory.join("io.json");
        if directory.join("resource-launch.json").try_exists()?
            || !backend_path.try_exists()?
            || !io_path.try_exists()?
        {
            return Ok(None);
        }
        let backend = storage::read_json(&backend_path)?;
        if !matches!(backend, BackendConfig::Local { .. }) {
            return Ok(None);
        }
        if let ExecutionIo::Terminal { .. } = storage::read_json(&io_path)? {
            let launch: Launch = storage::read_json(&directory.join("supervisor.json"))?;
            let request = storage::read_json(&directory.join("request.json"))?;
            let effective = launch.options.policy.apply(&request, &backend);
            if !crate::terminal::has_resource_request(&effective) {
                return Ok(None);
            }
        }
        crate::process_owner::enable_subreaper()?;
        Ok(Some(Self(directory)))
    }

    pub fn wait(self, owner: libc::pid_t) -> Result<i32> {
        use std::{io, os::unix::process::ExitStatusExt, process::ExitStatus};

        let mut owner_exit = None;
        let code = loop {
            let mut status = 0;
            let pid = unsafe { libc::waitpid(-1, &mut status, libc::__WALL) };
            if pid < 0 {
                let error = io::Error::last_os_error();
                match error.raw_os_error() {
                    Some(libc::EINTR) => continue,
                    Some(libc::ECHILD) => break owner_exit.ok_or(error)?,
                    _ => return Err(error.into()),
                }
            }
            if pid == owner && owner_exit.is_none() {
                owner_exit = Some(ExitStatus::from_raw(status).code().unwrap_or(1));
            }
        };
        let path = self.0.join("resource-launch.json");
        if code != 0 && path.try_exists()? {
            let lock = crate::process::open_lock(&self.0.join("owner.lock"))?;
            fs2::FileExt::lock_exclusive(&lock)?;
            let mut witness: Witness = storage::read_json(&path)?;
            if witness.owner_pid == Some(owner as u32) && witness.phase != "finished" {
                witness.phase = "finished".into();
                witness.pid = None;
                storage::write_json(&path, &witness)?;
            }
        }
        Ok(code)
    }
}

pub(crate) struct LocalLaunch<'a> {
    path: Option<PathBuf>,
    owner: Option<&'a crate::process_owner::ProcessOwner>,
    finished: bool,
}
impl<'a> LocalLaunch<'a> {
    pub(crate) fn begin(directory: &Path, enabled: bool, owner: Option<&'a crate::process_owner::ProcessOwner>) -> Result<Self> {
        let launch = Self {
            path: enabled.then(|| directory.join("resource-launch.json")),
            owner,
            finished: false,
        };
        launch.write("starting", None)?;
        Ok(launch)
    }
    pub(crate) fn spawned(&self, pid: Option<u32>) -> Result<()> {
        self.write("running", pid)
    }
    fn write(&self, phase: &str, pid: Option<u32>) -> Result<()> {
        if let Some(path) = &self.path {
            storage::write_json(
                path,
                &Witness {
                    phase: phase.into(),
                    pid,
                    owner_pid: self.owner.and_then(|owner| owner.pid()),
                },
            )?;
        }
        Ok(())
    }
    pub(crate) fn finish(&mut self) -> Result<()> {
        if !self.finished {
            if let Some(owner) = self.owner {
                owner.finish()?;
            }
            self.write("finished", None)?;
            self.finished = true;
        }
        Ok(())
    }
}
impl Drop for LocalLaunch<'_> {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

pub(super) fn finished(directory: &Path, backend: &BackendConfig) -> Result<bool> {
    match backend {
        BackendConfig::Container { .. } => {
            // Native identity is persisted before Docker create. An unavailable
            // daemon is uncertainty, never evidence that the container stopped.
            let receipt: aros_protocol::ExecutionReceipt =
                storage::read_json(&directory.join("receipt.json"))?;
            match receipt.backend_execution_id {
                Some(id) => crate::backends::container::resource_finished(backend, &id),
                None => Ok(true),
            }
        }
        BackendConfig::Local { .. } => {
            let witness: Witness = match storage::read_json(&directory.join("resource-launch.json"))
            {
                Ok(value) => value,
                Err(crate::ExecutionError::Io(error))
                    if error.kind() == std::io::ErrorKind::NotFound =>
                {
                    return Ok(true)
                }
                Err(error) => return Err(error),
            };
            if witness.phase == "finished" {
                return Ok(true);
            }
            if witness.owner_pid.is_some() {
                return Ok(false);
            }
            match witness.pid {
                Some(pid) => group_finished(pid),
                None => Ok(false),
            }
        }
        BackendConfig::Ssh { .. } => Ok(false),
    }
}

#[cfg(unix)]
fn group_finished(pid: u32) -> Result<bool> {
    if pid == 0 || pid > i32::MAX as u32 {
        return Ok(false);
    }
    let result = unsafe { libc::kill(-(pid as libc::pid_t), 0) };
    if result < 0 {
        return Ok(std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH));
    }
    #[cfg(target_os = "linux")]
    {
        // Orphans may remain zombies under a container's non-reaping PID 1.
        // They no longer use the reserved CPU/RAM/GPU. Inspect only lost-owner
        // groups; normal live jobs never cause a /proc traversal.
        for entry in fs::read_dir("/proc")? {
            let entry = entry?;
            if entry
                .file_name()
                .to_str()
                .and_then(|v| v.parse::<u32>().ok())
                .is_none()
            {
                continue;
            }
            let stat = match fs::read_to_string(entry.path().join("stat")) {
                Ok(value) => value,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => return Ok(false),
            };
            let Some((_, fields)) = stat.rsplit_once(") ") else {
                return Ok(false);
            };
            let fields: Vec<_> = fields.split_whitespace().take(3).collect();
            if fields.len() != 3 {
                return Ok(false);
            }
            if fields[2].parse::<u32>().ok() == Some(pid) && fields[0] != "Z" && fields[0] != "X" {
                return Ok(false);
            }
        }
        return Ok(true);
    }
    #[cfg(not(target_os = "linux"))]
    Ok(false)
}

#[cfg(windows)]
fn group_finished(pid: u32) -> Result<bool> {
    use windows_sys::Win32::{
        Foundation::{CloseHandle, GetLastError, ERROR_INVALID_PARAMETER, WAIT_OBJECT_0},
        System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE},
    };
    // The Windows executor's kill-on-close Job Object ends descendants when
    // the owner disappears. Query the original PID; reuse conservatively holds.
    let process = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if process.is_null() {
        return Ok(unsafe { GetLastError() } == ERROR_INVALID_PARAMETER);
    }
    let exited = unsafe { WaitForSingleObject(process, 0) } == WAIT_OBJECT_0;
    unsafe {
        CloseHandle(process);
    }
    Ok(exited)
}

#[cfg(not(any(unix, windows)))]
fn group_finished(_pid: u32) -> Result<bool> {
    Ok(false)
}
