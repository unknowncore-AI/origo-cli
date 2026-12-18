//! Suspend only processes belonging to our retained JobObject. Thread handles
//! pin identity and record exactly one suspend-count increment for each owner.
use crate::{ExecutionError, Result};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{OsStr, OsString},
    io,
    mem::{size_of, zeroed},
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    ptr::{null, null_mut},
    sync::Mutex,
};
use windows_sys::Win32::{
    Foundation::{
        ERROR_INVALID_PARAMETER, ERROR_MORE_DATA, ERROR_NO_MORE_FILES, HANDLE,
        INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
    },
    System::{
        Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
        },
        JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, IsProcessInJob,
            JobObjectBasicProcessIdList, JobObjectExtendedLimitInformation,
            QueryInformationJobObject, SetInformationJobObject, TerminateJobObject,
            JOBOBJECT_BASIC_PROCESS_ID_LIST, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        },
        Threading::{
            CreateEventW, GetCurrentProcess, GetProcessIdOfThread, OpenEventW, OpenProcess, OpenThread, ResumeThread,
            SetEvent, SuspendThread, WaitForSingleObject, PROCESS_QUERY_LIMITED_INFORMATION,
            SYNCHRONIZATION_SYNCHRONIZE, THREAD_QUERY_LIMITED_INFORMATION, THREAD_SUSPEND_RESUME,
        },
    },
};

fn raw(handle: &OwnedHandle) -> HANDLE {
    handle.as_raw_handle()
}
fn owned(handle: HANDLE) -> Result<OwnedHandle> {
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error().into());
    }
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}
fn check(value: i32) -> Result<()> {
    if value == 0 {
        Err(io::Error::last_os_error().into())
    } else {
        Ok(())
    }
}

#[derive(Default)]
pub(crate) struct PausedThreads(Mutex<BTreeMap<u32, OwnedHandle>>);

impl PausedThreads {
    pub fn set(&self, job: HANDLE, paused: bool) -> Result<bool> {
        let mut held = self
            .0
            .lock()
            .map_err(|_| io::Error::other("thread pause lock poisoned"))?;
        if !paused {
            let mut error = None;
            held.retain(|_, handle| {
                // Drop only our increment. Other debugger/user suspension is
                // not ours to undo, and a terminated thread needs no resume.
                if unsafe { ResumeThread(raw(handle)) } != u32::MAX {
                    return false;
                }
                let failed = io::Error::last_os_error();
                if unsafe { WaitForSingleObject(raw(handle), 0) } == WAIT_OBJECT_0 {
                    return false;
                }
                error.get_or_insert(failed);
                true
            });
            return match error {
                Some(error) => Err(error.into()),
                None => Ok(true),
            };
        }
        let pids = members(job)?;
        let mut processes = BTreeMap::new();
        for pid in pids {
            let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
            if handle.is_null()
                && io::Error::last_os_error().raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32)
            {
                continue;
            }
            let handle = owned(handle)?;
            let mut belongs = 0;
            check(unsafe { IsProcessInJob(raw(&handle), job, &mut belongs) })?;
            if belongs != 0 {
                processes.insert(pid, handle);
            }
        }
        let snapshot = owned(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) })?;
        let mut entry: THREADENTRY32 = unsafe { zeroed() };
        entry.dwSize = size_of::<THREADENTRY32>() as u32;
        let mut more = unsafe { Thread32First(raw(&snapshot), &mut entry) };
        let mut added = false;
        while more != 0 {
            if processes.contains_key(&entry.th32OwnerProcessID)
                && !held.contains_key(&entry.th32ThreadID)
            {
                let thread = unsafe {
                    OpenThread(
                        THREAD_SUSPEND_RESUME
                            | THREAD_QUERY_LIMITED_INFORMATION
                            | SYNCHRONIZATION_SYNCHRONIZE,
                        0,
                        entry.th32ThreadID,
                    )
                };
                if thread.is_null()
                    && io::Error::last_os_error().raw_os_error()
                        == Some(ERROR_INVALID_PARAMETER as i32)
                {
                    more = unsafe { Thread32Next(raw(&snapshot), &mut entry) };
                    continue;
                }
                let thread = owned(thread)?;
                // Holding the process handle above prevents PID reuse between
                // the Job snapshot and opening this particular thread.
                if unsafe { GetProcessIdOfThread(raw(&thread)) } == entry.th32OwnerProcessID {
                    if unsafe { SuspendThread(raw(&thread)) } == u32::MAX {
                        let failed = io::Error::last_os_error();
                        if unsafe { WaitForSingleObject(raw(&thread), 0) } != WAIT_OBJECT_0 {
                            return Err(failed.into());
                        }
                    } else {
                        held.insert(entry.th32ThreadID, thread);
                        added = true;
                    }
                }
            }
            more = unsafe { Thread32Next(raw(&snapshot), &mut entry) };
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(ERROR_NO_MORE_FILES as i32) {
            return Err(error.into());
        }
        // New children/threads may have appeared during the first pass. The
        // supervisor repeats until a complete pass adds none and membership
        // is unchanged; it keeps reporting pausing during that interval.
        Ok(!added && members(job)? == processes.keys().copied().collect())
    }
}

