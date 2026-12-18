//! Readable projections of the existing environment registry. These files are
//! discovery material, never input to execution selection or a second registry.
use super::{discovery, python, registry, shared_software, toolchain, EnvironmentConfig, EnvironmentConfigExt};
use crate::{storage, BackendConfig, ExecutionError, LocalExecutor, Result, Workspace};
use aros_protocol::{ExecutionEnvironmentRef, ExecutionRequest};
use serde_json::{json, Value};
use std::{collections::BTreeMap, fs, io::Read, path::Path};

const MARKER: &str = "aros-software-view:v1";
const HEADER: &str = "<!-- aros-software-view:v1 -->\n";
const LAUNCHER_HEADER: &str = "#!/bin/sh\n# aros-software-view:v1\n";
const SOFTWARE_CATALOG: &str = "System/software/catalog.json";

fn environment_selection(reference: &ExecutionEnvironmentRef) -> Value {
    json!({"id": reference.id, "version": reference.version})
}

impl LocalExecutor {
    /// Refresh local software observations at user startup or on explicit request.
    /// Material/discovery IO does not hold execution dispatch, execute candidate
    /// programs, or change registration. Reopening a supervisor never calls it.
    pub fn refresh_local_software(&self) -> Result<()> {
        self.refresh_software_view()?;
        let observation = if self.policy().allows_backend("local") {
            discovery::observe(&discovery::Inputs::current(
                &self.workspace,
                self.pdf_renderer.get().map(|config| config.python.as_path()),
            ))
        } else {
            discovery::Observation {
                tools: json!({"format_version":1,"backend_id":self.policy().default_backend,"commands":[],"path_entries":[],"availability":"deployment_catalog"}),
                environments: json!({"format_version":1,"backend_id":self.policy().default_backend,"environments":[],"searched_directories":[],"availability":"registered_environments"}),
            }
        };
        self.publish_local_software(observation)?;
        self.refresh_execution_resource_view()
    }

    fn publish_local_software(&self, mut observation: discovery::Observation) -> Result<()> {
        let shared = shared_software::Catalog::load(self.options.software_catalog.as_deref())?;
        if !shared.entries.is_empty() {
            observation.tools["shared"] = json!(shared.entries);
            observation.tools["shared_backend_id"] = json!(self.policy().default_backend);
        }
        observation.tools["_generated"] = json!(MARKER);
        observation.environments["_generated"] = json!(MARKER);
        write_json_view(
            &self.workspace,
            SOFTWARE_CATALOG,
            &observation.tools,
        )?;
        write_json_view(
            &self.workspace,
            "System/env/discovered.json",
            &observation.environments,
        )?;
        write_view(&self.workspace, "System/README.md", &format!("{HEADER}# Research system\n\n- `software/`: browse programs by subject, with workspace-local entry points to shared installations.\n- `env/`: select installed dependency sets or an existing interpreter.\n- `infra/`: choose an execution location and see its configured resources.\n- `skills/`, `mcp/`, `plugins/`: methods, interfaces and installed extensions.\n- `runtime/`, `connections/`: runtime bindings and configured services.\n\nKeep task files and results in your research workspace.\n"), false)?;
        publish_shared_software(&self.workspace, &shared, &self.policy().default_backend)?;
        write_view(&self.workspace, "System/env/discovery.md", &format!("{HEADER}# Research environments\n\n`discovered.json` lists Python commands and existing venv/Conda environments in the permitted local filesystem. When local execution is assigned, use their explicit `command` with `shell` or `job.start` and `backend_id=\"local\"`; preserve that interpreter path to retain its environment. These are filesystem observations, without version or import probes, and do not have `environment_ref`. `origins` explains how each was found. Container and remote environments come from deployment configuration or explicit preparation and registration on that backend.\n\n`catalog.json`, when present, lists registered versions, selected using their `environment_ref`. To add dependencies, prepare a separate environment; a Python `shared_base` or toolchain declaration can reuse existing software without replacing another task's installation. Toolchain writable state can be shared across Sessions by setting `environment_scope` to the research root path. See `../software/README.md` for explicit refresh.\n"), false)?;
        Ok(())
    }

