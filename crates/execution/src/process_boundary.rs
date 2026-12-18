use crate::{backends::invalid, FilesystemPolicy, ProcessNetwork, Result, Workspace};
use std::path::{Path, PathBuf};

fn system_read_paths() -> Vec<PathBuf> {
    #[cfg(target_os = "linux")]
    let paths = ["/usr", "/bin", "/sbin", "/lib", "/lib64", "/etc/ld.so.cache", "/etc/ld.so.conf", "/etc/ld.so.conf.d", "/etc/resolv.conf", "/etc/hosts", "/etc/nsswitch.conf", "/etc/ssl", "/etc/ca-certificates", "/etc/alternatives", "/etc/localtime"];
    #[cfg(target_os = "macos")]
    let paths = ["/System", "/usr", "/bin", "/sbin", "/Library/Apple", "/private/etc/hosts", "/private/etc/resolv.conf", "/private/etc/localtime", "/dev/null", "/dev/urandom", "/dev/random", "/dev/tty"];
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    return paths.into_iter().map(PathBuf::from).collect();
    #[cfg(windows)]
    return std::env::var_os("SystemRoot").map(PathBuf::from).into_iter().collect();
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    Vec::new()
}

pub(crate) fn read_roots(workspace: &Workspace) -> Option<Vec<PathBuf>> {
    if matches!(workspace.process_policy.filesystem, FilesystemPolicy::Unrestricted | FilesystemPolicy::ReadOnly) {
        return None;
    }
    let mut roots = grants(workspace).0;
    roots.extend(system_read_paths());
    Some(roots.into_iter().filter_map(|path| std::fs::canonicalize(path).ok()).collect())
}

fn grants(workspace: &Workspace) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let (mut reads, read_write) = match &workspace.process_policy.filesystem {
        FilesystemPolicy::Restricted { read_only, read_write } => (read_only.clone(), read_write.clone()),
        _ => (Vec::new(), Vec::new()),
    };
    reads.extend(read_write.iter().cloned());
    reads.extend(workspace.process_grants.read_only.iter().cloned());
    reads.extend(workspace.process_grants.read_write.iter().cloned());
    reads.push(workspace.root().to_owned());
    let mut writes: Vec<PathBuf> = match &workspace.write_roots {
        Some(roots) => roots.clone(),
        None => read_write
            .iter()
            .cloned()
            .chain([workspace.root().to_owned()])
            .collect(),
    };
    writes.extend(workspace.process_grants.read_write.iter().cloned());
    (reads, writes)
}

#[cfg(target_os = "linux")]
pub(crate) fn argv(
    workspace: &Workspace,
    command: &[String],
    _terminal: bool,
) -> Result<Vec<String>> {
    let mut argv = crate::write_scope::bubblewrap()?;
    argv.extend(
        [
            "--unshare-user",
            "--unshare-pid",
            "--unshare-ipc",
            "--unshare-uts",
            "--die-with-parent",
            "--cap-drop",
            "ALL",
        ]
        .map(str::to_owned),
    );
    if workspace.process_policy.network == ProcessNetwork::Isolated {
        argv.push("--unshare-net".into());
    }
    let (reads, writes) = match &workspace.process_policy.filesystem {
        FilesystemPolicy::Unrestricted => {
            let writable = workspace.write_roots.is_none();
            argv.extend(
                [if writable { "--bind" } else { "--ro-bind" }, "/", "/"].map(str::to_owned),
            );
            let mut writes = workspace.write_roots.clone().unwrap_or_default();
            writes.extend(workspace.process_grants.read_write.iter().cloned());
            (Vec::new(), writes)
        }
        FilesystemPolicy::ReadOnly => {
            argv.extend(["--ro-bind", "/", "/"].map(str::to_owned));
            grants(workspace)
        }
        FilesystemPolicy::Restricted { .. } => {
            for path in system_read_paths() {
                if path.exists() {
                    let path = path_string(&path)?;
                    argv.extend(["--ro-bind".into(), path.clone(), path]);
                }
            }
            grants(workspace)
        }
    };
    argv.extend(["--proc", "/proc", "--dev", "/dev"].map(str::to_owned));
    if matches!(
        workspace.process_policy.filesystem,
        FilesystemPolicy::Restricted { .. }
    ) {
        argv.extend(["--tmpfs", "/tmp"].map(str::to_owned));
    }
    for path in &workspace.process_policy.private_paths {
        if path.is_dir() {
            argv.extend(["--tmpfs".into(), path_string(path)?]);
        } else {
            argv.extend(["--ro-bind".into(), "/dev/null".into(), path_string(path)?]);
        }
    }
    for path in reads {
        let path = path_string(&path)?;
        argv.extend(["--ro-bind".into(), path.clone(), path]);
    }
    for path in writes {
        let path = path_string(&path)?;
        argv.extend(["--bind".into(), path.clone(), path]);
    }
    for alias in workspace.process_aliases.iter() {
        let writable = alias.writable && (workspace.write_roots.is_none() || alias.service);
        argv.extend([
            if writable { "--bind" } else { "--ro-bind" }.into(),
            path_string(&alias.source)?,
            path_string(&alias.target)?,
        ]);
    }
    for path in &workspace.process_policy.private_paths {
        if path.is_dir() {
            argv.extend(["--remount-ro".into(), path_string(path)?]);
        }
    }
    if matches!(
        workspace.process_policy.filesystem,
        FilesystemPolicy::Restricted { .. }
    ) {
        argv.extend(["--remount-ro", "/"].map(str::to_owned));
    }
    argv.push("--".into());
    argv.extend_from_slice(command);
    Ok(argv)
}

