//! Installed toolchains share immutable program locations, while each selected
//! workspace scope owns its home, configuration, caches and temporary files.
//! This binding does not grant filesystem isolation: deployment permissions or
//! the chosen execution backend protect a shared installation from mutation.
use super::{python, validation, EnvironmentConfig, EnvironmentConfigExt};
use crate::{backends::invalid, LocalExecutor, Result};
use aros_protocol::{ExecutionEnvironmentBinding, ExecutionRequest, ToolchainManifest};
use std::{
    collections::BTreeSet,
    fs,
    path::{Component, Path, PathBuf},
};

const STANDARD: &[(&str, &str)] = &[
    ("HOME", "home"),
    ("USERPROFILE", "home"),
    ("XDG_CACHE_HOME", "cache"),
    ("XDG_CONFIG_HOME", "config"),
    ("XDG_DATA_HOME", "data"),
    ("XDG_STATE_HOME", "state"),
    ("TMPDIR", "tmp"),
    ("TMP", "tmp"),
    ("TEMP", "tmp"),
];

#[derive(serde::Serialize, serde::Deserialize)]
struct Installed {
    root: PathBuf,
    manifest: ToolchainManifest,
    binding: ExecutionEnvironmentBinding,
}

/// Manifest paths have one portable spelling, independent of the host separator.
fn relative(value: &str) -> Result<&Path> {
    let path = Path::new(value);
    if value.is_empty()
        || value.contains(['\\', ':', '\0'])
        || path.is_absolute()
        || path
            .components()
            .any(|part| !matches!(part, Component::Normal(_) | Component::CurDir))
    {
        return Err(invalid(
            "toolchain paths must be portable relative paths without '..'",
        ));
    }
    Ok(path)
}

fn installed_path(root: &Path, value: &str, directory: bool) -> Result<PathBuf> {
    let logical = root.join(relative(value)?);
    let canonical = fs::canonicalize(&logical)?;
    if !canonical.starts_with(root)
        || (directory && !canonical.is_dir())
        || (!directory && !canonical.is_file())
    {
        return Err(invalid(
            "toolchain material leaves its installation root or has the wrong kind",
        ));
    }
    // Keep the logical entrypoint: wrappers can locate siblings relative to argv[0].
    Ok(logical)
}

fn environment_name(value: &str) -> bool {
    let mut chars = value.bytes();
    chars
        .next()
        .is_some_and(|c| c == b'_' || c.is_ascii_alphabetic())
        && chars.all(|c| c == b'_' || c.is_ascii_alphanumeric())
}

