use super::{platform, Result, UpArgs};
use serde::{Deserialize, Serialize};
use std::{
    env, fs,
    net::TcpListener,
    path::{Path, PathBuf},
    process::Command,
};

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Config {
    #[serde(default = "personal_user_id")]
    pub personal_user_id: String,
    #[serde(default)]
    pub runtime_root: Option<PathBuf>,
    pub instance_id: String,
    pub data_dir: PathBuf,
    pub workspace: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_identity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_access: Option<aros_protocol::ExternalAccess>,
    pub host_binary: PathBuf,
    #[serde(default)]
    pub execution_supervisor: Option<PathBuf>,
    pub python: PathBuf,
    pub python_paths: Vec<PathBuf>,
    pub universe: Option<PathBuf>,
    pub host_port: u16,
    pub research_port: u16,
    pub startup_timeout_secs: u64,
}

fn personal_user_id() -> String {
    "local".into()
}

pub(super) fn selected_data_dir(explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(path) = explicit {
        return Ok(std::path::absolute(path)?);
    }
    let xdg = env::var_os("XDG_STATE_HOME").map(PathBuf::from);
    if let Some(root) = xdg.as_ref().filter(|path| path.is_absolute()) {
        return Ok(root.join("origo-cli"));
    }
    let default = env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .map(|home| home.join(".local/state/origo-cli"));
    if let Some(relative) = xdg {
        // Earlier releases resolved invalid XDG paths against the command's directory.
        let old = std::path::absolute(relative.join("origo-cli"))?;
        if old.join("service/config.json").try_exists()?
            || old.join(aros_state_layout::RELOCATION_FILE).try_exists()?
        {
            if default.as_deref().map(directory).transpose()? != Some(directory(&old)?) {
                return Err(format!(
                    "Found earlier research data at {}. Use --data-dir with this path or set XDG_STATE_HOME to an absolute directory.",
                    old.display()
                ).into());
            }
        } else {
            super::Binding::for_paths(&[&old])?.verify(&old, None)?;
        }
    }
    default.ok_or_else(|| "Set --data-dir to store research state.".into())
}

