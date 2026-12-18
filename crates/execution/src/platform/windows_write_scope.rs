//! Native scoped launches inside the existing pipe/ConPTY process and Job
//! Object. Run write scopes use PSEC. The separate legacy WRITE_RESTRICTED
//! entry retains its original token and ACL behavior; it is not a fallback.
use super::*;
use windows_sys::Win32::{
    Foundation::{DuplicateHandle, LocalFree, DUPLICATE_SAME_ACCESS, GENERIC_ALL},
    Security::{
        Authorization::{
            ConvertStringSidToSidW, GetNamedSecurityInfoW, SetEntriesInAclW, SetNamedSecurityInfoW,
            EXPLICIT_ACCESS_W, GRANT_ACCESS, REVOKE_ACCESS, SE_FILE_OBJECT, TRUSTEE_IS_SID,
            TRUSTEE_IS_UNKNOWN, TRUSTEE_W,
        },
        CreateRestrictedToken, GetTokenInformation, SetTokenInformation, TokenDefaultDacl, ACL,
        CONTAINER_INHERIT_ACE, DACL_SECURITY_INFORMATION, DISABLE_MAX_PRIVILEGE, LUA_TOKEN,
        OBJECT_INHERIT_ACE, PSID, SID_AND_ATTRIBUTES, TOKEN_ADJUST_DEFAULT, TOKEN_ASSIGN_PRIMARY,
        TOKEN_DEFAULT_DACL, TOKEN_DUPLICATE, TOKEN_IMPERSONATE, TOKEN_QUERY, WRITE_RESTRICTED,
    },
    Storage::FileSystem::FILE_ALL_ACCESS,
    System::{
        Console::{GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE},
        RemoteDesktop::ProcessIdToSessionId,
        Threading::{CreateProcessAsUserW, GetCurrentProcess, GetCurrentProcessId, OpenProcessToken},
    },
};

struct LocalAllocation(*mut c_void);
impl Drop for LocalAllocation {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                LocalFree(self.0);
            }
        }
    }
}
fn context<T>(stage: &str, result: Result<T>) -> Result<T> {
    result.map_err(|error| io::Error::other(format!("Windows write_scope {stage}: {error}")).into())
}
fn checked_at(stage: &str, value: i32) -> Result<()> {
    context(stage, checked(value))
}
fn status(value: u32) -> Result<()> {
    if value == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(value as i32).into())
    }
}
fn entry(sid: PSID, mode: i32, permissions: u32, inheritance: u32) -> EXPLICIT_ACCESS_W {
    EXPLICIT_ACCESS_W {
        grfAccessPermissions: permissions,
        grfAccessMode: mode,
        grfInheritance: inheritance,
        Trustee: TRUSTEE_W {
            pMultipleTrustee: null_mut(),
            MultipleTrusteeOperation: 0,
            TrusteeForm: TRUSTEE_IS_SID,
            TrusteeType: TRUSTEE_IS_UNKNOWN,
            ptstrName: sid.cast(),
        },
    }
}

struct WritableTrees {
    sid: LocalAllocation,
    roots: Vec<PathBuf>,
}
impl WritableTrees {
    fn grant(roots: &[PathBuf]) -> Result<Self> {
        let id = uuid::Uuid::new_v4();
        let parts: Vec<u32> = id
            .as_bytes()
            .chunks_exact(4)
            .map(|part| u32::from_le_bytes(part.try_into().unwrap()))
            .collect();
        // Use a fresh ordinary NT-authority SID. AppContainer capability SIDs
        // (S-1-15-3) are rejected by CreateRestrictedToken on native Windows;
        // no account is created and this UUID-derived identity is never reused.
        let text = wide_z(OsStr::new(&format!(
            "S-1-5-21-{}-{}-{}-{}",
            parts[0], parts[1], parts[2], parts[3]
        )))?;
        let mut sid = null_mut();
        checked_at("ConvertStringSidToSidW", unsafe {
            ConvertStringSidToSidW(text.as_ptr(), &mut sid)
        })?;
        let mut tree = Self {
            sid: LocalAllocation(sid),
            roots: Vec::new(),
        };
        for root in roots {
            // The owner already resolved workspace-relative roots; check again
            // in this child before changing ACLs. Junctions cannot redirect it.
            if !root.is_absolute() || std::fs::canonicalize(root)? != *root || !root.is_dir() {
                return Err(crate::backends::invalid(
                    "Windows write_scope root changed identity",
                ));
            }
            tree.change(root, GRANT_ACCESS)?;
            tree.roots.push(root.clone());
        }
        Ok(tree)
    }
    fn change(&self, root: &Path, mode: i32) -> Result<()> {
        let _lock = lock_directory(root)?;
        let path = wide_z(root.as_os_str())?;
        let mut descriptor = null_mut();
        let mut acl = null_mut();
        status(unsafe {
            GetNamedSecurityInfoW(
                path.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                &mut acl,
                null_mut(),
                &mut descriptor,
            )
        })?;
        let _descriptor = LocalAllocation(descriptor);
        let value = entry(
            self.sid.0,
            mode,
            FILE_ALL_ACCESS,
            CONTAINER_INHERIT_ACE | OBJECT_INHERIT_ACE,
        );
        let mut next = null_mut();
        status(unsafe { SetEntriesInAclW(1, &value, acl, &mut next) })?;
        let _next = LocalAllocation(next.cast());
        status(unsafe {
            SetNamedSecurityInfoW(
                path.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                next,
                null(),
            )
        })
    }
    fn token(&self) -> Result<OwnedHandle> {
        let mut current = null_mut();
        checked_at("OpenProcessToken", unsafe {
            OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_DUPLICATE
                    | TOKEN_QUERY
                    | TOKEN_ASSIGN_PRIMARY
                    | TOKEN_ADJUST_DEFAULT
                    | TOKEN_IMPERSONATE,
                &mut current,
            )
        })?;
        let current = owned(current)?;
        let sid = SID_AND_ATTRIBUTES {
            Sid: self.sid.0,
            Attributes: 0,
        };
        let mut restricted = null_mut();
        checked_at("CreateRestrictedToken", unsafe {
            CreateRestrictedToken(
                raw(&current),
                DISABLE_MAX_PRIVILEGE | LUA_TOKEN | WRITE_RESTRICTED,
                0,
                null(),
                0,
                null(),
                1,
                &sid,
                &mut restricted,
            )
        })?;
        let restricted = owned(restricted)?;

