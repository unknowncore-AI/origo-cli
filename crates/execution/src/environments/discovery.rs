//! Shallow observations of software already present on the local execution host.
//! No programs are launched and these observations never register an environment.
use serde::Serialize;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    path::{Path, PathBuf},
};

pub(super) struct Inputs {
    pub workspace: PathBuf,
    pub path: Vec<PathBuf>,
    pub home: Option<PathBuf>,
    pub active_environments: Vec<PathBuf>,
    pub environment_directories: Vec<PathBuf>,
    pub system_environments: Vec<PathBuf>,
    pub research_python: Option<PathBuf>,
    pub windows: bool,
    pub pathext: Vec<String>,
    pub command_shell: String,
    pub read_roots: Option<Vec<PathBuf>>,
    pub private_paths: Vec<PathBuf>,
}

impl Inputs {
    pub fn current(workspace: &crate::Workspace, research_python: Option<&Path>) -> Self {
        Self {
            workspace: workspace.root().into(),
            path: crate::process::execution_path(research_python)
                .map(|v| env::split_paths(&v).collect())
                .unwrap_or_default(),
            home: env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
                .map(PathBuf::from),
            active_environments: ["VIRTUAL_ENV", "CONDA_PREFIX"]
                .into_iter()
                .filter_map(env::var_os)
                .map(PathBuf::from)
                .collect(),
            environment_directories: env::var_os("CONDA_ENVS_PATH")
                .map(|v| env::split_paths(&v).collect())
                .unwrap_or_default(),
            system_environments: if cfg!(windows) {
                vec![]
            } else {
                ["/opt/conda", "/opt/miniconda3", "/opt/miniforge3"]
                    .into_iter()
                    .map(PathBuf::from)
                    .collect()
            },
            research_python: research_python.map(Path::to_path_buf),
            windows: cfg!(windows),
            pathext: env::var("PATHEXT")
                .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into())
                .split(';')
                .filter(|v| !v.is_empty())
                .map(str::to_ascii_lowercase)
                .collect(),
            command_shell: env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".into()),
            read_roots: crate::process_boundary::read_roots(workspace),
            private_paths: workspace.process_policy.private_paths.clone(),
        }
    }

    fn readable(&self, path: &Path) -> bool {
        fs::canonicalize(path).is_ok_and(|path| {
            !self.private_paths.iter().any(|root| path.starts_with(root))
                && self.read_roots.as_ref().is_none_or(|roots| roots.iter().any(|root| path.starts_with(root)))
        })
    }
}

#[derive(Serialize)]
struct Command {
    name: String,
    path: PathBuf,
    path_index: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pathext_index: Option<usize>,
    selected_by_path: Option<bool>,
    invocation: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    command: Option<Vec<String>>,
}

#[derive(Serialize)]
struct Python {
    kind: &'static str,
    root: PathBuf,
    python: PathBuf,
    origins: BTreeSet<String>,
    command: Vec<String>,
}

pub(super) struct Observation {
    pub tools: Value,
    pub environments: Value,
}

pub(super) fn executable(path: &Path, windows: bool) -> bool {
    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() || path.to_str().is_none() {
        return false;
    }
    #[cfg(unix)]
    if !windows {
        use std::os::unix::fs::PermissionsExt;
        return metadata.permissions().mode() & 0o111 != 0;
    }
    let _ = windows;
    true
}

fn command(path: PathBuf, path_index: usize, inputs: &Inputs) -> Option<Command> {
    if !inputs.readable(&path) || !executable(&path, inputs.windows) {
        return None;
    }
    let filename = path.file_name()?.to_str()?;
    let (name, pathext_index, invocation, argv) = if inputs.windows {
        let extension = format!(".{}", path.extension()?.to_str()?.to_ascii_lowercase());
        let rank = inputs.pathext.iter().position(|item| item == &extension)?;
        let name = path.file_stem()?.to_str()?.to_ascii_lowercase();
        let (invocation, argv) = match extension.as_str() {
            ".exe" | ".com" => ("direct", Some(vec![path.to_str()?.into()])),
            ".bat" | ".cmd" => (
                "cmd",
                Some(vec![
                    inputs.command_shell.clone(),
                    "/d".into(),
                    "/c".into(),
                    path.to_str()?.into(),
                ]),
            ),
            // PATHEXT can name associations that CreateProcess cannot execute.
            _ => ("file_association", None),
        };
        (name, Some(rank), invocation, argv)
    } else {
        (
            filename.into(),
            None,
            "direct",
            Some(vec![path.to_str()?.into()]),
        )
    };
    Some(Command {
        name,
        path,
        path_index,
        pathext_index,
        selected_by_path: None,
        invocation,
        command: argv,
    })
}

