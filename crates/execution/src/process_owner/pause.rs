use super::wait_owned;
use crate::{ExecutionError, Result};
use std::{collections::{BTreeMap, BTreeSet, VecDeque}, fs, io, os::fd::{AsRawFd, FromRawFd, OwnedFd}};

#[derive(Debug, Default)]
pub(super) struct PausedTree {
    stopped: Vec<StoppedProcess>,
}

#[derive(Debug)]
struct StoppedProcess {
    pid: u32,
    fd: OwnedFd,
}

struct Process {
    parent: u32,
    state: u8,
}

impl Process {
    fn stopped(&self) -> bool {
        matches!(self.state, b'T' | b't' | b'Z' | b'X')
    }
}

impl PausedTree {
    pub(super) fn pause(&mut self) -> Result<bool> {
        let mut previous = None;
        loop {
            let mut pids = Vec::new();
            let mut roots = Vec::new();
            for entry in fs::read_dir("/proc")? {
                let entry = entry?;
                let Some(pid) = entry.file_name().to_str().and_then(|value| value.parse::<u32>().ok()) else {
                    continue;
                };
                if wait_owned(Some(pid), libc::WNOHANG | libc::WNOWAIT)? {
                    roots.push(pid);
                }
                pids.push(pid);
            }
            let table = match read_owned_tree(&roots, read_process, read_children)? {
                Some(table) => table,
                None => read_process_table(pids, read_process)?,
            };
            let mut children = BTreeMap::<u32, Vec<u32>>::new();
            for (pid, process) in &table {
                children.entry(process.parent).or_default().push(*pid);
            }
            let mut pending: VecDeque<_> = roots.into_iter().filter(|pid| table.contains_key(pid)).collect();
            let mut seen = BTreeSet::new();
            while let Some(pid) = pending.pop_front() {
                let parent = table[&pid].parent;
                let Some(process) = read_process(pid)? else { continue };
                if process.parent != parent {
                    continue;
                }
                if !process.stopped() {
                    for stopped in self.stopped.iter().filter(|process| process.pid == pid) {
                        if stopped.alive()? {
                            return Ok(false);
                        }
                    }
                    let Some(process) = StoppedProcess::open(pid)? else { continue };
                    if !read_process(pid)?.is_some_and(|current| current.parent == parent) || !process.alive()? {
                        continue;
                    }
                    if !process.signal(libc::SIGSTOP)? {
                        continue;
                    }
                    self.stopped.push(process);
                    if read_process(pid)?.is_some_and(|current| !current.stopped()) {
                        return Ok(false);
                    }
                }
                if seen.insert(pid) {
                    pending.extend(children.get(&pid).into_iter().flatten().copied());
                }
            }
            if previous.as_ref() == Some(&seen) {
                return Ok(true);
            }
            previous = Some(seen);
        }
    }