pub(super) fn directory(path: &Path) -> Result<PathBuf> {
    for parent in path.ancestors() {
        let mut resolved = match fs::canonicalize(parent) {
            Ok(root) => root,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        for part in path.strip_prefix(parent)?.components() {
            match part {
                std::path::Component::ParentDir => {
                    resolved.pop();
                }
                _ => {
                    resolved.push(part);
                    // A parent component can bring a missing suffix back onto an existing link.
                    if resolved.try_exists()? {
                        resolved = fs::canonicalize(&resolved)?;
                    }
                }
            }
        }
        return Ok(resolved);
    }
    Err(format!("Could not open the parent directory of {}", path.display()).into())
}

pub(super) fn default_workspace(data_dir: &Path) -> Result<PathBuf> {
    Ok(data_dir.join("workspace"))
}

pub(super) fn prepare_workspace(config: &Config) -> Result<()> {
    if ![
        "Extensions",
        "Skills",
        "MCP",
        "Plugins",
        "System/state/extensions",
    ]
    .iter()
    .any(|path| config.workspace.join(path).exists())
    {
        return Ok(());
    }
    let output = aros_execution::ProductPythonConfig {
        python: config.python.clone(),
        python_paths: config.python_paths.clone(),
    }
    .migrate_workspace(
        &config.workspace,
        config
            .external_access
            .unwrap_or(aros_protocol::ExternalAccess::ReadWrite),
    )?;
    if !output.status.success() {
        return Err(format!(
            "Could not prepare workspace extensions ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )
        .into());
    }
    Ok(())
}

pub(super) fn absolute(path: &Path) -> Result<PathBuf> {
    if path.exists() {
        return Ok(fs::canonicalize(path)?);
    }
    Ok(if path.is_absolute() {
        path.to_owned()
    } else {
        env::current_dir()?.join(path)
    })
}

fn executable(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if fs::metadata(path)
            .map(|meta| meta.permissions().mode() & 0o111 == 0)
            .unwrap_or(true)
        {
            return false;
        }
    }
    true
}

fn candidates(name: &Path) -> Vec<PathBuf> {
    #[cfg(windows)]
    {
        if name.extension().is_none() {
            return vec![name.with_extension("exe"), name.to_owned()];
        }
    }
    vec![name.to_owned()]
}

fn locate_program(path: &Path) -> Result<PathBuf> {
    let paths = if path.components().count() > 1 || path.is_absolute() {
        candidates(path)
    } else {
        env::split_paths(&env::var_os("PATH").unwrap_or_default())
            .flat_map(|root| candidates(&root.join(path)))
            .collect()
    };
    paths
        .into_iter()
        .find(|path| executable(path))
        .map(|path| {
            Ok(if path.is_absolute() {
                path
            } else {
                env::current_dir()?.join(path)
            })
        })
        .unwrap_or_else(|| Err(format!("Executable not found: {}", path.display()).into()))
}

pub(super) fn find_program(path: &Path) -> Result<PathBuf> {
    Ok(fs::canonicalize(locate_program(path)?)?)
}

fn python_probe(python: &Path, paths: &[PathBuf]) -> Result<std::process::Output> {
    let mut probe = Command::new(python);
    probe.args(["-c", "import runpy, sys; assert sys.version_info >= (3, 11), 'Python 3.11 or later is required'; import aros_protocol, aros_extensions, aros_research.maintenance; sys.argv = ['aros_research', '--help']; runpy.run_module('aros_research', run_name='__main__')"]);
    python_environment(&mut probe, paths)?;
    platform::quiet_probe(&mut probe);
    Ok(probe.output()?)
}

pub(super) fn adjacent(name: &str) -> Option<PathBuf> {
    let parent = env::current_exe().ok()?.parent()?.to_owned();
    candidates(&parent.join(name))
        .into_iter()
        .find(|path| executable(path))
}

fn repository_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Ok(exe) = env::current_exe() {
        roots.extend(exe.ancestors().skip(1).take(5).map(Path::to_owned));
    }
    if let Ok(cwd) = env::current_dir() {
        roots.extend(cwd.ancestors().take(4).map(Path::to_owned));
    }
    roots
}

fn source_paths(package_directory: &Path) -> Result<Vec<PathBuf>> {
    let mut paths = vec![fs::canonicalize(package_directory)?];
    for (directory, marker) in [
        ("contracts/generated/python", "aros_protocol.py"),
        ("extensions", "aros_extensions/__init__.py"),
    ] {
        if let Some(companion) = package_directory
            .ancestors()
            .take(4)
            .map(|ancestor| ancestor.join(directory))
            .find(|candidate| candidate.join(marker).is_file())
        {
            paths.push(fs::canonicalize(companion)?);
        }
    }
    Ok(paths)
}

fn research_paths(explicit: Option<&Path>) -> Result<Vec<PathBuf>> {
    let roots = explicit
        .map(|path| vec![path.to_owned()])
        .unwrap_or_else(repository_roots);
    for root in roots {
        for path in [root.join("research/src"), root.join("src"), root.clone()] {
            if path.join("aros_research/__init__.py").is_file() {
                return source_paths(&path);
            }
        }
    }
    if let Some(path) = explicit {
        return Err(format!("No aros_research package below {}", path.display()).into());
    }
    Ok(Vec::new()) // An installed Python module needs no source path.
}

pub(super) fn python_environment(command: &mut Command, paths: &[PathBuf]) -> Result<()> {
    if !paths.is_empty() {
        let mut all = paths.to_vec();
        if let Some(existing) = env::var_os("PYTHONPATH") {
            all.extend(env::split_paths(&existing));
        }
        command.env("PYTHONPATH", env::join_paths(all)?);
    }
    command.env("PYTHONUNBUFFERED", "1");
    command.env("PYTHONUTF8", "1");
    Ok(())
}