fn load(
    definition: &EnvironmentConfig,
    executor: &LocalExecutor,
    confined: bool,
    materials: &mut validation::Materials,
) -> Result<Installed> {
    let EnvironmentConfig::Toolchain {
        root,
        manifest_path,
        manifest_sha256,
        ..
    } = definition
    else {
        unreachable!()
    };
    let root = executor.environment_material_path(definition, root)?;
    let manifest_path = executor.environment_material_path(definition, manifest_path)?;
    materials.watch(&root)?;
    materials.watch(&manifest_path)?;
    let root = fs::canonicalize(&root)?;
    if !root.is_dir() {
        return Err(invalid("toolchain root must be an installed directory"));
    }
    if confined && !fs::canonicalize(&manifest_path)?.starts_with(executor.workspace.root()) {
        return Err(invalid(
            "registered toolchain manifest must remain in the user workspace",
        ));
    }
    let manifest: ToolchainManifest = serde_json::from_slice(&python::checked_file(
        &manifest_path.to_string_lossy(),
        manifest_sha256,
        1024 * 1024,
        true,
    )?)?;
    if manifest.format_version != 1
        || manifest.executables.is_empty()
        || manifest.executables.len() > 128
        || manifest.path_entries.len() > 64
        || manifest.base_environment.len() + manifest.writable_environment.len() > 128
    {
        return Err(invalid("toolchain manifest requires format_version=1, 1..128 executables, at most 64 PATH entries and 128 environment bindings"));
    }
    let mut names = BTreeSet::from(["PATH".to_owned()]);
    names.extend(STANDARD.iter().map(|(name, _)| name.to_string()));
    for (name, value) in manifest
        .base_environment
        .iter()
        .chain(&manifest.writable_environment)
    {
        if !environment_name(name) || !names.insert(name.to_ascii_uppercase()) {
            return Err(invalid("toolchain environment names must be distinct and cannot override PATH, HOME, XDG or temporary directory bindings"));
        }
        relative(value)?;
    }
    let mut commands = BTreeSet::new();
    for (name, program) in &manifest.executables {
        if name.is_empty()
            || !name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
            || matches!(name.as_str(), "." | "..")
            || !commands.insert(name.to_ascii_lowercase())
            || !super::is_sha256(&program.sha256)
        {
            return Err(invalid("toolchain executables require distinct command names and lowercase SHA-256 digests"));
        }
        materials.watch(root.join(relative(&program.path)?))?;
        let path = installed_path(&root, &program.path, false)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if fs::metadata(path)?.permissions().mode() & 0o111 == 0 {
                return Err(invalid("toolchain program is not executable"));
            }
        }
        #[cfg(not(unix))]
        let _ = path;
    }
    for path in manifest
        .path_entries
        .iter()
        .chain(manifest.base_environment.values())
    {
        materials.watch(root.join(relative(path)?))?;
        installed_path(&root, path, true)?;
    }
    let mut binding = definition.binding()?;
    binding.toolchain_manifest_sha256 = Some(manifest_sha256.clone());
    Ok(Installed {
        root,
        manifest,
        binding,
    })
}

pub(super) fn verify(
    definition: &EnvironmentConfig,
    executor: &LocalExecutor,
    confined: bool,
    reuse: bool,
) -> Result<ExecutionEnvironmentBinding> {
    Ok(validated_installation(definition, executor, confined, reuse)?.binding)
}

fn validated_installation(
    definition: &EnvironmentConfig,
    executor: &LocalExecutor,
    confined: bool,
    reuse: bool,
) -> Result<Installed> {
    validation::installed(&executor.state_root, definition, executor.workspace.root(), confined, reuse, validation::exclusive, |materials| {
        let installed = load(definition, executor, confined, materials)?;
        for executable in installed.manifest.executables.values() {
            let path = installed_path(&installed.root, &executable.path, false)?;
            python::checked_file(
                &path.to_string_lossy(),
                &executable.sha256,
                1024 * 1024 * 1024,
                false,
            )?;
        }
        Ok(installed)
    })
}

/// Create only inside this scope. Existing links cannot redirect a cache into
/// another project or into the shared base, even when both are in the workspace.
fn writable_directory(root: &Path, relative_path: &str, base: &Path) -> Result<PathBuf> {
    let target = root.join(relative(relative_path)?);
    if target.starts_with(base) || base.starts_with(&target) {
        return Err(invalid(
            "toolchain writable state overlaps the shared installation",
        ));
    }
    let mut path = root.to_path_buf();
    for component in relative(relative_path)?.components() {
        if component == Component::CurDir {
            continue;
        }
        path.push(component.as_os_str());
        if path.starts_with(base) {
            return Err(invalid(
                "toolchain writable state overlaps the shared installation",
            ));
        }
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(invalid(
                    "toolchain writable directories cannot be symbolic links",
                ));
            }
            Ok(_) => (),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                match fs::create_dir(&path) {
                    Ok(()) => (),
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => (),
                    Err(error) => return Err(error.into()),
                }
            }
            Err(error) => return Err(error.into()),
        }
        let canonical = fs::canonicalize(&path)?;
        if !canonical.starts_with(root) || canonical.starts_with(base) || !canonical.is_dir() {
            return Err(invalid("toolchain writable directory leaves its scope"));
        }
        path = canonical;
    }
    Ok(path)
}