    pub fn lookup_software(&self, query: &str) -> Result<Value> {
        let shared = shared_software::Catalog::load(self.options.software_catalog.as_deref())?;
        let query = query.trim().to_lowercase();
        if query.is_empty() {
            return Ok(json!({"domains":shared.domains(), "backend_id":self.policy().default_backend}));
        }
        let mut registered = self.lookup_environment_software(&query)?;
        let local = self.policy().default_backend == "local";
        let (mut matches, mut total) = shared.lookup(&query, 8, local);
        let published_exact = matches.first().is_some_and(|item| item.get("commands").is_some());
        let registered_exact = registered.first().is_some_and(|item| item.get("commands").is_some());
        if !published_exact && !registered_exact {
            if let Some(command) = self.observed_command(&query) {
                return Ok(json!({"matches":[command],"more":0,"backend_id":"local"}));
            }
        }
        if registered_exact || !published_exact {
            if registered_exact && !published_exact {
                matches.clear();
                total = 0;
            }
            total += registered.len();
            registered.extend(matches);
            matches = registered;
        }
        matches.truncate(8);
        let more = total.saturating_sub(matches.len());
        Ok(json!({"matches":matches,"more":more,"backend_id":self.policy().default_backend}))
    }

    fn lookup_environment_software(&self, query: &str) -> Result<Vec<Value>> {
        let mut matches = Vec::new();
        for entry in self.software_environment_entries()? {
            if !entry.enabled { continue; }
            let definition = &entry.definition;
            let Ok(commands) = self.software_commands(definition) else { continue };
            if commands.is_empty() { continue; }
            let programs: Vec<&str> = commands.keys().map(String::as_str).collect();
            let reference = definition.reference()?;
            let rank = if reference.id.eq_ignore_ascii_case(query) {
                0
            } else if programs.iter().any(|name| name.eq_ignore_ascii_case(query)) {
                1
            } else {
                let text = format!("{} {}", reference.id, programs.join(" ")).to_lowercase();
                if !query.split_whitespace().all(|word| text.contains(word)) { continue; }
                3
            };
            let mut value = json!({"id":reference.id,"label":reference.id,
                "environment_ref":environment_selection(&reference),"backend_id":definition.backend_id(),
                "selection":"environment_ref","availability":"not_probed"});
            if rank < 2 {
                value["commands"] = json!(programs.iter()
                    .filter(|name| rank == 0 || name.eq_ignore_ascii_case(query))
                    .map(|name| (*name, [*name])).collect::<BTreeMap<_, _>>());
            } else {
                value["programs"] = json!(programs);
            }
            matches.push((rank, value));
        }
        matches.sort_by_key(|(rank, _)| *rank);
        if let Some((rank @ (0 | 1), _)) = matches.first() {
            let rank = *rank;
            matches.retain(|(candidate, _)| *candidate == rank);
        }
        Ok(matches.into_iter().map(|(_, value)| value).collect())
    }

    pub fn environment_software_commands(
        &self,
        reference: &ExecutionEnvironmentRef,
    ) -> Result<BTreeMap<String, Vec<String>>> {
        self.software_commands(&self.environment_definition(reference)?)
    }

    fn software_commands(&self, definition: &EnvironmentConfig) -> Result<BTreeMap<String, Vec<String>>> {
        let materials = self.software_materials(definition)?;
        let programs = if let Some(commands) = materials["commands"].as_object() {
            commands.keys().cloned().collect()
        } else if matches!(definition, EnvironmentConfig::Python { .. }) {
            vec!["python".to_owned()]
        } else {
            Vec::new()
        };
        Ok(programs.into_iter().map(|name| (name.clone(), vec![name])).collect())
    }

    pub fn published_software_commands(&self, request: &ExecutionRequest) -> Result<Vec<Value>> {
        let backend = self.selected_backend(request)?;
        if backend.id() != self.policy().default_backend || matches!(backend, BackendConfig::Ssh { .. }) {
            return Ok(Vec::new());
        }
        let local = matches!(backend, BackendConfig::Local { .. });
        let roots = local.then(|| crate::process_boundary::read_roots(&self.workspace)).flatten();
        let catalog = shared_software::Catalog::load(self.options.software_catalog.as_deref())?;
        let mut entries = Vec::new();
        for entry in catalog.entries {
            let mut commands = BTreeMap::new();
            for (name, mut argv) in entry.commands {
                let path = self.execution_host_path(request, &argv[0])?;
                if self.workspace.is_private_path(&path) {
                    continue;
                }
                if local && (!discovery::executable(&path, cfg!(windows))
                    || roots.as_ref().is_some_and(|roots| {
                        !fs::canonicalize(&path).is_ok_and(|path| roots.iter().any(|root| path.starts_with(root)))
                    })) {
                    continue;
                }
                argv[0] = self.execution_path(request, &path)?.to_string_lossy().into_owned();
                commands.insert(name, argv);
            }
            if !commands.is_empty() {
                let mut value = json!({"software_id":entry.id,"commands":commands});
                if let Some(components) = entry.components {
                    value["components"] = json!(components);
                }
                entries.push(value);
            }
        }
        Ok(entries)
    }