pub(super) fn software_read_roots(config: &Config) -> Result<Vec<PathBuf>> {
    let mut roots = aros_execution::ProductPythonConfig {
        python: config.python.clone(),
        python_paths: config.python_paths.clone(),
    }
    .software_read_roots()?;
    roots.extend(config.runtime_root.iter().cloned());
    roots.sort();
    roots.dedup();
    Ok(roots)
}

pub(super) fn resolve(data_dir: &Path, args: &UpArgs, old: Option<&Config>) -> Result<Config> {
    let personal_user_id = args
        .personal_user_id
        .as_ref()
        .or_else(|| old.map(|config| &config.personal_user_id))
        .cloned()
        .unwrap_or_else(personal_user_id);
    if personal_user_id.trim().is_empty() {
        return Err("The personal operator identity must contain text".into());
    }
    let runtime = super::runtime::selected(
        args,
        old.is_none_or(|c| c.python_paths.is_empty())
            && args.host_binary.is_none()
            && args.python.is_none()
            && args.research_root.is_none(),
    )?;
    fs::create_dir_all(data_dir)?;
    let data_dir = fs::canonicalize(data_dir)?;
    let workspace = args
        .workspace
        .clone()
        .or_else(|| old.map(|old| old.workspace.clone()));
    let workspace = match workspace {
        Some(path) => path,
        None => default_workspace(&data_dir)?,
    };
    let (workspace, workspace_identity) = super::workspace::select(&workspace, &data_dir, old)?;
    let runtime_root = runtime
        .as_ref()
        .map(|r| r.root.clone())
        .or_else(|| old.and_then(|c| c.runtime_root.clone()));
    if let Some(root) = &runtime_root {
        let versions = root
            .parent()
            .filter(|p| p.file_name().is_some_and(|name| name == "versions"))
            .unwrap_or(root);
        if data_dir.starts_with(versions) || workspace.starts_with(versions) {
            return Err("Choose a workspace outside the Qiushi Engine CLI installation".into());
        }
    }
    let host = args
        .host_binary
        .clone()
        .or_else(|| runtime.as_ref().map(|r| r.host_binary.clone()))
        .or_else(|| old.map(|old| old.host_binary.clone()))
        .or_else(|| adjacent("aros-host"))
        .unwrap_or_else(|| "aros-host".into());
    let host_binary = find_program(&host)?;
    let selected_supervisor = args
        .execution_supervisor
        .clone()
        .or_else(|| {
            runtime
                .as_ref()
                .and_then(|r| r.execution_supervisor.clone())
        })
        .or_else(|| {
            if runtime.is_none() && args.host_binary.is_none() {
                old.and_then(|c| c.execution_supervisor.clone())
            } else {
                None
            }
        });
    let execution_supervisor = match selected_supervisor {
        Some(path) => Some(find_program(&path)?),
        None => candidates(&host_binary.with_file_name("aros-execution-supervisor"))
            .into_iter()
            .find(|path| executable(path)),
    };
    let python = match args
        .python
        .as_ref()
        .or_else(|| runtime.as_ref().map(|r| &r.python))
        .or_else(|| old.map(|old| &old.python))
    {
        // venv identity comes from the invocation path; following its symlink
        // would accidentally execute the base interpreter without its packages.
        Some(path) => locate_program(path)?,
        None => {
            locate_program(Path::new("python3")).or_else(|_| locate_program(Path::new("python")))?
        }
    };
    let python_paths = if let Some(root) = &args.research_root {
        research_paths(Some(root))?
    } else if runtime.is_some() {
        Vec::new()
    } else if let Some(source) = old.and_then(|old| old.python_paths.first()) {
        // An explicitly selected source checkout persists across restarts and
        // interpreter changes; its companion packages are resolved beside it.
        source_paths(source)?
    } else if args.python.is_some() || old.is_some_and(|old| old.python == python) {
        // An explicit interpreter (including ORIGO_PYTHON) or a saved installed
        // mode must stand on its installed dependencies. Nearby source must
        // never make an incomplete installation appear usable.
        Vec::new()
    } else if python_probe(&python, &[])?.status.success() {
        Vec::new()
    } else {
        research_paths(None)?
    };
    // Managed Runtime installation already imports these packages. Starting
    // Research is the next import; do not load the entire service twice.
    if runtime.is_none() || args.python.is_some() || args.research_root.is_some() {
        let output = python_probe(&python, &python_paths)?;
        if !output.status.success() {
            return Err(format!(
                "Research entry point failed with Python {}. Install aros_research and its aros_protocol/aros_extensions dependencies in this environment, or explicitly use --research-root for source development. {}",
                python.display(),
                String::from_utf8_lossy(&output.stderr)
            )
            .into());
        }
    }
    let universe = args
        .universe
        .as_ref()
        .or_else(|| runtime.as_ref().map(|r| &r.universe))
        .or_else(|| old.and_then(|old| old.universe.as_ref()))
        .cloned()
        .or_else(|| adjacent("aros-universe"))
        .or_else(|| find_program(Path::new("aros-universe")).ok());
    let universe = universe.map(|path| find_program(&path)).transpose()?;
    // Omitted options retain this service's endpoints across Runtime activation.
    // An explicit zero still requests a fresh automatic port. Keep both
    // reservations alive until the pair is selected, so auto ports differ.
    let host_port = TcpListener::bind((
        "127.0.0.1",
        args.port.or_else(|| old.map(|c| c.host_port)).unwrap_or(0),
    ))?;
    let research_port = TcpListener::bind((
        "127.0.0.1",
        args.research_port
            .or_else(|| old.map(|c| c.research_port))
            .unwrap_or(0),
    ))?;
    Ok(Config {
        personal_user_id,
        runtime_root,
        instance_id: uuid::Uuid::new_v4().to_string(),
        data_dir,
        workspace,
        workspace_identity,
        external_access: args
            .external_access
            .or_else(|| old.and_then(|value| value.external_access)),
        host_binary,
        execution_supervisor,
        python,
        python_paths,
        universe,
        host_port: host_port.local_addr()?.port(),
        research_port: research_port.local_addr()?.port(),
        startup_timeout_secs: args.startup_timeout,
    })
}

