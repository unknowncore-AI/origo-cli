//! Windows 10+ process creation, job lifetime, pipe reads and file replacement.
//! Job membership is a creation attribute: the child cannot run outside its job
//! between CreateProcess and an eventual AssignProcessToJobObject call.

#[path = "windows_write_scope.rs"]
mod write_scope;
pub(crate) use write_scope::launch as launch_write_scoped;
pub(crate) use write_scope::launch_psec as launch_psec_write_scoped;
#[path = "windows_psec.rs"]
mod psec;
pub(crate) use psec::read_roots as psec_read_roots;
#[path = "windows_pause.rs"]
pub(crate) mod windows_pause;
#[path = "windows_control.rs"]
mod control;
pub(crate) use control::protect_current_process;
pub use control::ControlProcessJob;

use crate::{storage, Result};
use std::ffi::{c_void, OsStr, OsString};
use std::fs::File;
use std::io::{self, Read};
use std::marker::PhantomData;
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::{
    SetHandleInformation, ERROR_BROKEN_PIPE, GENERIC_READ, HANDLE, HANDLE_FLAG_INHERIT,
    INVALID_HANDLE_VALUE, WAIT_ABANDONED, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, MoveFileExW, ReplaceFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ,
    FILE_SHARE_WRITE, MOVEFILE_WRITE_THROUGH, OPEN_EXISTING,
};
use windows_sys::Win32::System::JobObjects::{
    CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
    TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows_sys::Win32::System::Pipes::{CreatePipe, PeekNamedPipe};
use windows_sys::Win32::System::Threading::{
    CreateMutexW, CreateProcessW, DeleteProcThreadAttributeList, GetExitCodeProcess,
    InitializeProcThreadAttributeList, ReleaseMutex, ResumeThread, UpdateProcThreadAttribute,
    WaitForSingleObject, CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT,
    EXTENDED_STARTUPINFO_PRESENT, INFINITE, LPPROC_THREAD_ATTRIBUTE_LIST, PROCESS_INFORMATION,
    PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROC_THREAD_ATTRIBUTE_JOB_LIST, STARTF_USESTDHANDLES,
    STARTUPINFOEXW,
};

pub(crate) struct ChildProcess {
    process: OwnedHandle,
    job: OwnedHandle,
    id: u32,
    stdin: Option<File>,
    stdout: Option<Pipe>,
    stderr: Option<Pipe>,
    waited: bool,
    paused_threads: windows_pause::PausedThreads,
}

impl ChildProcess {
    pub(crate) fn spawn(command: &mut Command) -> Result<Self> {
        Self::spawn_inner(command, false)
    }

    pub(crate) fn spawn_with_input(command: &mut Command) -> Result<Self> {
        Self::spawn_inner(command, true)
    }

    fn spawn_inner(command: &mut Command, piped_input: bool) -> Result<Self> {
        let job = owned(unsafe { CreateJobObjectW(null(), null()) })?;
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { zeroed() };
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        checked(unsafe {
            SetInformationJobObject(
                raw(&job),
                JobObjectExtendedLimitInformation,
                (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        })?;

        let (stdout, stdout_write) = pipe()?;
        let (stderr, stderr_write) = pipe()?;
        let (stdin, input) = if piped_input {
            let (reader, writer) = input_pipe()?;
            (reader, Some(writer))
        } else {
            let mut security = inherit_security();
            let null_path = wide_z(OsStr::new("NUL"))?;
            let null = owned(unsafe {
                CreateFileW(
                    null_path.as_ptr(),
                    GENERIC_READ,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    &mut security,
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL,
                    null_mut(),
                )
            })?;
            (null, None)
        };
        let mut jobs = [raw(&job)];
        let mut inherited = [raw(&stdin), raw(&stdout_write), raw(&stderr_write)];
        let mut attributes = Attributes::new(2)?;
        attributes.set(PROC_THREAD_ATTRIBUTE_JOB_LIST as usize, &mut jobs)?;
        attributes.set(PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize, &mut inherited)?;

        let program = resolve_program(command)?;
        let application = wide_z(program.as_os_str())?;
        let mut command_line = command_line(&program, command)?;
        let environment = environment_block(command)?;
        let cwd = command
            .get_current_dir()
            .map(|path| wide_z(command_path(path).as_os_str()))
            .transpose()?;
        let mut startup: STARTUPINFOEXW = unsafe { zeroed() };
        startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        startup.StartupInfo.hStdInput = raw(&stdin);
        startup.StartupInfo.hStdOutput = raw(&stdout_write);
        startup.StartupInfo.hStdError = raw(&stderr_write);
        startup.lpAttributeList = attributes.pointer;
        let mut information: PROCESS_INFORMATION = unsafe { zeroed() };
        checked(unsafe {
            CreateProcessW(
                application.as_ptr(),
                command_line.as_mut_ptr(),
                null(),
                null(),
                1,
                EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW | CREATE_SUSPENDED,
                environment.as_ptr().cast::<c_void>(),
                cwd.as_ref().map_or(null(), |value| value.as_ptr()),
                &startup.StartupInfo,
                &mut information,
            )
        })?;
        // Both returned handles are valid after successful CreateProcessW.
        let process = unsafe { OwnedHandle::from_raw_handle(information.hProcess) };
        let initial_thread = unsafe { OwnedHandle::from_raw_handle(information.hThread) };
        // Apply the task privilege boundary before any user command can run.
        // On error, the retained KILL_ON_JOB_CLOSE handle reaps this child.
        control::remove_debug_privilege(raw(&process))?;
        if unsafe { ResumeThread(raw(&initial_thread)) } == u32::MAX {
            return Err(io::Error::last_os_error().into());
        }
        drop(initial_thread);
        Ok(Self {
            process,
            job,
            id: information.dwProcessId,
            stdin: input,
            stdout: Some(stdout),
            stderr: Some(stderr),
            waited: false,
            paused_threads: windows_pause::PausedThreads::default(),
        })
    }

    pub(crate) fn id(&self) -> u32 {
        self.id
    }

    pub(crate) fn suspend(&self, paused: bool) -> Result<bool> {
        self.paused_threads.set(raw(&self.job), paused)
    }
    pub(crate) fn take_stdin(&mut self) -> Result<File> {
        Ok(self.stdin.take().expect("stdin was piped"))
    }
    pub(crate) fn take_stdout(&mut self) -> Result<Pipe> {
        Ok(self.stdout.take().expect("stdout was piped"))
    }
    pub(crate) fn take_stderr(&mut self) -> Result<Pipe> {
        Ok(self.stderr.take().expect("stderr was piped"))
    }

    pub(crate) fn exited(&mut self) -> Result<bool> {
        match unsafe { WaitForSingleObject(raw(&self.process), 0) } {
            WAIT_OBJECT_0 => Ok(true),
            WAIT_TIMEOUT => Ok(false),
            _ => Err(io::Error::last_os_error().into()),
        }
    }

    pub(crate) fn terminate(&self, _force: bool) -> Result<()> {
        // Arbitrary GUI/console commands have no common cooperative TERM signal.
        // Both cancellation and escalation terminate this exact job handle.
        checked(unsafe { TerminateJobObject(raw(&self.job), 1) })
    }

    pub(crate) fn wait(&mut self) -> Result<ExitStatus> {
        if unsafe { WaitForSingleObject(raw(&self.process), INFINITE) } != WAIT_OBJECT_0 {
            return Err(io::Error::last_os_error().into());
        }
        let mut code = 0;
        checked(unsafe { GetExitCodeProcess(raw(&self.process), &mut code) })?;
        self.waited = true;
        Ok(ExitStatus::from_raw(code))
    }
}

impl Drop for ChildProcess {
    fn drop(&mut self) {
        if !self.waited {
            let _ = self.terminate(true);
            let _ = self.wait();
        }
        // The noninherited job handle has KILL_ON_JOB_CLOSE, including when the
        // host exits unexpectedly. It is never transferred to another owner.
    }
}

pub(crate) struct Pipe(File);
impl Read for Pipe {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        let mut available = 0;
        let ok = unsafe {
            PeekNamedPipe(
                self.0.as_raw_handle(),
                null_mut(),
                0,
                null_mut(),
                &mut available,
                null_mut(),
            )
        };
        if ok == 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(ERROR_BROKEN_PIPE as i32) {
                return Ok(0);
            }
            return Err(error);
        }
        if available == 0 {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        // There is one reader and no concurrent I/O on this handle. Reading
        // only the already available bytes never waits for another child write.
        let count = buffer.len().min(available as usize);
        self.0.read(&mut buffer[..count])
    }
}

fn pipe() -> Result<(Pipe, OwnedHandle)> {
    let mut read_handle = null_mut();
    let mut write_handle = null_mut();
    let mut security = inherit_security();
    checked(unsafe { CreatePipe(&mut read_handle, &mut write_handle, &mut security, 0) })?;
    let reader = owned(read_handle)?;
    let writer = owned(write_handle)?;
    checked(unsafe { SetHandleInformation(raw(&reader), HANDLE_FLAG_INHERIT, 0) })?;
    Ok((Pipe(File::from(reader)), writer))
}

fn input_pipe() -> Result<(OwnedHandle, File)> {
    let mut read_handle = null_mut();
    let mut write_handle = null_mut();
    let mut security = inherit_security();
    checked(unsafe { CreatePipe(&mut read_handle, &mut write_handle, &mut security, 0) })?;
    let reader = owned(read_handle)?;
    let writer = owned(write_handle)?;
    checked(unsafe { SetHandleInformation(raw(&writer), HANDLE_FLAG_INHERIT, 0) })?;
    Ok((reader, File::from(writer)))
}

fn inherit_security() -> SECURITY_ATTRIBUTES {
    SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: null_mut(),
        bInheritHandle: 1,
    }
}

struct Attributes {
    pointer: LPPROC_THREAD_ATTRIBUTE_LIST,
    _storage: Vec<usize>,
}
impl Attributes {
    fn new(count: u32) -> Result<Self> {
        let mut bytes = 0;
        // The sizing call deliberately returns FALSE and sets the required size.
        unsafe {
            InitializeProcThreadAttributeList(null_mut(), count, 0, &mut bytes);
        }
        if bytes == 0 {
            return Err(io::Error::last_os_error().into());
        }
        let mut storage = vec![0usize; bytes.div_ceil(size_of::<usize>())];
        let pointer = storage.as_mut_ptr().cast();
        checked(unsafe { InitializeProcThreadAttributeList(pointer, count, 0, &mut bytes) })?;
        Ok(Self {
            pointer,
            _storage: storage,
        })
    }

    fn set<T>(&mut self, key: usize, values: &mut [T]) -> Result<()> {
        // All value arrays are local to spawn and outlive CreateProcess and the
        // attribute list. The OS reads them only while creating that process.
        checked(unsafe {
            UpdateProcThreadAttribute(
                self.pointer,
                0,
                key,
                values.as_mut_ptr().cast(),
                std::mem::size_of_val(values),
                null_mut(),
                null(),
            )
        })
    }
}
impl Drop for Attributes {
    fn drop(&mut self) {
        unsafe {
            DeleteProcThreadAttributeList(self.pointer);
        }
    }
}

fn raw(handle: &OwnedHandle) -> HANDLE {
    handle.as_raw_handle()
}
fn owned(handle: HANDLE) -> Result<OwnedHandle> {
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error().into());
    }
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}
fn checked(result: i32) -> Result<()> {
    if result == 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

fn wide_z(value: &OsStr) -> io::Result<Vec<u16>> {
    let mut result: Vec<_> = value.encode_wide().collect();
    if result.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "NUL in process or file argument",
        ));
    }
    result.push(0);
    Ok(result)
}