        // Runtime-created process/thread/synchronization objects need a DACL
        // that satisfies the same restricting SID, without granting it access
        // to any pre-existing outside filesystem or registry object.
        let mut bytes = 0;
        unsafe {
            GetTokenInformation(
                raw(&restricted),
                TokenDefaultDacl,
                null_mut(),
                0,
                &mut bytes,
            );
        }
        if bytes == 0 {
            return Err(io::Error::last_os_error().into());
        }
        let mut buffer = vec![0usize; (bytes as usize).div_ceil(size_of::<usize>())];
        checked_at("GetTokenInformation", unsafe {
            GetTokenInformation(
                raw(&restricted),
                TokenDefaultDacl,
                buffer.as_mut_ptr().cast(),
                bytes,
                &mut bytes,
            )
        })?;
        let original = unsafe { &*buffer.as_ptr().cast::<TOKEN_DEFAULT_DACL>() };
        let value = entry(self.sid.0, GRANT_ACCESS, GENERIC_ALL, 0);
        let mut next: *mut ACL = null_mut();
        status(unsafe { SetEntriesInAclW(1, &value, original.DefaultDacl, &mut next) })?;
        let _next = LocalAllocation(next.cast());
        let default = TOKEN_DEFAULT_DACL { DefaultDacl: next };
        checked_at("SetTokenInformation", unsafe {
            SetTokenInformation(
                raw(&restricted),
                TokenDefaultDacl,
                (&default as *const TOKEN_DEFAULT_DACL).cast(),
                size_of::<TOKEN_DEFAULT_DACL>() as u32,
            )
        })?;
        Ok(restricted)
    }
}
impl Drop for WritableTrees {
    fn drop(&mut self) {
        // Revoke only our fresh SID; preserve concurrent ACL edits and other
        // active scope grants. A crash leaves an inert SID that is never reused.
        for root in self.roots.iter().rev() {
            let _ = self.change(root, REVOKE_ACCESS);
        }
    }
}

pub(crate) fn launch(roots: &[PathBuf], argv: &[OsString]) -> Result<i32> {
    launch_inner(roots, argv, None, &[], false)
}

pub(crate) fn launch_psec(read_roots: &[PathBuf], roots: &[PathBuf], denied_roots: &[PathBuf], argv: &[OsString], terminal: bool) -> Result<i32> {
    launch_inner(roots, argv, Some(read_roots), denied_roots, terminal)
}