    fn observed_command(&self, query: &str) -> Option<Value> {
        if !self.policy().allows_backend("local") { return None; }
        let catalog: Value = serde_json::from_reader(self.workspace.open_read(SOFTWARE_CATALOG).ok()?).ok()?;
        if catalog["_generated"] != MARKER { return None; }
        let item = catalog["commands"].as_array()?.iter().find(|item| {
            item["selected_by_path"] == true
                && item["name"].as_str().is_some_and(|name| name.eq_ignore_ascii_case(query))
                && item["command"].is_array()
        })?;
        let name = item["name"].as_str()?;
        let path = Path::new(item["path"].as_str()?);
        if self.policy().private_paths.iter().any(|root| fs::canonicalize(path).is_ok_and(|path| path.starts_with(root))) { return None; }
        if let Some(roots) = crate::process_boundary::read_roots(&self.workspace) {
            let canonical = fs::canonicalize(path).ok()?;
            if !roots.iter().any(|root| canonical.starts_with(root)) { return None; }
        }
        if !discovery::executable(path, cfg!(windows)) { return None; }
        Some(json!({"id":name,"label":name,"commands":{(name):item["command"]}}))
    }

    /// Projection writers serialize separately from execution dispatch. Only
    /// the small registry snapshot holds dispatch.lock; materials and workspace
    /// IO cannot prevent independent jobs from being registered.
    pub(crate) fn refresh_software_view(&self) -> Result<()> {
        let view = crate::process::open_lock(&self.state_root.join("software-view.lock"))?;
        fs2::FileExt::lock_exclusive(&view)?;
        migrate_software_views(&self.workspace)?;
        let entries = self.software_environment_entries()?;
        if !entries.is_empty()
            || self
                .workspace
                .root()
                .join("System/env/catalog.json")
                .is_file()
        {
            let mut environments = Vec::new();
            for entry in entries {
                let definition = &entry.definition;
                let mut item = json!({
                    "environment_ref": environment_selection(&definition.reference()?), "kind": definition.kind(),
                    "backend_id": definition.backend_id(), "enabled": entry.enabled,
                    "origin": if entry.deployed { "system" } else { "installed" },
                    "registration": "registered", "availability": "not_probed",
                    "definition_source": if entry.deployed { "deployment_configuration" } else { "user_registration" },
                });
                match self.software_materials(definition) {
                    Ok(materials) => item["materials"] = materials,
                    Err(error) => item["material_error"] = json!(error.to_string()),
                }
                environments.push(item);
            }
            let catalog = json!({"_generated": MARKER, "format_version": 1,
                "environments": environments, "availability_query": "/v1/execution-environments",
                "execution_resources": "workspace:///System/infra/execution.json"});
            write_json_view(&self.workspace, "System/env/catalog.json", &catalog)?;
            write_view(
                &self.workspace,
                "System/env/README.md",
                &environment_guide(&catalog),
                false,
            )?;
        }
        Ok(())
    }

    fn software_environment_entries(&self) -> Result<Vec<registry::Entry>> {
        let mut entries = {
            let _dispatch = self.dispatch_lock()?;
            registry::list(&self.state_root)?
        };
        for definition in &self.options.environments {
            if !entries.iter().any(|entry| entry.definition == *definition) {
                entries.push(registry::Entry {
                    definition: definition.clone(),
                    enabled: true,
                    deployed: true,
                });
            }
        }
        entries.retain(|entry| self.policy().allows_backend(entry.definition.backend_id()));
        entries.sort_by_key(|entry| {
            let reference = entry
                .definition
                .reference()
                .expect("serializable environment definition");
            (
                entry.definition.backend_id().to_owned(),
                reference.id,
                reference.version,
            )
        });
        Ok(entries)
    }

