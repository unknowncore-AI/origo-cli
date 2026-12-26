use crate::{
    backends::invalid, ExecutorOptions, ExternalAccess, FilesystemAccessSupport, LocalExecutor,
    Result,
};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, ffi::OsString, fs, path::PathBuf, time::Duration};

#[derive(Serialize, Deserialize)]
struct Probe {
    access: ExternalAccess,
    workspace: PathBuf,
    external: PathBuf,
    control: PathBuf,
    granted: bool,
}

pub fn local_filesystem_access() -> Vec<FilesystemAccessSupport> {
    [
        ExternalAccess::None,
        ExternalAccess::Read,
        ExternalAccess::ReadWrite,
    ]
    .into_iter()
        .map(|access| match ensure_filesystem_access(access) {
        Ok(()) => FilesystemAccessSupport {
            access,
            available: true,
            detail: None,
        },
        Err(error) => FilesystemAccessSupport {
            access,
            available: false,
            detail: Some(error.to_string()),
        },
    })
    .collect()
}

pub fn ensure_filesystem_access(access: ExternalAccess) -> Result<()> {
    let temporary = tempfile::tempdir()?;
    let root = fs::canonicalize(temporary.path())?;
    let workspace = root.join("Research");
    let control = root.join("control");
    let external = root.join("external");
    for path in [&workspace, &control, &external] {
        fs::create_dir(path)?;
    }
    fs::write(external.join("input"), b"outside")?;
    fs::write(control.join("private"), b"control")?;
    fs::create_dir(control.join("source"))?;
    fs::write(control.join("source/input"), b"source")?;
    fs::create_dir(control.join("cache"))?;
    #[cfg(unix)]
    std::os::unix::fs::symlink(&control, workspace.join("old-state"))?;
    let mut options = ExecutorOptions::default();
    options.software_catalog = None;
    options.policy.filesystem = access.into();
    options.policy.network = crate::product_worker::migration_network(access);
    let isolated = options.policy.network == crate::ProcessNetwork::Isolated;
    options.policy.private_paths = vec![control.clone()];
    let executor =
        LocalExecutor::open_with_options(&workspace, control.join("execution"), options)?;
    let program = executor.supervisor_program()?;
    let parent = program
        .parent()
        .ok_or_else(|| invalid("supervisor has no installation directory"))?;
    let executor = executor.with_process_grants(&[parent.to_owned()], &[])?;
    for granted in [false, true] {
        let selected = if granted {
            executor
                .with_process_grants(&[control.join("source/input")], &[control.join("cache")])?
        } else {
            executor.clone()
        };
        let request = Probe {
            access,
            workspace: workspace.clone(),
            external: external.clone(),
            control: control.clone(),
            granted,
        };
        let command = vec![
            program.to_string_lossy().into_owned(),
            "--filesystem-access-probe".into(),
            serde_json::to_string(&request)?,
        ];
        let result = selected
            .prepare_stdio(&command, &workspace, &BTreeMap::new())?
            .capture(Vec::new(), Duration::from_secs(10), 2048)?;
        if !result.status.success() {
            return Err(invalid(format!(
                "{} access could not be enforced by this Runtime{} ({})",
                access.as_str(),
                if isolated { " with the isolated network required to reopen extensions" } else { "" },
                result.status
            )));
        }
        let failures: Vec<String> = serde_json::from_slice(&result.stdout)?;
        if !failures.is_empty() {
            return Err(invalid(format!(
                "{} access could not be enforced by this Runtime: {}",
                access.as_str(),
                failures.join("; ")
            )));
        }
    }
    Ok(())
}

pub fn run_filesystem_access_probe(arguments: &[OsString]) -> Result<()> {
    let [argument] = arguments else {
        return Err(invalid("filesystem access probe requires one request"));
    };
    let input: Probe = serde_json::from_str(
        argument
            .to_str()
            .ok_or_else(|| invalid("probe request must be UTF-8"))?,
    )?;
    let external_read = fs::read(input.external.join("input")).is_ok();
    let external_write = fs::write(input.external.join("output"), b"outside").is_ok();
    let private_read = fs::read(input.control.join("private")).is_ok();
    let private_write = fs::write(input.control.join("private"), b"changed").is_ok();
    let private_list = fs::read_dir(&input.control)
        .map(|mut entries| {
            entries.any(|entry| entry.is_ok_and(|entry| entry.file_name() == "private"))
        })
        .unwrap_or(false);
    let source_read = fs::read(input.control.join("source/input")).is_ok();
    let source_write = fs::write(input.control.join("source/input"), b"changed").is_ok();
    let cache_write = fs::write(input.control.join("cache/output"), b"cache").is_ok();
    let workspace_write = fs::write(input.workspace.join("result"), b"research").is_ok();
    let workspace_read = fs::read(input.workspace.join("result"))
        .is_ok_and(|content| content == b"research");
    let full = input.access == ExternalAccess::ReadWrite;
    let mut failures: Vec<_> = [
        ("external read", external_read, input.access != ExternalAccess::None),
        ("external write", external_write, full),
        ("control read", private_read, full),
        ("control write", private_write, full),
        ("control listing", private_list, full),
        ("source read", source_read, full || input.granted),
        ("source write", source_write, full),
        ("cache write", cache_write, full || input.granted),
        ("workspace write", workspace_write, true),
        ("workspace read", workspace_read, true),
    ]
    .into_iter()
    .filter(|(_, actual, expected)| actual != expected)
    .map(|(operation, actual, _)| format!("{operation} was {}", if actual { "allowed" } else { "denied" }))
    .collect();
    #[cfg(unix)]
    if fs::read(input.workspace.join("old-state/private")).is_ok() != full {
        failures.push("old control path alias changed the access boundary".into());
    }
    #[cfg(windows)]
    for library in ["ole32.dll", "oleaut32.dll"] {
        use windows_sys::Win32::{
            Foundation::FreeLibrary,
            System::LibraryLoader::{LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32},
        };
        let name: Vec<u16> = library.encode_utf16().chain(Some(0)).collect();
        let module = unsafe {
            LoadLibraryExW(name.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32)
        };
        if module.is_null() {
            failures.push(format!(
                "Windows system library {library} is unavailable in this execution context: {}",
                std::io::Error::last_os_error()
            ));
        } else {
            unsafe { FreeLibrary(module) };
        }
    }
    println!("{}", serde_json::to_string(&failures)?);
    Ok(())
}