fn members(job: HANDLE) -> Result<BTreeSet<u32>> {
    let mut capacity = 16;
    loop {
        let bytes = size_of::<JOBOBJECT_BASIC_PROCESS_ID_LIST>() + capacity * size_of::<usize>();
        let mut storage = vec![0usize; bytes.div_ceil(size_of::<usize>())];
        let list = storage
            .as_mut_ptr()
            .cast::<JOBOBJECT_BASIC_PROCESS_ID_LIST>();
        if unsafe {
            QueryInformationJobObject(
                job,
                JobObjectBasicProcessIdList,
                list.cast(),
                bytes as u32,
                null_mut(),
            )
        } == 0
        {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(ERROR_MORE_DATA as i32) {
                capacity *= 2;
                continue;
            }
            return Err(error.into());
        }
        let count = unsafe { (*list).NumberOfProcessIdsInList } as usize;
        let pids = unsafe { std::slice::from_raw_parts((*list).ProcessIdList.as_ptr(), count) };
        return Ok(pids.iter().map(|pid| *pid as u32).collect());
    }
}

pub(crate) struct TerminalJob {
    job: OwnedHandle,
    gate: OwnedHandle,
    event: String,
    paused: PausedThreads,
}

impl TerminalJob {
    pub fn new() -> Result<Self> {
        let job = owned(unsafe { CreateJobObjectW(null(), null()) })?;
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { zeroed() };
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        check(unsafe {
            SetInformationJobObject(
                raw(&job),
                JobObjectExtendedLimitInformation,
                (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        })?;
        let event = format!("Local\\aros-terminal-{}", uuid::Uuid::new_v4().simple());
        let name: Vec<_> = OsStr::new(&event).encode_wide().chain(Some(0)).collect();
        let gate = owned(unsafe { CreateEventW(null(), 1, 0, name.as_ptr()) })?;
        Ok(Self {
            job,
            gate,
            event,
            paused: PausedThreads::default(),
        })
    }
    pub fn wrap(&self, command: &mut portable_pty::CommandBuilder) -> Result<()> {
        let argv = command.get_argv_mut();
        let original = std::mem::take(argv);
        argv.extend([
            std::env::current_exe()?.into_os_string(),
            "--terminal-child".into(),
            self.event.clone().into(),
            "--".into(),
        ]);
        argv.extend(original);
        Ok(())
    }
    pub fn admit(&self, child: HANDLE) -> Result<()> {
        check(unsafe { AssignProcessToJobObject(raw(&self.job), child) })?;
        check(unsafe { SetEvent(raw(&self.gate)) })
    }
    pub fn suspend(&self, paused: bool) -> Result<bool> {
        self.paused.set(raw(&self.job), paused)
    }
    pub fn terminate(&self) -> Result<()> {
        check(unsafe { TerminateJobObject(raw(&self.job), 1) })
    }
}

/// The gated wrapper cannot create a child before the supervisor attaches it
/// to its owned JobObject. A lost pre-admission supervisor leaves no computation.
pub fn run_terminal_child(event: &OsStr, argv: &[OsString]) -> Result<i32> {
    super::control::remove_debug_privilege(unsafe { GetCurrentProcess() })?;
    let name: Vec<_> = event.encode_wide().chain(Some(0)).collect();
    let gate = owned(unsafe { OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, 0, name.as_ptr()) })?;
    if unsafe { WaitForSingleObject(raw(&gate), 30_000) } != WAIT_OBJECT_0 {
        return Err(ExecutionError::Unsupported(
            "terminal launch admission was not received",
        ));
    }
    let (program, args) = argv.split_first().ok_or(ExecutionError::EmptyCommand)?;
    let status = std::process::Command::new(program).args(args).status()?;
    Ok(status.code().unwrap_or(1))
}