fn environment(command: &Command, name: &str) -> Option<OsString> {
    command.get_envs().find_map(|(key, value)| {
        key.to_string_lossy()
            .eq_ignore_ascii_case(name)
            .then(|| value.map(OsStr::to_os_string))
            .flatten()
    })
}

fn environment_block(command: &Command) -> io::Result<Vec<u16>> {
    let mut variables: Vec<_> = command
        .get_envs()
        .filter_map(|(key, value)| value.map(|value| (key, value)))
        .collect();
    variables.sort_by_cached_key(|(name, _)| name.to_string_lossy().to_uppercase());
    let mut result = Vec::new();
    for (name, value) in variables {
        let key = wide_z(name)?;
        // Windows carries each drive's working directory as =C:=C:\path.
        // Preserve these native entries when forwarding an existing process
        // environment; ordinary names still cannot contain an equals sign.
        let drive_directory = key.len() == 4
            && key[0] == b'=' as u16
            && ((b'A' as u16..=b'Z' as u16).contains(&key[1])
                || (b'a' as u16..=b'z' as u16).contains(&key[1]))
            && key[2] == b':' as u16;
        if key.len() == 1 || (key.contains(&(b'=' as u16)) && !drive_directory) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid environment variable name",
            ));
        }
        result.extend_from_slice(&key[..key.len() - 1]);
        result.push(b'=' as u16);
        result.extend(wide_z(value)?);
    }
    if result.is_empty() {
        result.push(0);
    }
    result.push(0);
    Ok(result)
}