    pub(crate) fn refresh_research_python_view(&self) -> Result<()> {
        migrate_software_views(&self.workspace)?;
        let backend_id = &self.policy().default_backend;
        if let Ok(config) = self.product_python(&Default::default()) {
            let value = json!({
                "_generated": MARKER, "format_version": 1, "kind": "research-python",
                "backend_id": backend_id,
                "python": config.python, "command": [config.python, "--version"],
                "selection": if backend_id == "local" { "environment_ref" } else { "direct_command" },
                "environment_ref": if backend_id == "local" { self.research_environment.get().map(environment_selection) } else { None },
            });
            write_json_view(
                &self.workspace,
                "System/runtime/research-python.json",
                &value,
            )?;
            let guide = format!("{HEADER}# Research runtime\n\n`research-python.json` records the product interpreter and its execution backend. Local bare `python` uses its registered runtime unless an environment, interpreter path, or PATH is selected explicitly; containers use their image's PATH. Find scientific programs in `../software/` and separate dependency sets in `../env/`.\n");
            write_view(&self.workspace, "System/runtime/README.md", &guide, false)?;
        } else if self.workspace.root().join("System/runtime/research-python.json").exists() {
            write_json_view(&self.workspace,"System/runtime/research-python.json",&json!({
                "_generated":MARKER,"format_version":1,"kind":"research-python","backend_id":backend_id,
                "availability":"not_configured"
            }))?;
        }
        Ok(())
    }

    /// Project configured execution locations and the actual shared allocator
    /// observation. This never probes a remote host or creates another resource
    /// ledger. Live availability and allocation remain executor queries.
    pub fn refresh_execution_resource_view(&self) -> Result<()> {
        let mut backends = vec![BackendConfig::Local {
            max_concurrent: self.options.max_concurrent,
        }];
        backends.extend(self.options.backends.iter().cloned());
        backends.retain(|backend| self.policy().allows_backend(backend.id()));
        let mut locations: Vec<_> = backends
            .iter()
            .map(|backend| {
                let kind = match backend {
                    BackendConfig::Local { .. } => "local",
                    BackendConfig::Ssh { .. } => "ssh",
                    BackendConfig::Container { .. } => "container",
                };
                json!({
                    "backend_id": backend.id(), "kind": kind,
                    "workspace_root": backend.workspace_root(self.workspace.root()),
                    "max_concurrent": backend.max_concurrent(),
                    "registration": "configured", "availability": "not_probed",
                    "selection": {"backend_id": backend.id()},
                    "definition_source": "execution_backend_configuration",
                })
            })
            .collect();
        locations.extend(self.compute_targets()?.into_iter().map(|target| json!({
            "backend_id": target.backend_id, "label": target.target.label, "kind": "ssh",
            "workspace_root": target.target.workspace_root, "max_concurrent": target.target.max_concurrent,
            "registration": "configured", "availability": target.state, "detail": target.detail,
            "selection": {"backend_id": target.backend_id}, "files": "remote",
            "definition_source": "user_compute_target",
        })));
        let observed_at = crate::process::now();
        write_json_view(
            &self.workspace,
            "System/infra/execution.json",
            &json!({
                "_generated": MARKER, "format_version": 1, "observed_at": observed_at,
                "locations": locations, "availability_query": "/v1/execution/backends",
                "allocation_query": "/v1/execution/resources",
                "allocation_view": "workspace:///System/state/execution-resources.json",
            }),
        )?;
        let snapshot = self.resource_snapshot()?;
        write_json_view(
            &self.workspace,
            "System/state/execution-resources.json",
            &json!({
                "_generated": MARKER, "format_version": 1, "observed_at": observed_at,
                "source": "shared_execution_resource_pool", "scope": "local_host",
                "configured": snapshot.is_some(), "snapshot": snapshot,
                "live_query": "/v1/execution/resources", "authoritative": false,
            }),
        )?;
        write_view(&self.workspace, "System/infra/README.md", &format!(
            "{HEADER}# Execution resources\n\n`execution.json` lists configured execution locations. Use `job(action=\"backends\")` to see current choices and select one with `backend_id`. `job(action=\"resources\")` reports the shared allocator's capacity and reservations. The observation in `../state/execution-resources.json` is not a hardware utilization reading.\n"
        ), false)?;
        Ok(())
    }

