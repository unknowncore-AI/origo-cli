//! Control services retain their own termination handles. Ordinary commands
//! cannot reopen them for accidental PID-based termination. This does not
//! restrict task processes, their files, or their network access.
use super::*;
use windows_sys::Win32::{
    Foundation::{GetLastError, LocalFree, SetLastError, ERROR_NOT_ALL_ASSIGNED},
    Security::{
        AdjustTokenPrivileges,
        Authorization::{
            ConvertStringSidToSidW, GetSecurityInfo, SetEntriesInAclW, SetSecurityInfo,
            DENY_ACCESS, EXPLICIT_ACCESS_W, GRANT_ACCESS, SE_KERNEL_OBJECT, TRUSTEE_IS_SID,
            TRUSTEE_IS_WELL_KNOWN_GROUP, TRUSTEE_W,
        },
        LookupPrivilegeValueW, DACL_SECURITY_INFORMATION, LUID_AND_ATTRIBUTES,
        SE_PRIVILEGE_REMOVED, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES,
    },
    System::{
        Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
        },
        JobObjects::{AssignProcessToJobObject, JOB_OBJECT_LIMIT_BREAKAWAY_OK},
        Threading::{
            GetCurrentProcess, GetProcessId, GetProcessIdOfThread, OpenProcessToken, OpenThread,
            ResumeThread, TerminateProcess, CREATE_NEW_PROCESS_GROUP, CREATE_SUSPENDED,
            PROCESS_ALL_ACCESS, PROCESS_TERMINATE, THREAD_QUERY_LIMITED_INFORMATION,
            THREAD_SUSPEND_RESUME,
        },
    },
};

struct Allocation(*mut c_void);
impl Drop for Allocation {
    fn drop(&mut self) {
        unsafe {
            LocalFree(self.0);
        }
    }
}

fn status(value: u32) -> Result<()> {
    if value == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(value as i32).into())
    }
}

fn protect(handle: HANDLE) -> Result<()> {
    let mut descriptor = null_mut();
    let mut acl = null_mut();
    status(unsafe {
        GetSecurityInfo(
            handle,
            SE_KERNEL_OBJECT,
            DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            &mut acl,
            null_mut(),
            &mut descriptor,
        )
    })?;
    let _descriptor = Allocation(descriptor);
    let sid_text = wide_z(OsStr::new("S-1-1-0"))?;
    let mut sid = null_mut();
    checked(unsafe { ConvertStringSidToSidW(sid_text.as_ptr(), &mut sid) })?;
    let _sid = Allocation(sid);
    let entry = |permissions, mode| EXPLICIT_ACCESS_W {
        grfAccessPermissions: permissions,
        grfAccessMode: mode,
        grfInheritance: 0,
        Trustee: TRUSTEE_W {
            pMultipleTrustee: null_mut(),
            MultipleTrusteeOperation: 0,
            TrusteeForm: TRUSTEE_IS_SID,
            TrusteeType: TRUSTEE_IS_WELL_KNOWN_GROUP,
            ptstrName: sid.cast(),
        },
    };
    let entries = [
        entry(PROCESS_TERMINATE, DENY_ACCESS),
        entry(PROCESS_ALL_ACCESS, GRANT_ACCESS),
    ];
    // A null DACL grants all rights. Preserve that meaning for rights other
    // than termination; a non-null DACL keeps all its existing entries.
    let count = if acl.is_null() { 2 } else { 1 };
    let mut next = null_mut();
    status(unsafe { SetEntriesInAclW(count, entries.as_ptr(), acl, &mut next) })?;
    let _next = Allocation(next.cast());
    status(unsafe {
        SetSecurityInfo(
            handle,
            SE_KERNEL_OBJECT,
            DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            next,
            null(),
        )
    })
}

pub fn protect_current_process() -> Result<()> {
    protect(unsafe { GetCurrentProcess() })
}