/// Filesystem identities stay canonical internally. At the process boundary,
/// use the ordinary Win32 spelling only after confirming it names the same
/// object; cmd treats verbatim cwd as UNC and .NET Framework rejects verbatim
/// executable locations. Special names that cannot round-trip keep their form.
pub(crate) fn command_path(path: &Path) -> PathBuf {
    use std::path::{Component, Prefix};
    let mut parts = path.components();
    let Some(Component::Prefix(prefix)) = parts.next() else {
        return path.components().collect();
    };
    let mut ordinary = match prefix.kind() {
        Prefix::VerbatimDisk(drive) => PathBuf::from(format!("{}:", drive as char)),
        Prefix::VerbatimUNC(server, share) => {
            let mut value = OsString::from(r"\\");
            value.push(server);
            value.push(r"\");
            value.push(share);
            PathBuf::from(value)
        }
        Prefix::Verbatim(_) => return path.to_owned(),
        _ => return path.components().collect(),
    };
    for part in parts {
        ordinary.push(part.as_os_str());
    }
    match (std::fs::canonicalize(path), std::fs::canonicalize(&ordinary)) {
        (Ok(original), Ok(candidate)) if original == candidate => ordinary,
        _ => path.to_owned(),
    }
}

fn resolve_program(command: &Command) -> io::Result<PathBuf> {
    let requested = Path::new(command.get_program());
    let cwd = match command.get_current_dir() {
        Some(path) => path.to_path_buf(),
        None => std::env::current_dir()?,
    };
    let executable = |path: PathBuf| {
        let path = if path.extension().is_none() {
            path.with_extension("exe")
        } else {
            path
        };
        command_path(&path)
    };
    if requested.is_absolute() {
        return Ok(executable(requested.to_path_buf()));
    }
    if requested.components().count() > 1 {
        return Ok(executable(cwd.join(requested)));
    }
    let mut roots = Vec::new();
    if let Some(path) = environment(command, "PATH") {
        roots.extend(std::env::split_paths(&path));
    }
    if let Some(system) = environment(command, "SystemRoot") {
        roots.push(PathBuf::from(system).join("System32"));
    }
    for root in &roots {
        let root = if root.is_absolute() {
            root.to_owned()
        } else {
            cwd.join(root)
        };
        let path = executable(root.join(requested));
        if path.is_file() {
            return std::fs::canonicalize(path).map(|path| command_path(&path));
        }
    }
    let mut shells = Vec::new();
    for root in &roots {
        let root = if root.is_absolute() { root.to_owned() } else { cwd.join(root) };
        for name in ["cmd.exe", "powershell.exe", "pwsh.exe", "bash.exe", r"WindowsPowerShell\v1.0\powershell.exe"] {
            let path = executable(root.join(name));
            if path.is_file() && !shells.contains(&path) { shells.push(path); }
        }
    }
    let available = if shells.is_empty() { "none found in this execution PATH or System32".into() }
        else { shells.iter().map(|path| path.display().to_string()).collect::<Vec<_>>().join(", ") };
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        format!("Program '{}' was not found on this Windows execution host's PATH. Shell executables found: {available}", requested.display()),
    ))
}