    fn software_materials(&self, definition: &EnvironmentConfig) -> Result<Value> {
        match definition {
            EnvironmentConfig::Toolchain { .. } => {
                self.environment_backend(definition)?;
                toolchain::software_materials(definition, self)
            }
            EnvironmentConfig::Python {
                receipt_path,
                receipt_sha256,
                ..
            } => {
                if !matches!(
                    self.environment_backend(definition)?,
                    BackendConfig::Local { .. }
                ) {
                    return Ok(json!({"location": "remote", "selection": "environment_ref"}));
                }
                let receipt: Value = serde_json::from_slice(&python::checked_file(
                    receipt_path,
                    receipt_sha256,
                    1024 * 1024,
                    true,
                )?)?;
                let program = receipt["extension_python"]
                    .as_str()
                    .ok_or_else(|| super::backends::invalid("Python receipt has no interpreter"))?;
                if !Path::new(program).is_file() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        "Registered Python interpreter is unavailable",
                    )
                    .into());
                }
                let root = if receipt["kind"] == "python-runtime" {
                    Path::new(receipt["base"]["prefix"].as_str().ok_or_else(|| {
                        super::backends::invalid("Python runtime receipt has no prefix")
                    })?)
                } else {
                    python::venv_root(Path::new(program))?
                };
                Ok(json!({"root": root, "commands": {"python": program}}))
            }
            EnvironmentConfig::Container { image_id, .. } => {
                Ok(json!({"image_id": image_id, "selection": "environment_ref"}))
            }
        }
    }
}

fn publish_shared_software(workspace: &Workspace, shared: &shared_software::Catalog, backend_id: &str) -> Result<()> {
    let mut categories = BTreeMap::<&str, Vec<&str>>::new();
    for entry in &shared.entries {
        let category = entry.category();
        categories.entry(category).or_default().push(&entry.label);
        let directory = format!("System/software/{category}/{}", entry.id);
        let mut guide = format!("{HEADER}# {}\n\n{}\n\n", entry.label, entry.description);
        #[cfg(unix)]
        for (name, argv) in &entry.commands {
            let command = format!("{directory}/bin/{name}");
            publish_launcher(workspace, &command, argv)?;
            guide.push_str(&format!("- `{command}`\n"));
        }
        #[cfg(unix)]
        guide.push_str(&format!("\nPaths are relative to the research root. Run them with Shell or Job on backend `{backend_id}` and pass task arguments as usual.\n"));
        guide.push_str(&format!("\nFind the underlying command with `job(action=\"software\", query=\"{}\")`.\n", entry.id));
        write_view(workspace, &format!("{directory}/README.md"), &guide, false)?;
    }

    let mut guide = format!("{HEADER}# Software\n\n");
    for (category, names) in categories {
        guide.push_str(&format!("- `{category}/`: {}.\n", names.join(", ")));
    }
    guide.push_str("\nOpen a category and then a program. To search by name or subject, use `job(action=\"software\", query=\"...\")`. `catalog.json` is the machine-readable index; installations remain in place. Refresh local observations with `job(action=\"environments\", refresh=true)`.\n\nDependency sets are in `../env/` and execution locations are in `../infra/`.\n");
    write_view(workspace, "System/software/README.md", &guide, false)
}

#[cfg(unix)]
fn publish_launcher(workspace: &Workspace, path: &str, argv: &[String]) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let prefix = argv.iter().map(|argument| format!("'{}'", argument.replace('\'', "'\"'\"'")))
        .collect::<Vec<_>>().join(" ");
    let script = format!("{LAUNCHER_HEADER}exec {prefix} \"$@\"\n");
    write_view(workspace, path, &script, false)?;
    let mut file = workspace.open_read(path)?;
    let mode = file.metadata()?.permissions().mode();
    if mode & 0o100 == 0 {
        // Don't change permissions on a user's own file at this path.
        let mut current = Vec::new();
        file.read_to_end(&mut current)?;
        if current == script.as_bytes() {
            file.set_permissions(fs::Permissions::from_mode(mode | 0o100))?;
        }
    }
    Ok(())
}

fn generated(bytes: &[u8], json: bool) -> bool {
    if json {
        serde_json::from_slice::<Value>(bytes).is_ok_and(|value| value["_generated"] == MARKER)
    } else {
        bytes.starts_with(HEADER.as_bytes()) || bytes.starts_with(LAUNCHER_HEADER.as_bytes())
    }
}