    pub(super) fn resume(&mut self) -> Result<()> {
        let mut failed = Vec::new();
        let mut failure = None;
        for process in self.stopped.drain(..).rev() {
            if let Err(error) = process.signal(libc::SIGCONT) {
                failure.get_or_insert(error);
                failed.push(process);
            }
        }
        failed.reverse();
        self.stopped = failed;
        match failure {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

fn read_owned_tree(
    roots: &[u32],
    mut read: impl FnMut(u32) -> Result<Option<Process>>,
    mut children: impl FnMut(u32) -> Result<Option<Vec<u32>>>,
) -> Result<Option<BTreeMap<u32, Process>>> {
    let mut table = BTreeMap::new();
    let mut pending: VecDeque<_> = roots.iter().map(|pid| (*pid, None)).collect();
    while let Some((pid, parent)) = pending.pop_front() {
        if table.contains_key(&pid) {
            continue;
        }
        let Some(process) = read(pid)? else { continue };
        if parent.is_some_and(|parent| parent != process.parent) {
            continue;
        }
        let Some(children) = children(pid)? else { return Ok(None) };
        pending.extend(children.into_iter().map(|child| (child, Some(pid))));
        table.insert(pid, process);
    }
    Ok(Some(table))
}

fn read_process_table(
    pids: impl IntoIterator<Item = u32>,
    mut read: impl FnMut(u32) -> Result<Option<Process>>,
) -> Result<BTreeMap<u32, Process>> {
    let mut table = BTreeMap::new();
    for pid in pids {
        if let Some(process) = read(pid)? {
            table.insert(pid, process);
        }
    }
    Ok(table)
}

fn read_children(pid: u32) -> Result<Option<Vec<u32>>> {
    let tasks = match fs::read_dir(format!("/proc/{pid}/task")) {
        Ok(tasks) => tasks,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Some(Vec::new())),
        Err(error) => return Err(control_error(error)),
    };
    let mut children = Vec::new();
    for task in tasks {
        let task = task?;
        let value = match fs::read_to_string(task.path().join("children")) {
            Ok(value) => value,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if task.path().try_exists()? {
                    return Ok(None);
                }
                continue;
            }
            Err(error) => return Err(control_error(error)),
        };
        for pid in value.split_whitespace() {
            children.push(pid.parse().map_err(|_| io::Error::other("native child process identity is unavailable"))?);
        }
    }
    Ok(Some(children))
}

impl StoppedProcess {
    fn open(pid: u32) -> Result<Option<Self>> {
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
        if fd < 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ESRCH) {
                return Ok(None);
            }
            return Err(control_error(error));
        }
        Ok(Some(Self { pid, fd: unsafe { OwnedFd::from_raw_fd(fd as i32) } }))
    }

    fn alive(&self) -> Result<bool> {
        let mut descriptor = libc::pollfd { fd: self.fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        loop {
            let result = unsafe { libc::poll(&mut descriptor, 1, 0) };
            if result >= 0 {
                return Ok(result == 0);
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error.into());
            }
        }
    }

    fn signal(&self, signal: i32) -> Result<bool> {
        if unsafe { libc::syscall(libc::SYS_pidfd_send_signal, self.fd.as_raw_fd(), signal, std::ptr::null::<libc::siginfo_t>(), 0) } == 0 {
            return Ok(true);
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ESRCH) {
            return Ok(false);
        }
        Err(control_error(error))
    }
}

fn read_process(pid: u32) -> Result<Option<Process>> {
    let stat = match fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(control_error(error)),
    };
    let mut fields = stat.rsplit_once(") ")
        .ok_or_else(|| io::Error::other("native process state is unavailable"))?.1.split_whitespace();
    let state = fields.next().and_then(|value| value.as_bytes().first()).copied()
        .ok_or_else(|| io::Error::other("native process state is unavailable"))?;
    let parent = fields.next().and_then(|value| value.parse().ok())
        .ok_or_else(|| io::Error::other("native process parent is unavailable"))?;
    Ok(Some(Process { parent, state }))
}

fn control_error(error: io::Error) -> ExecutionError {
    match error.raw_os_error() {
        Some(libc::ENOSYS | libc::EINVAL | libc::EPERM | libc::EACCES) => ExecutionError::Unsupported(
            "this Linux environment cannot pause the complete execution process tree",
        ),
        _ => error.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owned_child_discovery_never_reads_an_unrelated_denied_process() {
        for nested in [false, true] {
            let mut reads = Vec::new();
            let table = read_owned_tree(&[10], |pid| {
                reads.push(pid);
                match pid {
                    10 => Ok(Some(Process { parent: 1, state: b'T' })),
                    11 => Ok(Some(Process { parent: 10, state: b'S' })),
                    12 => Ok(Some(Process { parent: 11, state: b'S' })),
                    _ => Err(control_error(io::Error::from_raw_os_error(libc::EACCES))),
                }
            }, |pid| Ok(Some(match (nested, pid) {
                (true, 10) => vec![11],
                (true, 11) => vec![12],
                _ => Vec::new(),
            }))).unwrap().unwrap();
            let expected = if nested { vec![10, 11, 12] } else { vec![10] };
            assert_eq!(reads, expected);
            assert_eq!(table.keys().copied().collect::<Vec<_>>(), expected);
        }
    }

    #[test]
    fn unavailable_child_lists_do_not_hide_unknown_process_visibility() {
        assert!(read_owned_tree(&[10], |_| Ok(Some(Process { parent: 1, state: b'T' })), |_| Ok(None)).unwrap().is_none());
        let table = read_process_table([10, 99], |pid| {
            if pid == 10 {
                Ok(Some(Process { parent: 1, state: b'T' }))
            } else {
                Err(control_error(io::Error::from_raw_os_error(libc::EACCES)))
            }
        });
        assert!(matches!(table, Err(ExecutionError::Unsupported(_))));
    }
}