fn quote_argument(value: &OsStr) -> io::Result<Vec<u16>> {
    let value = wide_z(value)?;
    let value = &value[..value.len() - 1];
    if !value.is_empty() && !value.iter().any(|c| matches!(*c, 9 | 10 | 13 | 32 | 34)) {
        return Ok(value.to_vec());
    }
    let mut result = vec![34];
    let mut backslashes = 0;
    for &character in value {
        if character == 92 {
            backslashes += 1;
            continue;
        }
        let count = if character == 34 {
            backslashes * 2 + 1
        } else {
            backslashes
        };
        result.extend(std::iter::repeat_n(92, count));
        result.push(character);
        backslashes = 0;
    }
    result.extend(std::iter::repeat_n(92, backslashes * 2));
    result.push(34);
    Ok(result)
}

fn command_line(program: &Path, command: &Command) -> io::Result<Vec<u16>> {
    let mut result = quote_argument(program.as_os_str())?;
    let args: Vec<_> = command.get_args().collect();
    let is_cmd = program
        .file_name()
        .is_some_and(|name| name.to_string_lossy().eq_ignore_ascii_case("cmd.exe"));
    let script_position = if is_cmd {
        args.iter()
            .position(|arg| {
                let arg = arg.to_string_lossy();
                arg.eq_ignore_ascii_case("/c") || arg.eq_ignore_ascii_case("/k")
            })
            .filter(|position| position + 2 == args.len())
    } else {
        None
    };
    for (index, argument) in args.iter().enumerate() {
        result.push(32);
        if script_position == Some(index)
            && !args
                .iter()
                .any(|arg| arg.to_string_lossy().eq_ignore_ascii_case("/s"))
        {
            result.extend("/S ".encode_utf16());
        }
        if script_position.is_some_and(|position| index == position + 1) {
            // cmd /S /C treats the last argument as shell text, stripping this
            // outer quote pair. CRT backslash-escaping would alter the script.
            let script = wide_z(argument)?;
            result.push(34);
            result.extend_from_slice(&script[..script.len() - 1]);
            result.push(34);
        } else {
            result.extend(quote_argument(argument)?);
        }
    }
    result.push(0);
    Ok(result)
}