pub(super) fn same_requested(args: &UpArgs, config: &Config) -> Result<bool> {
    if args
        .external_access
        .is_some_and(|access| Some(access) != config.external_access)
    {
        return Ok(false);
    }
    if args
        .personal_user_id
        .as_ref()
        .is_some_and(|id| id != &config.personal_user_id)
    {
        return Ok(false);
    }
    if let Some(runtime) = super::runtime::selected(args, false)? {
        if find_program(&runtime.host_binary)? != config.host_binary
            || locate_program(&runtime.python)? != config.python
            || runtime
                .execution_supervisor
                .as_ref()
                .map(|p| find_program(p))
                .transpose()?
                .is_some_and(|p| Some(&p) != config.execution_supervisor.as_ref())
            || Some(&runtime.root) != config.runtime_root.as_ref()
        {
            return Ok(false);
        }
    }
    for (requested, actual) in [
        (args.workspace.as_ref(), Some(&config.workspace)),
        (args.host_binary.as_ref(), Some(&config.host_binary)),
        (
            args.execution_supervisor.as_ref(),
            config.execution_supervisor.as_ref(),
        ),
        (args.universe.as_ref(), config.universe.as_ref()),
    ] {
        if let Some(requested) = requested {
            let resolved = if requested.components().count() == 1 && !requested.is_dir() {
                find_program(requested)?
            } else {
                fs::canonicalize(requested)?
            };
            if actual != Some(&resolved) {
                return Ok(false);
            }
        }
    }
    if let Some(python) = &args.python {
        if locate_program(python)? != config.python {
            return Ok(false);
        }
    }
    if let Some(root) = &args.research_root {
        if research_paths(Some(root))? != config.python_paths {
            return Ok(false);
        }
    }
    Ok(args
        .port
        .is_none_or(|port| port == 0 || port == config.host_port)
        && args
            .research_port
            .is_none_or(|port| port == 0 || port == config.research_port))
}