fn add_python(items: &mut BTreeMap<PathBuf, Python>, path: PathBuf, origin: &str, inputs: &Inputs) {
    if !path.is_absolute() || !inputs.readable(&path) || !executable(&path, inputs.windows) {
        return;
    }
    // Preserve the selected interpreter path: resolving a venv's python symlink
    // would silently select its system interpreter and lose installed packages.
    let Some(bin) = path.parent() else { return };
    let root = if bin
        .file_name()
        .and_then(|v| v.to_str())
        .is_some_and(|name| {
            name == "bin" || (inputs.windows && name.eq_ignore_ascii_case("Scripts"))
        }) {
        bin.parent().unwrap_or(bin)
    } else {
        bin
    };
    let kind = if root.join("pyvenv.cfg").is_file() {
        "venv"
    } else if root.join("conda-meta").is_dir() {
        "conda"
    } else {
        "python-command"
    };
    let root = root.to_path_buf();
    let entry = items.entry(path.clone()).or_insert_with(|| Python {
        kind,
        root,
        command: vec![path.to_string_lossy().into_owned()],
        python: path,
        origins: BTreeSet::new(),
    });
    entry.origins.insert(origin.into());
}

fn add_environment(
    items: &mut BTreeMap<PathBuf, Python>,
    root: &Path,
    origin: &str,
    inputs: &Inputs,
) {
    if !root.is_absolute() || !inputs.readable(root) {
        return;
    }
    let names: &[&str] = if inputs.windows {
        &["Scripts/python.exe", "python.exe"]
    } else {
        &["bin/python", "bin/python3"]
    };
    if let Some(python) = names
        .iter()
        .map(|name| root.join(name))
        .find(|p| executable(p, inputs.windows))
    {
        add_python(items, python, origin, inputs);
    }
}