/// Windows does not support locking bytes on directory handles. A named kernel
/// mutex serializes local cooperating writers without leaving a lock file among
/// user assets. Ownership is thread-bound and automatically abandoned on crash.
pub(crate) struct DirectoryLock {
    handle: OwnedHandle,
    _same_thread: PhantomData<*mut ()>,
}
impl Drop for DirectoryLock {
    fn drop(&mut self) {
        unsafe {
            ReleaseMutex(raw(&self.handle));
        }
    }
}

pub(crate) fn lock_directory(path: &Path) -> Result<DirectoryLock> {
    let canonical = std::fs::canonicalize(path)?
        .to_string_lossy()
        .to_uppercase();
    let name = wide_z(OsStr::new(&format!(
        "Global\\ArosWorkspaceWrite-{}",
        storage::sha256(canonical.as_bytes())
    )))?;
    let handle = owned(unsafe { CreateMutexW(null(), 0, name.as_ptr()) })?;
    match unsafe { WaitForSingleObject(raw(&handle), INFINITE) } {
        WAIT_OBJECT_0 | WAIT_ABANDONED => Ok(DirectoryLock {
            handle,
            _same_thread: PhantomData,
        }),
        _ => Err(io::Error::last_os_error().into()),
    }
}

pub(crate) fn atomic_replace(temporary: &Path, target: &Path) -> Result<()> {
    let temporary = wide_z(temporary.as_os_str())?;
    let target_wide = wide_z(target.as_os_str())?;
    match std::fs::metadata(target) {
        Ok(_) => checked(unsafe {
            ReplaceFileW(
                target_wide.as_ptr(),
                temporary.as_ptr(),
                null(),
                0,
                null(),
                null(),
            )
        }),
        Err(error) if error.kind() == io::ErrorKind::NotFound => checked(unsafe {
            MoveFileExW(
                temporary.as_ptr(),
                target_wide.as_ptr(),
                MOVEFILE_WRITE_THROUGH,
            )
        }),
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
mod environment_tests {
    use super::*;

    #[test]
    fn missing_program_names_the_program_and_only_shell_files_on_the_execution_path() {
        let temporary = tempfile::tempdir().unwrap();
        let directory = temporary.path().join("shell programs");
        std::fs::create_dir(&directory).unwrap();
        for name in ["cmd.exe", "pwsh.exe"] { std::fs::write(directory.join(name), b"not launched").unwrap(); }
        let mut command = Command::new("bash");
        command.env_clear().env("PATH", &directory);
        let error = resolve_program(&command).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        let message = error.to_string();
        assert!(message.contains("Program 'bash'"));
        assert!(message.contains(&directory.join("cmd.exe").display().to_string()));
        assert!(message.contains(&directory.join("pwsh.exe").display().to_string()));
        assert!(!message.contains("powershell.exe"));
        assert!(!message.contains("bash.exe"));
    }

    #[test]
    fn process_path_conversion_preserves_distinct_special_filenames() {
        let temporary = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temporary.path()).unwrap();
        let ordinary = root.join("distinct");
        let special = root.join("distinct.");
        std::fs::write(&ordinary, b"ordinary").unwrap();
        std::fs::write(&special, b"special").unwrap();
        assert_ne!(std::fs::canonicalize(&ordinary).unwrap(), std::fs::canonicalize(&special).unwrap());
        assert_eq!(std::fs::read(command_path(&special)).unwrap(), b"special");
        assert_eq!(std::fs::read(command_path(&ordinary)).unwrap(), b"ordinary");
    }

    #[test]
    fn mixed_separator_cmd_path_keeps_shell_quotes_and_exit_status() {
        let root = std::env::var_os("SystemRoot").unwrap();
        let mixed = PathBuf::from(root).join("System32/cmd.exe");
        let mut command = Command::new(mixed);
        command.args(["/d", "/c", "if \"quoted value\"==\"quoted value\" (exit /b 23) else (exit /b 9)"])
            .env_clear().envs(crate::process::base_environment(Path::new(".")));
        let mut child = ChildProcess::spawn(&mut command).unwrap();
        assert_eq!(child.wait().unwrap().code(), Some(23));
    }

    #[test]
    fn environment_preserves_native_drive_working_directories() {
        let mut command = Command::new("cmd.exe");
        command.env_clear().env("=C:", r"C:\research space").env("PATH", r"C:\Windows");
        let block = environment_block(&command).unwrap();
        let expected: Vec<u16> = "=C:=C:\\research space\0PATH=C:\\Windows\0\0".encode_utf16().collect();
        assert_eq!(block, expected);
        command.env("BAD=NAME", "value");
        assert!(environment_block(&command).is_err());
    }
}