#[cfg(target_os = "macos")]
pub(crate) fn argv(
    workspace: &Workspace,
    command: &[String],
    _terminal: bool,
) -> Result<Vec<String>> {
    let mut profile = "(version 1) (allow default)".to_owned();
    if workspace.process_policy.filesystem != FilesystemPolicy::Unrestricted {
        profile.push_str(" (deny file-write*)");
        if matches!(workspace.process_policy.filesystem, FilesystemPolicy::Restricted { .. }) {
            profile.push_str(" (deny file-read*)");
        }
        let (mut reads, writes) = grants(workspace);
        reads.extend(system_read_paths());
        for path in reads {
            profile.push_str(&format!(
                " (allow file-read* (subpath {}))",
                serde_json::to_string(&path_string(&path)?)?
            ));
        }
        for path in writes {
            profile.push_str(&format!(
                " (allow file-write* (subpath {}))",
                serde_json::to_string(&path_string(&path)?)?
            ));
        }
        profile.push_str(" (allow file-write* (literal \"/dev/null\") (literal \"/dev/tty\"))");
    } else if let Some(roots) = &workspace.write_roots {
        profile.push_str(" (deny file-write*) (allow file-write* (literal \"/dev/null\") (literal \"/dev/tty\"))");
        for path in roots {
            profile.push_str(&format!(
                " (allow file-write* (subpath {}))",
                serde_json::to_string(&path_string(path)?)?
            ));
        }
        for path in &workspace.process_grants.read_write {
            profile.push_str(&format!(
                " (allow file-write* (subpath {}))",
                serde_json::to_string(&path_string(path)?)?
            ));
        }
    }
    for path in &workspace.process_policy.private_paths {
        profile.push_str(&format!(" (deny file-read* file-read-metadata file-write* network-bind network-outbound (subpath {}))", serde_json::to_string(&path_string(path)?)?));
    }
    for (paths, operations) in [
        (&workspace.process_grants.read_only, "file-read* file-read-metadata"),
        (&workspace.process_grants.read_write, "file-read* file-read-metadata file-write*"),
    ] {
        for path in paths {
            profile.push_str(&format!(" (allow {operations} (subpath {}))", serde_json::to_string(&path_string(path)?)?));
        }
    }
    if workspace.process_policy.network == ProcessNetwork::Isolated {
        profile.push_str(" (deny network*)");
    }
    let mut argv = vec!["/usr/bin/sandbox-exec".into(), "-p".into(), profile];
    argv.extend_from_slice(command);
    Ok(argv)
}

#[cfg(windows)]
pub(crate) fn argv(
    workspace: &Workspace,
    command: &[String],
    terminal: bool,
) -> Result<Vec<String>> {
    if workspace.process_policy.network == ProcessNetwork::Isolated {
        return Err(crate::ExecutionError::Unsupported(
            "isolated networking in the Windows local process adapter",
        ));
    }
    let (mut reads, writes) = grants(workspace);
    if workspace.process_policy.filesystem == FilesystemPolicy::ReadOnly {
        reads.extend(crate::platform::psec_read_roots(workspace.root())?);
    }
    let system = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .ok_or_else(|| invalid("SystemRoot is required for Windows process isolation"))?;
    reads.push(std::fs::canonicalize(system)?);
    crate::write_scope::windows_argv(&reads, &writes, &workspace.process_policy.private_paths, command, terminal)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub(crate) fn argv(
    _workspace: &Workspace,
    _command: &[String],
    _terminal: bool,
) -> Result<Vec<String>> {
    Err(crate::ExecutionError::Unsupported(
        "process isolation on this operating system",
    ))
}

fn path_string(path: &Path) -> Result<String> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| invalid("process filesystem grants require UTF-8 paths"))
}