pub(super) fn activate(
    definition: &EnvironmentConfig,
    request: &ExecutionRequest,
    executor: &LocalExecutor,
    cwd: &Path,
    base_path: &std::ffi::OsStr,
    backend: &crate::BackendConfig,
) -> Result<(ExecutionEnvironmentBinding, ExecutionRequest)> {
    let container = matches!(backend, crate::BackendConfig::Container { .. });
    let mut installed =
        validated_installation(definition, executor, false, true)?;
    let workspace = &executor.workspace;
    // Cwd may be a read-only source directory. A scoped Run keeps shared
    // software readable and places its mutable toolchain state in its write
    // tree unless the owner explicitly selects another allowed directory.
    let scope_path = request
        .environment_scope
        .as_deref()
        .or_else(|| {
            request
                .write_scope
                .as_ref()?
                .roots
                .first()
                .map(String::as_str)
        })
        .unwrap_or(&request.cwd);
    let writable = workspace.with_write_scope(request.write_scope.as_ref())?;
    let scope = executor.execution_directory_path(backend, scope_path)?;
    writable.check_write_path(&scope)?;
    if !scope.is_dir() {
        return Err(invalid("environment_scope must be a workspace directory"));
    }
    let reserved = |name: &str| {
        name.eq_ignore_ascii_case("PATH")
            || STANDARD
                .iter()
                .any(|(key, _)| key.eq_ignore_ascii_case(name))
            || installed
                .manifest
                .base_environment
                .keys()
                .chain(installed.manifest.writable_environment.keys())
                .any(|key| key.eq_ignore_ascii_case(name))
    };
    if request.env.keys().any(|name| reserved(name)) {
        return Err(invalid(
            "request env overrides a variable owned by the selected toolchain",
        ));
    }
    let state = writable_directory(
        &scope,
        &format!(
            ".aros/environments/{}",
            installed.binding.reference.manifest_sha256
        ),
        &installed.root,
    )?;
    let mut selected = request.clone();
    for (name, relative) in STANDARD {
        let directory = writable_directory(&state, relative, &installed.root)?;
        selected
            .env
            .insert((*name).into(), directory.to_string_lossy().into_owned());
    }
    for (name, relative) in &installed.manifest.writable_environment {
        let directory = writable_directory(&state, relative, &installed.root)?;
        selected
            .env
            .insert(name.clone(), directory.to_string_lossy().into_owned());
    }
    for (name, relative) in &installed.manifest.base_environment {
        selected.env.insert(
            name.clone(),
            installed_path(&installed.root, relative, true)?
                .to_string_lossy()
                .into_owned(),
        );
    }
    let mut paths = installed
        .manifest
        .path_entries
        .iter()
        .map(|relative| installed_path(&installed.root, relative, true))
        .collect::<Result<Vec<_>>>()?;
    // Declared programs also work from a child shell when path_entries is empty.
    for program in installed.manifest.executables.values() {
        let path = installed_path(&installed.root, &program.path, false)?;
        if let Some(parent) = path.parent() {
            if !paths.iter().any(|item| item == parent) {
                paths.push(parent.to_path_buf());
            }
        }
    }
    let container_paths = container
        .then(|| crate::backends::container_paths::ContainerPaths::new(workspace))
        .transpose()?;
    let path = if let Some(projection) = &container_paths {
        projection.prepend_search_path(&paths, base_path)?.into()
    } else {
        paths.extend(std::env::split_paths(base_path));
        std::env::join_paths(paths).map_err(|_| invalid("invalid toolchain PATH"))?
    };
    selected
        .env
        .insert("PATH".into(), path.to_string_lossy().into_owned());
    if cfg!(unix) || container {
        let quote = |value: &str| format!("'{}'", value.replace('\'', "'\"'\"'"));
        let mut script = String::new();
        if let Some(previous) = request.env.get("BASH_ENV").filter(|value| !value.is_empty()) {
            let previous = container_paths.as_ref()
                .map_or_else(|| previous.clone(), |projection| projection.program(previous));
            let mut delimiter = "AROS_TOOLCHAIN_STARTUP".to_owned();
            while previous.lines().any(|line| line == delimiter) { delimiter.push('_'); }
            script.push_str(&format!(
                "_aros_toolchain_hook=$BASH_ENV\nexport BASH_ENV={}\n\
                 IFS= builtin read -r -d '' _aros_toolchain_startup <<{delimiter} || :\n\
                 {previous}\n{delimiter}\n\
                 _aros_toolchain_startup=${{_aros_toolchain_startup%$'\\n'}}\n\
                 if [ -n \"$_aros_toolchain_startup\" ]; then\n\
                 case $_aros_toolchain_startup in /*) ;; *) _aros_toolchain_startup=./$_aros_toolchain_startup;; esac\n\
                 if [ -r \"$_aros_toolchain_startup\" ]; then builtin source \"$_aros_toolchain_startup\"; fi\nfi\n\
                 export BASH_ENV=$_aros_toolchain_hook\n\
                 unset _aros_toolchain_hook _aros_toolchain_startup\n", quote(&previous)
            ));
        }
        let mut owned = selected.env.iter().filter(|(name, _)| reserved(name))
            .map(|(name, value)| (name.clone(), value.clone())).collect();
        if let Some(projection) = &container_paths {
            owned = projection.environment(owned);
        }
        for (name, value) in owned {
            script.push_str(&format!("export {name}={}\n", quote(&value)));
        }
        let hooks = writable_directory(&state, "shell", &installed.root)?;
        let execution = executor.execution_dir(&request.execution_id)?;
        let hook = hooks.join(execution.file_name().expect("validated execution ID")).with_extension("sh");
        if fs::read(&hook).ok().as_deref() != Some(script.as_bytes()) {
            crate::storage::atomic_write(&hook, script.as_bytes())?;
        }
        selected.env.insert("BASH_ENV".into(), hook.to_string_lossy().into_owned());
    }
    let program = &request.command[0];
    let declared = installed.manifest.executables.iter().find(|(name, _)| {
        if cfg!(windows) {
            name.eq_ignore_ascii_case(program)
        } else {
            name.as_str() == program
        }
    });
    let resolved = if let Some((_, executable)) = declared {
        installed_path(&installed.root, &executable.path, false)?
    } else if container {
        PathBuf::from(program)
    } else {
        python::resolve_program(program, cwd, &path)?
    };
    selected.command[0] = resolved.to_string_lossy().into_owned();
    if let Some(projection) = &container_paths {
        selected.command[0] = projection.program(&selected.command[0]);
    }
    installed.binding.resolved_program = if container {
        selected.command[0].starts_with('/')
    } else {
        resolved.is_absolute()
    }.then(|| selected.command[0].clone());
    installed.binding.scope_root = Some(scope.to_string_lossy().into_owned());
    installed.binding.writable_root = Some(state.to_string_lossy().into_owned());
    Ok((installed.binding, selected))
}

pub(super) fn software_materials(
    definition: &EnvironmentConfig,
    executor: &LocalExecutor,
) -> Result<serde_json::Value> {
    let installed = load(
        definition,
        executor,
        false,
        &mut validation::Materials::default(),
    )?;
    let commands = installed
        .manifest
        .executables
        .iter()
        .map(|(name, program)| {
            Ok((
                name.clone(),
                installed_path(&installed.root, &program.path, false)?,
            ))
        })
        .collect::<Result<std::collections::BTreeMap<_, _>>>()?;
    let resources = installed
        .manifest
        .base_environment
        .iter()
        .map(|(name, path)| Ok((name.clone(), installed_path(&installed.root, path, true)?)))
        .collect::<Result<std::collections::BTreeMap<_, _>>>()?;
    Ok(
        serde_json::json!({"root": installed.root, "commands": commands,
        "shared_resources": resources, "writable_resources": installed.manifest.writable_environment,
        "path_entries": installed.manifest.path_entries}),
    )
}