/// A task launched from an elevated Desktop must not inherit the privilege
/// that bypasses process ACLs. Keep its user/groups and all other privileges;
/// this changes neither its filesystem/network access nor owned child handles.
pub(super) fn remove_debug_privilege(process: HANDLE) -> Result<()> {
    let mut token = null_mut();
    checked(unsafe { OpenProcessToken(process, TOKEN_ADJUST_PRIVILEGES, &mut token) })?;
    let token = owned(token)?;
    let name = wide_z(OsStr::new("SeDebugPrivilege"))?;
    let mut luid = unsafe { zeroed() };
    checked(unsafe { LookupPrivilegeValueW(null(), name.as_ptr(), &mut luid) })?;
    let privileges = TOKEN_PRIVILEGES {
        PrivilegeCount: 1,
        Privileges: [LUID_AND_ATTRIBUTES {
            Luid: luid,
            Attributes: SE_PRIVILEGE_REMOVED,
        }],
    };
    unsafe {
        SetLastError(0);
    }
    checked(unsafe {
        AdjustTokenPrivileges(raw(&token), 0, &privileges, 0, null_mut(), null_mut())
    })?;
    let error = unsafe { GetLastError() };
    // Ordinary user tokens do not carry SeDebugPrivilege in the first place.
    if error == ERROR_NOT_ALL_ASSIGNED {
        Ok(())
    } else {
        status(error)
    }
}

/// Owns one service's complete process tree, including a Python venv launcher
/// and its interpreter. Background execution supervisors explicitly break away
/// through their existing launch path; ordinary descendants remain owned here.
pub struct ControlProcessJob(OwnedHandle);

impl ControlProcessJob {
    pub fn prepare(command: &mut Command) -> Result<Self> {
        use std::os::windows::process::CommandExt;
        let job = owned(unsafe { CreateJobObjectW(null(), null()) })?;
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { zeroed() };
        limits.BasicLimitInformation.LimitFlags =
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK;
        checked(unsafe {
            SetInformationJobObject(
                raw(&job),
                JobObjectExtendedLimitInformation,
                (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        })?;
        // Do not let a launcher create its interpreter before tree ownership
        // and the launcher's process ACL are installed.
        command.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_SUSPENDED);
        Ok(Self(job))
    }

    pub fn start(&self, child: &impl AsRawHandle) -> Result<()> {
        let handle = child.as_raw_handle();
        let result = (|| {
            checked(unsafe { AssignProcessToJobObject(raw(&self.0), handle) })?;
            protect(handle)?;
            resume_initial_thread(handle)
        })();
        if result.is_err() {
            // This is the retained creation handle, never a PID lookup. A
            // failed admission must not leave a suspended service behind.
            unsafe {
                TerminateProcess(handle, 1);
            }
        }
        result
    }

    pub fn terminate(&self) -> Result<()> {
        checked(unsafe { TerminateJobObject(raw(&self.0), 1) })
    }
}

fn resume_initial_thread(process: HANDLE) -> Result<()> {
    let pid = unsafe { GetProcessId(process) };
    if pid == 0 {
        return Err(io::Error::last_os_error().into());
    }
    let snapshot = owned(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) })?;
    let mut thread: THREADENTRY32 = unsafe { zeroed() };
    thread.dwSize = size_of::<THREADENTRY32>() as u32;
    let mut found = unsafe { Thread32First(raw(&snapshot), &mut thread) };
    while found != 0 {
        if thread.th32OwnerProcessID == pid {
            let handle = owned(unsafe {
                OpenThread(
                    THREAD_SUSPEND_RESUME | THREAD_QUERY_LIMITED_INFORMATION,
                    0,
                    thread.th32ThreadID,
                )
            })?;
            if unsafe { GetProcessIdOfThread(raw(&handle)) } != pid {
                return Err(io::Error::other("service startup thread changed owner").into());
            }
            if unsafe { ResumeThread(raw(&handle)) } == u32::MAX {
                return Err(io::Error::last_os_error().into());
            }
            return Ok(());
        }
        found = unsafe { Thread32Next(raw(&snapshot), &mut thread) };
    }
    Err(io::Error::other("suspended service has no initial thread").into())
}