/// Move only publisher-owned views; never relocate a venv, software package or
/// hand-written file. Old native paths become relative links where supported.
/// File-tool aliases remain portable even without native symlink privileges.
fn migrate_software_views(workspace: &Workspace) -> Result<()> {
    for (old, current) in crate::filesystem::SOFTWARE_VIEW_PATHS {
        let source = workspace.root().join(old);
        let metadata = match fs::symlink_metadata(&source) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        if !metadata.is_file() || workspace.resolve_existing(old)? != source {
            continue;
        }
        let mut revision = storage::FileRevision::open(&source)?;
        let mut bytes = Vec::new();
        revision.file.read_to_end(&mut bytes)?;
        if !generated(&bytes, old.ends_with(".json")) {
            continue;
        }
        match workspace.open_read(current) {
            Ok(mut target) => {
                // An existing canonical link may already expose this legacy
                // file as the sole store. Reversing that link would form a loop.
                if workspace.resolve_existing(current)? == source {
                    continue;
                }
                let mut existing = Vec::new();
                target.read_to_end(&mut existing)?;
                if !generated(&existing, current.ends_with(".json")) {
                    continue;
                }
            }
            Err(ExecutionError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                match workspace.write(current, &bytes, Some("")) {
                    Ok(_) => (),
                    Err(ExecutionError::VersionConflict { .. }) => continue,
                    Err(error) => return Err(error),
                }
            }
            Err(error) => return Err(error),
        }
        let parent = source.parent().expect("view has a parent");
        let _lock = crate::platform::lock_directory(parent)?;
        if workspace.resolve_existing(old)? != source || !revision.is_current(&source)? {
            continue;
        }
        let temporary = tempfile::tempdir_in(parent)?;
        let alias = temporary.path().join("alias");
        let mut target = std::path::PathBuf::new();
        for _ in Path::new(old).parent().unwrap().components() {
            target.push("..");
        }
        target.push(current);
        // The link is prepared in a temporary directory but its relative target
        // is interpreted only after publication at the original source path.
        match file_symlink(&target, &alias) {
            Ok(()) => crate::platform::atomic_replace(&alias, &source)?,
            #[cfg(windows)]
            Err(error)
                if error.kind() == std::io::ErrorKind::PermissionDenied
                    || error.raw_os_error()
                        == Some(
                            windows_sys::Win32::Foundation::ERROR_PRIVILEGE_NOT_HELD as i32,
                        ) =>
            {
                // Non-developer Windows installations may deny symlink creation.
                // ERROR_PRIVILEGE_NOT_HELD may be categorized as Uncategorized.
                // The Workspace resolver still maps the removed generated file.
                fs::remove_file(&source)?;
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn file_symlink(target: &Path, alias: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, alias)
    }
    #[cfg(windows)]
    {
        std::os::windows::fs::symlink_file(target, alias)
    }
    #[cfg(not(any(unix, windows)))]
    {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "file aliases require Unix or Windows",
        ))
    }
}

fn write_json_view(workspace: &Workspace, path: &str, value: &Value) -> Result<()> {
    let text = serde_json::to_string_pretty(value)? + "\n";
    write_view(workspace, path, &text, true)
}

/// Existing hand-written files are retained. Only this publisher's marked
/// projections are regenerated; edits elsewhere remain independent.
fn write_view(workspace: &Workspace, path: &str, content: &str, json: bool) -> Result<()> {
    let existing = match workspace.open_read(path) {
        Ok(mut file) => {
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)?;
            if bytes == content.as_bytes() {
                return Ok(());
            }
            if !generated(&bytes, json) {
                return Ok(());
            }
            Some(storage::sha256(&bytes))
        }
        Err(ExecutionError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    match workspace.write(
        path,
        content.as_bytes(),
        Some(existing.as_deref().unwrap_or("")),
    ) {
        Ok(_) => Ok(()),
        // A user edited this view while it was being refreshed. Preserve their
        // file; registration and the existing job.environments remain usable.
        Err(ExecutionError::VersionConflict { .. }) => Ok(()),
        Err(error) => Err(error),
    }
}

fn environment_guide(catalog: &Value) -> String {
    let names = catalog["environments"].as_array().into_iter().flatten()
        .filter(|item| item["enabled"] == true)
        .filter_map(|item| item["environment_ref"]["id"].as_str())
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter().map(|name| format!("`{name}`")).collect::<Vec<_>>().join(", ");
    let configured = if names.is_empty() { String::new() }
        else { format!("Enabled dependency sets: {names}.\n\n") };
    format!("{HEADER}# Execution environments\n\n{configured}\
        `job(action=\"environments\")` reports availability and references for Shell or Job. `catalog.json` retains exact selections, including earlier versions. `discovered.json` lists existing Python installations that were observed but not registered.\n\n\
        Use `environment_scope=\"workspace:///\"` for a toolchain cache shared by your Sessions. See `../software/` for programs that run directly.\n")
}