pub(super) fn observe(inputs: &Inputs) -> Observation {
    let mut paths = Vec::new();
    let mut commands = Vec::new();
    let mut names = BTreeSet::new();
    let mut scanned = BTreeMap::new();
    let mut complete_prefix = true;
    for (index, directory) in inputs.path.iter().enumerate() {
        if !inputs.readable(directory) {
            continue;
        }
        if directory.to_str().is_none() {
            paths.push(json!({"index":index,"status":"non_utf8_path"}));
            complete_prefix = false;
            continue;
        }
        if !directory.is_absolute() {
            paths.push(
                json!({"index":index,"directory":directory,"status":"depends_on_execution_cwd"}),
            );
            complete_prefix = false;
            continue;
        }
        // Deduplicate directory aliases, keeping the first PATH spelling for
        // every command. Never canonicalize the program's interpreter path.
        let location = fs::canonicalize(directory).unwrap_or_else(|_| directory.clone());
        if let Some(previous) = scanned.get(&location) {
            paths.push(json!({"index":index,"directory":directory,"same_directory_as":previous}));
            continue;
        }
        let entries = match fs::read_dir(directory) {
            Ok(entries) => entries,
            Err(error) => {
                paths.push(json!({"index":index,"directory":directory,"status":"unavailable","reason":error.kind().to_string()}));
                if error.kind() != std::io::ErrorKind::NotFound {
                    complete_prefix = false;
                }
                continue;
            }
        };
        scanned.insert(location, index);
        let mut found = Vec::new();
        let mut complete_directory = true;
        for entry in entries {
            match entry {
                Ok(entry) => {
                    if let Some(item) = command(entry.path(), index, inputs) {
                        found.push(item);
                    }
                }
                Err(_) => complete_directory = false,
            }
        }
        // Within one Windows PATH directory PATHEXT orders extensionless lookup.
        found.sort_by(|a, b| {
            (&a.name, a.pathext_index, &a.path).cmp(&(&b.name, b.pathext_index, &b.path))
        });
        for item in &mut found {
            item.selected_by_path = if !names.insert(item.name.clone()) {
                Some(false)
            } else if complete_prefix && complete_directory {
                Some(true)
            } else {
                None
            };
        }
        complete_prefix &= complete_directory;
        paths.push(json!({"index":index,"directory":directory,"status":if complete_directory {"observed"} else {"partially_observed"},"commands":found.len()}));
        commands.extend(found);
    }

    let mut pythons = BTreeMap::new();
    for item in &commands {
        if item.invocation == "direct"
            && (item.name == "python"
                || item.name.strip_prefix("python").is_some_and(|v| {
                    !v.is_empty() && v.bytes().all(|c| c.is_ascii_digit() || c == b'.')
                }))
        {
            add_python(&mut pythons, item.path.clone(), "PATH", inputs);
        }
    }
    if let Some(python) = &inputs.research_python {
        add_python(&mut pythons, python.clone(), "research-runtime", inputs);
    }
    for root in &inputs.active_environments {
        add_environment(&mut pythons, root, "active-environment", inputs);
    }

    let mut roots = BTreeSet::new();
    let mut groups: BTreeSet<_> = inputs
        .environment_directories
        .iter()
        .filter(|p| p.is_absolute())
        .cloned()
        .collect();
    for base in std::iter::once(&inputs.workspace).chain(inputs.home.iter()) {
        for name in [
            ".venv",
            "venv",
            "miniconda3",
            "miniforge3",
            "anaconda3",
            "mambaforge",
        ] {
            roots.insert(base.join(name));
        }
        for name in [
            ".virtualenvs",
            ".venvs",
            ".conda/envs",
            ".pyenv/versions",
            "miniconda3/envs",
            "miniforge3/envs",
            "anaconda3/envs",
            "mambaforge/envs",
        ] {
            groups.insert(base.join(name));
        }
        if inputs.windows {
            for name in ["AppData/Local/Programs/Python", ".pyenv/pyenv-win/versions"] {
                groups.insert(base.join(name));
            }
        }
    }
    for name in [
        "System/env",
        "System/env/local",
        "System/software",
        "envs",
        "environments",
        "usr/env",
        "usr/env/local",
    ] {
        groups.insert(inputs.workspace.join(name));
    }
    for root in &inputs.system_environments {
        roots.insert(root.clone());
        groups.insert(root.join("envs"));
    }
    let mut environment_directories = Vec::new();
    for group in groups {
        if group.to_str().is_none() || !inputs.readable(&group) {
            continue;
        }
        let children = match fs::read_dir(&group) {
            Ok(children) => children,
            Err(error) => {
                if error.kind() != std::io::ErrorKind::NotFound {
                    environment_directories.push(json!({"directory":group,"status":"unavailable","reason":error.kind().to_string()}));
                }
                continue;
            }
        };
        let mut complete = true;
        for child in children {
            match child {
                Ok(entry) => {
                    roots.insert(entry.path());
                }
                Err(_) => complete = false,
            }
        }
        environment_directories.push(json!({"directory":group,"status":if complete {"observed"} else {"partially_observed"}}));
        roots.insert(group);
    }
    for root in roots {
        if inputs.readable(&root) {
            add_environment(&mut pythons, &root, "common-location", inputs);
        }
    }

    let observed_at = crate::process::now();
    let common = json!({"format_version":1,"backend_id":"local","os":env::consts::OS,"architecture":env::consts::ARCH,
        "observed_at":observed_at,"verification":"filesystem-only","selection":"direct_command",
        "availability":"not_probed", "installation":"existing_location",
        "execution_resources":"workspace:///System/infra/execution.json"});
    let mut tools = common.clone();
    tools["path_entries"] = json!(paths);
    tools["lookup_scope"] = json!("PATH and PATHEXT only; excludes cwd, application directories and OS-specific resolvers such as Windows App Paths");
    tools["commands"] = json!(commands);
    let mut environments = common;
    environments["environments"] = json!(pythons.into_values().collect::<Vec<_>>());
    environments["searched_directories"] = json!(environment_directories);
    Observation {
        tools,
        environments,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inputs(root: &Path) -> Inputs {
        Inputs {
            workspace: root.join("workspace"),
            home: None,
            path: vec![],
            active_environments: vec![],
            environment_directories: vec![],
            system_environments: vec![],
            research_python: None,
            windows: false,
            pathext: vec![],
            command_shell: "cmd.exe".into(),
            read_roots: None,
            private_paths: Vec::new(),
        }
    }

    fn program(path: &Path) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"this candidate must never be executed").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn discovery_obeys_read_roots_and_hides_symlinked_private_programs() {
        let temporary = tempfile::tempdir().unwrap();
        let public = temporary.path().join("shared");
        let private = temporary.path().join("private");
        program(&public.join("solver"));
        program(&private.join("hidden"));
        program(&private.join(".venv/bin/python"));
        std::os::unix::fs::symlink(private.join("hidden"), public.join("indirect")).unwrap();
        let mut input = inputs(temporary.path());
        input.path = vec![private.clone(), public.clone()];
        input.home = Some(private.clone());
        input.active_environments = vec![private.join(".venv")];
        input.environment_directories = vec![private.clone()];
        input.read_roots = Some(vec![public]);
        let observed = observe(&input);
        assert_eq!(observed.tools["commands"].as_array().unwrap().len(), 1);
        assert_eq!(observed.tools["commands"][0]["name"], "solver");
        assert!(!observed.tools.to_string().contains(private.to_str().unwrap()));
        assert_eq!(observed.environments["environments"], json!([]));
        assert!(!observed.environments.to_string().contains(private.to_str().unwrap()));
        input.read_roots = None;
        input.private_paths = vec![private.clone()];
        let observed = observe(&input);
        assert_eq!(observed.tools["commands"].as_array().unwrap().len(), 1);
        assert_eq!(observed.tools["commands"][0]["name"], "solver");
        assert_eq!(observed.environments["environments"], json!([]));
    }

    #[test]
    fn path_priority_and_windows_wrappers_are_observations_not_version_probes() {
        let tmp = tempfile::tempdir().unwrap();
        let mut input = inputs(tmp.path());
        input.windows = true;
        input.pathext = vec![".cmd".into(), ".exe".into(), ".py".into()];
        input.path = vec![tmp.path().join("one"), tmp.path().join("two")];
        for file in [
            "one/solver.EXE",
            "one/solver.CMD",
            "one/helper.PY",
            "one/ignore.txt",
            "two/solver.exe",
        ] {
            program(&tmp.path().join(file));
        }
        let result = observe(&input);
        let commands = result.tools["commands"].as_array().unwrap();
        let solver: Vec<_> = commands.iter().filter(|v| v["name"] == "solver").collect();
        assert_eq!(solver.len(), 3);
        assert_eq!(solver[0]["selected_by_path"], true);
        assert_eq!(
            solver[0]["command"],
            json!(["cmd.exe", "/d", "/c", tmp.path().join("one/solver.CMD")])
        );
        assert!(solver[1..].iter().all(|v| v["selected_by_path"] == false));
        let association = commands.iter().find(|v| v["name"] == "helper").unwrap();
        assert_eq!(association["invocation"], "file_association");
        assert!(association.get("command").is_none());
        assert_eq!(result.tools["verification"], "filesystem-only");
    }

    #[cfg(unix)]
    #[test]
    fn venv_symlink_and_common_environment_retain_their_interpreter_and_packages() {
        let tmp = tempfile::tempdir().unwrap();
        let mut input = inputs(tmp.path());
        let base = tmp.path().join("base/bin/python");
        program(&base);
        let root = input.workspace.join(".venv");
        fs::create_dir_all(root.join("bin")).unwrap();
        fs::write(root.join("pyvenv.cfg"), "home = base\n").unwrap();
        let python = root.join("bin/python");
        std::os::unix::fs::symlink(base, &python).unwrap();
        input.research_python = Some(python.clone());
        input.path = vec![root.join("bin")];
        let result = observe(&input);
        let entries = result.environments["environments"].as_array().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["python"], json!(python));
        assert_eq!(entries[0]["kind"], "venv");
        assert_eq!(
            entries[0]["origins"],
            json!(["PATH", "common-location", "research-runtime"])
        );
        assert!(entries[0].get("environment_ref").is_none());
    }

    #[test]
    fn research_system_and_external_environments_are_discovered_in_place() {
        let tmp = tempfile::tempdir().unwrap();
        let mut input = inputs(tmp.path());
        input.environment_directories = vec![tmp.path().join("external")];
        let roots = [
            input.workspace.join("System/env/scientific"),
            input.workspace.join("System/software/python"),
            input.workspace.join("usr/env/legacy"),
            tmp.path().join("external/lab"),
        ];
        for root in &roots {
            program(&root.join("bin/python"));
            fs::write(root.join("pyvenv.cfg"), "home = existing\n").unwrap();
        }
        let observation = observe(&input);
        let entries = observation.environments["environments"].as_array().unwrap();
        assert_eq!(entries.len(), roots.len());
        for root in roots {
            assert!(entries.iter().any(|entry| entry["root"] == json!(root)));
        }
        assert_eq!(observation.environments["availability"], "not_probed");
        assert!(!input.workspace.join("System/env/lab").exists());
    }
}