fn launch_inner(roots: &[PathBuf], argv: &[OsString], read_roots: Option<&[PathBuf]>, denied_roots: &[PathBuf], terminal: bool) -> Result<i32> {
    let program = argv.first().ok_or(crate::ExecutionError::EmptyCommand)?;
    let psec = read_roots.map(|reads| super::psec::create(reads, roots, denied_roots)).transpose()?;
    let grants = if psec.is_none() {
        Some(context("grant writable ACLs", WritableTrees::grant(roots))?)
    } else {
        None
    };
    let token = grants.as_ref().map(|grants| context("create token", grants.token())).transpose()?;
    let mut command = Command::new(program);
    command
        .args(&argv[1..])
        .current_dir(std::env::current_dir()?)
        .env_clear()
        .envs(std::env::vars_os());
    if psec.is_some() {
        // PSEC process creation requires SYSTEMROOT and LOCALAPPDATA even
        // before the workload starts (MXC launch_diagnostics.rs). Execution
        // already retains SystemRoot, but does not inherit the host profile.
        // Keep the default application state inside the selected write root;
        // a read-only invocation still receives a path without gaining writes.
        if environment(&command, "SystemRoot").is_none() {
            return Err(crate::backends::invalid(
                "Windows PSEC process environment is missing SystemRoot",
            ));
        }
        if environment(&command, "LOCALAPPDATA").is_none() {
            let path = roots
                .first()
                .map(PathBuf::as_path)
                .unwrap_or_else(|| command.get_current_dir().unwrap());
            command.env("LOCALAPPDATA", command_path(path));
        }
    }
    let program = resolve_program(&command)?;
    let application = wide_z(program.as_os_str())?;
    let mut command_line = command_line(&program, &command)?;
    let environment = environment_block(&command)?;
    let cwd = wide_z(command_path(command.get_current_dir().unwrap()).as_os_str())?;

    // Duplicate exactly the three incoming handles. ConPTY handles remain the
    // same terminal endpoints; pipe executions retain the existing supervisor.
    let mut inherited = Vec::new();
    let mut owned_handles = Vec::new();
    for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        let input = unsafe { GetStdHandle(which) };
        let mut handle = null_mut();
        checked_at("DuplicateHandle", unsafe {
            DuplicateHandle(
                GetCurrentProcess(),
                input,
                GetCurrentProcess(),
                &mut handle,
                0,
                1,
                DUPLICATE_SAME_ACCESS,
            )
        })?;
        let handle = owned(handle)?;
        inherited.push(raw(&handle));
        owned_handles.push(handle);
    }
    let mut attributes = context("initialize process attributes", Attributes::new(1 + u32::from(psec.is_some())))?;
    context(
        "set inherited handle list",
        attributes.set(PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize, &mut inherited),
    )?;
    let mut security_environment = [psec.as_ref().map_or(null_mut(), |environment| environment.handle)];
    if psec.is_some() {
        context("set PSEC filesystem policy", attributes.set(
            super::psec::ATTRIBUTE_SECURITY_ENVIRONMENT, &mut security_environment,
        ))?;
    }
    let mut startup: STARTUPINFOEXW = unsafe { zeroed() };
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup.StartupInfo.hStdInput = inherited[0];
    startup.StartupInfo.hStdOutput = inherited[1];
    startup.StartupInfo.hStdError = inherited[2];
    startup.lpAttributeList = attributes.pointer;
    // The execution owner supplies the actual I/O mode. A piped helper must
    // not open a new desktop console for its child; a terminal child must keep
    // the live ConPTY connection. Console HWND presence cannot distinguish them.
    let flags = EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT
        | if psec.is_some() && !terminal { CREATE_NO_WINDOW } else { 0 };
    let mut process: PROCESS_INFORMATION = unsafe { zeroed() };
    if let Some(token) = &token {
        checked_at("CreateProcessAsUserW", unsafe { CreateProcessAsUserW(
            raw(token),
            application.as_ptr(),
            command_line.as_mut_ptr(),
            null(),
            null(),
            1,
            flags,
            environment.as_ptr().cast(),
            cwd.as_ptr(),
            &startup.StartupInfo,
            &mut process,
        ) })?;
    } else {
        checked_at("CreateProcessW(PSEC)", unsafe { CreateProcessW(
            application.as_ptr(),
            command_line.as_mut_ptr(),
            null(),
            null(),
            1,
            flags,
            environment.as_ptr().cast(),
            cwd.as_ptr(),
            &startup.StartupInfo,
            &mut process,
        ) })?;
    }
    let process_handle = owned(process.hProcess)?;
    let initial_thread = owned(process.hThread)?;
    drop(initial_thread);
    // No BREAKAWAY flag: inherit the existing outer Job Object. This helper
    // has no ledger or independent background lifecycle and waits for its child.
    if unsafe { WaitForSingleObject(raw(&process_handle), INFINITE) } != WAIT_OBJECT_0 {
        return Err(io::Error::last_os_error().into());
    }
    let mut exit = 0;
    checked_at("GetExitCodeProcess", unsafe {
        GetExitCodeProcess(raw(&process_handle), &mut exit)
    })?;
    if psec.is_some() && exit == 0xc000_0142 {
        let mut session = u32::MAX;
        if unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session) } != 0 && session == 0 {
            // Keep the actual status/output. The code alone does not identify
            // a DLL, but Session 0 is a known PSEC/USER32 compatibility limit.
            eprintln!(
                "Windows PSEC workload exited with DLL initialization failure (0xC0000142) in Windows Session 0. \
                 This context has a known USER32 compatibility limitation. \
                 For affected programs, start the Runtime from an interactive Windows user session \
                 or select an already configured execution environment that supports write_scope. \
                 The filesystem write scope has not been relaxed."
            );
        }
    }
    drop(grants);
    Ok(exit as i32)
}
