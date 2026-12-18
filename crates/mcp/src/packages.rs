//! Installed package files remain owned by Extensions. This module reads a
//! pinned installation receipt and owns only activation of its MCP contributions.
use crate::{
    config,
    store::{self, Store},
    McpError, McpPackageRequest, McpPackageState, McpRegistry, McpSecretRef, McpServerConfig,
    Result,
};
use rusqlite::{params, OpenFlags, OptionalExtension};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Read,
    path::{Path, PathBuf},
    sync::Arc,
};

struct Package {
    state: McpPackageState,
    root: PathBuf,
}
struct ActivationGuard {
    store: Arc<Store>,
    request: McpPackageRequest,
    reference: String,
    armed: bool,
}
impl Drop for ActivationGuard {
    fn drop(&mut self) {
        if self.armed {
            if let Ok(Some(mut state)) = self.store.package(&self.reference) {
                if state.state == "activating" {
                    state.state = "failed".into();
                    state.errors.insert(
                        "activation".into(),
                        McpError::Transport(
                            "activation interrupted; no new calls are admitted until reactivation"
                                .into(),
                        )
                        .info(),
                    );
                    let _ = self.store.package_state(&mut state, false);
                    let _ = self.store.finish_activation_commands(&self.request, &state);
                }
            }
        }
    }
}
impl McpRegistry {
    pub fn packages(&self) -> Result<Vec<McpPackageState>> {
        self.store.packages()
    }
    pub async fn activate_package(&self, request: McpPackageRequest) -> Result<McpPackageState> {
        self.activate_package_with_python(request, None).await
    }
    pub async fn start_package_activation(
        self: &Arc<Self>,
        request: McpPackageRequest,
        research_python: Option<&Path>,
    ) -> Result<McpPackageState> {
        let reference = package_ref(&request)?;
        if let Some(result) = self.store.package_command(&request, "activate", false)? {
            return Ok(result);
        }
        if let Some(state) = self.store.package(&reference)?.filter(|state| state.state == "activating") {
            self.store.package_command(&request, "activate", true)?;
            let current = self.store.package(&reference)?.unwrap_or(state);
            if current.state != "activating" {
                self.store.finish_activation_commands(&request, &current)?;
            }
            return Ok(current);
        }
        let lock = self.invocation_lock(&format!("package:{}/{}", request.kind, request.name))?;
        let guard = lock.try_lock_owned().map_err(|_| {
            McpError::Conflict("another operation is changing this package; read its current state".into())
        })?;
        let (state, configs) = self.prepare_activation(&request, research_python)?;
        let accepted = state.clone();
        let registry = self.clone();
        let activation = self.activation_guard(&request, &state);
        let mut activations = self.activations.lock()
            .map_err(|_| McpError::Conflict("activation task lock poisoned".into()))?;
        activations.retain(|_, task| !task.is_finished());
        let task_reference = reference.clone();
        let task = tokio::spawn(async move {
            let _guard = guard;
            if let Err(error) = registry.complete_activation(&request, state, configs, activation).await {
                tracing::error!(package=%reference, error=%error, "MCP package activation failed");
            }
        });
        activations.insert(task_reference, task);
        Ok(accepted)
    }
    pub async fn activate_package_with_python(
        &self,
        request: McpPackageRequest,
        research_python: Option<&Path>,
    ) -> Result<McpPackageState> {
        let lock = self.invocation_lock(&format!("package:{}/{}", request.kind, request.name))?;
        let _guard = lock.lock().await;
        if let Some(result) = self.store.package_command(&request, "activate", false)? {
            return Ok(result);
        }
        let (state, configs) = self.prepare_activation(&request, research_python)?;
        let activation = self.activation_guard(&request, &state);
        self.complete_activation(&request, state, configs, activation).await
    }
    fn activation_guard(&self, request: &McpPackageRequest, state: &McpPackageState) -> ActivationGuard {
        ActivationGuard {
            store: self.store.clone(),
            request: request.clone(),
            reference: state.package_ref.clone(),
            armed: true,
        }
    }
    fn prepare_activation(
        &self,
        request: &McpPackageRequest,
        research_python: Option<&Path>,
    ) -> Result<(McpPackageState, Vec<McpServerConfig>)> {
        let package = read_package(&self.workspace, request)?;
        let mut state = package.state.clone();
        let configs = contributions(&self.workspace, &package, research_python)?;
        if configs.is_empty() {
            return Err(McpError::Configuration(
                "package has no MCP server contributions".into(),
            ));
        }
        state.server_ids = configs.iter().map(|c| c.server_id.clone()).collect();
        let mut pending = Vec::new();
        for config in &configs {
            let retained = match self.store.config(&config.server_id) {
                Ok(previous) => previous.enabled
                    && config::fingerprint(&previous)? == config::fingerprint(config)?
                    && self.store.discovery(&config.server_id)?.is_some(),
                Err(McpError::NotFound(_)) => false,
                Err(error) => return Err(error),
            };
            if !retained { pending.push(config.clone()); }
        }
        self.store.prepare_package(request, &state, &configs)?;
        Ok((state, pending))
    }
    async fn complete_activation(
        &self,
        request: &McpPackageRequest,
        mut state: McpPackageState,
        configs: Vec<McpServerConfig>,
        mut activation: ActivationGuard,
    ) -> Result<McpPackageState> {
        if let Err(error) = self.connect_package(&mut state, configs).await {
            state.state = "failed".into();
            state.errors.insert("activation".into(), error.info());
            self.store.package_state(&mut state, false)?;
            self.store.finish_activation_commands(request, &state)?;
            activation.armed = false;
            return Err(error);
        }
        self.store.save_package(&mut state)?;
        self.store.finish_activation_commands(request, &state)?;
        activation.armed = false;
        Ok(state)
    }
    async fn connect_package(
        &self,
        state: &mut McpPackageState,
        configs: Vec<McpServerConfig>,
    ) -> Result<()> {
        for mut config in configs {
            if !config.enabled {
                continue;
            }
            if let Err(error) = self.discover(&config.server_id).await {
                state.errors.insert(config.server_id.clone(), error.info());
                config.enabled = false;
                self.store
                    .save_config(&config, &config::fingerprint(&config)?)?;
            }
        }
        let enabled = state
            .server_ids
            .iter()
            .filter(|id| self.store.config(id).is_ok_and(|config| config.enabled))
            .count();
        state.state = if enabled == 0 {
            if state.errors.is_empty() {
                "disabled"
            } else {
                "failed"
            }
        } else if state.errors.is_empty() {
            "active"
        } else {
            "partial"
        }
        .into();
        for package in self.store.packages()? {
            if package.kind == state.kind && package.name == state.name {
                for server in &package.server_ids {
                    self.close_disabled_idle(server).await?;
                }
            }
        }
        Ok(())
    }
    pub async fn disable_package(
        &self,
        request: McpPackageRequest,
        unregister: bool,
    ) -> Result<McpPackageState> {
        let reference = package_ref(&request)?;
        let action = if unregister { "unregister" } else { "disable" };
        if let Some(result) = self.store.package_command(&request, action, false)? {
            return Ok(result);
        }
        let activation = self.activations.lock()
            .map_err(|_| McpError::Conflict("activation task lock poisoned".into()))?
            .remove(&reference);
        if let Some(task) = activation {
            task.abort();
            let _ = task.await;
        }
        let lock = self.invocation_lock(&format!("package:{}/{}", request.kind, request.name))?;
        let _guard = lock.lock().await;
        if let Some(result) = self.store.package_command(&request, action, false)? {
            return Ok(result);
        }
        let mut state = match self.store.package(&reference)? {
            Some(state) => state,
            None => read_package(&self.workspace, &request)?.state,
        };
        state.state = if unregister {
            "unregistered"
        } else {
            "disabled"
        }
        .into();
        self.store.package_command(&request, action, true)?;
        self.store.package_state(&mut state, false)?;
        for server in &state.server_ids {
            self.close_disabled_idle(server).await?;
        }
        // Keep configuration and the pinned archive identity for existing Tasks.
        // Future invocations are refused; disabling does not cancel admitted work.
        self.store.finish_package_command(&request, &state)?;
        Ok(state)
    }
    pub(crate) async fn close_disabled_idle(&self, server: &str) -> Result<()> {
        if self.store.config(server)?.enabled {
            return Ok(());
        }
        let connection = self.connections()?.get(server).map(|(_, connection)| connection.clone());
        if let Some(connection) = connection {
            if let Some(connection) = self.detach_idle_connection(server, connection)? {
                connection.close().await;
            }
        }
        Ok(())
    }

    /// Installation owns admission; retained archives only sustain admitted Tasks.
    pub(crate) fn package_admission(&self, server: &str) -> Result<()> {
        let package: Option<(String, String)> = self.store.db()?.query_row(
            "SELECT p.kind,p.name FROM mcp_packages p,json_each(p.body,'$.server_ids') s WHERE s.value=?1 LIMIT 1",
            [server], |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional()?;
        if let Some((kind, name)) = package {
            require_installed(&installation_db(&self.workspace)?, &kind, &name)?;
        }
        Ok(())
    }
}

impl Store {
    pub(crate) fn package(&self, reference: &str) -> Result<Option<McpPackageState>> {
        let body: Option<String> = self
            .db()?
            .query_row(
                "SELECT body FROM mcp_packages WHERE package_ref=?1",
                [reference],
                |row| row.get(0),
            )
            .optional()?;
        body.map(|value| Ok(serde_json::from_str(&value)?))
            .transpose()
    }
    pub(crate) fn packages(&self) -> Result<Vec<McpPackageState>> {
        let db = self.db()?;
        let mut query = db.prepare("SELECT body FROM mcp_packages ORDER BY rowid DESC")?;
        let rows = query
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        rows.into_iter()
            .map(|value| Ok(serde_json::from_str(&value)?))
            .collect()
    }
    pub(crate) fn save_package(&self, state: &mut McpPackageState) -> Result<()> {
        state.updated_at = store::now();
        self.db()?.execute("INSERT INTO mcp_packages VALUES (?1,?2,?3,?4) ON CONFLICT(package_ref) DO UPDATE SET body=excluded.body",params![state.package_ref,state.kind,state.name,serde_json::to_string(state)?])?;
        Ok(())
    }
    fn package_command(&self, request: &McpPackageRequest, action: &str, begin: bool) -> Result<Option<McpPackageState>> {
        let Some(id) = request.command_id.as_deref() else { return Ok(None) };
        if id.is_empty() || id.len() > 512 || id.chars().any(char::is_control) {
            return Err(McpError::Configuration("invalid package command identity".into()));
        }
        let body = serde_json::json!({"action":action,"kind":request.kind,"name":request.name,"revision":request.revision}).to_string();
        let db = self.db()?;
        let saved: Option<(String, Option<String>)> = db.query_row(
            "SELECT request,result FROM mcp_package_commands WHERE id=?1", [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional()?;
        if let Some((previous, result)) = saved {
            if previous != body {
                return Err(McpError::Conflict("package command already identifies another selection".into()));
            }
            return match result {
                Some(result) => Ok(Some(serde_json::from_str(&result)?)),
                None if action == "activate" => {
                    let reference = package_ref(request)?;
                    let state: Option<String> = db.query_row(
                        "SELECT body FROM mcp_packages WHERE package_ref=?1", [&reference], |row| row.get(0),
                    ).optional()?;
                    state.map(|state| serde_json::from_str(&state).map(Some).map_err(Into::into))
                        .unwrap_or_else(|| Err(McpError::Conflict("package activation has no saved state".into())))
                }
                None => Err(McpError::Conflict("The original package command has no completed receipt. Read its current execution state before issuing a new selection.".into())),
            };
        }
        if begin {
            db.execute("INSERT INTO mcp_package_commands(id,request) VALUES(?1,?2)", params![id,body])?;
        }
        Ok(None)
    }
    fn finish_package_command(&self, request: &McpPackageRequest, state: &McpPackageState) -> Result<()> {
        if let Some(id) = request.command_id.as_deref() {
            self.db()?.execute("UPDATE mcp_package_commands SET result=?2 WHERE id=?1", params![id,serde_json::to_string(state)?])?;
        }
        Ok(())
    }
    pub(crate) fn finish_activation_commands(&self, request: &McpPackageRequest, state: &McpPackageState) -> Result<()> {
        let body = json!({"action":"activate","kind":request.kind,"name":request.name,"revision":request.revision}).to_string();
        self.db()?.execute(
            "UPDATE mcp_package_commands SET result=?2 WHERE request=?1 AND result IS NULL",
            params![body, serde_json::to_string(state)?],
        )?;
        Ok(())
    }
    pub(crate) fn package_state(&self, state: &mut McpPackageState, enabled: bool) -> Result<()> {
        let mut db = self.db()?;
        let tx = db.transaction()?;
        state.updated_at = store::now();
        for server in &state.server_ids {
            tx.execute(
                "UPDATE mcp_servers SET config=json_set(config,'$.enabled',json(?2)) WHERE id=?1",
                params![server, if enabled { "true" } else { "false" }],
            )?;
        }
        tx.execute("INSERT INTO mcp_packages VALUES (?1,?2,?3,?4) ON CONFLICT(package_ref) DO UPDATE SET body=excluded.body",params![state.package_ref,state.kind,state.name,serde_json::to_string(state)?])?;
        tx.commit()?;
        Ok(())
    }
    fn prepare_package(&self, request: &McpPackageRequest, state: &McpPackageState, configs: &[McpServerConfig]) -> Result<()> {
        let mut db = self.db()?;
        let tx = db.transaction()?;
        if let Some(id) = request.command_id.as_deref() {
            let body = json!({"action":"activate","kind":request.kind,"name":request.name,"revision":request.revision}).to_string();
            tx.execute("INSERT INTO mcp_package_commands(id,request) VALUES(?1,?2)", params![id, body])?;
        }
        let old = {
            let mut query = tx.prepare(
                "SELECT body FROM mcp_packages WHERE kind=?1 AND name=?2 AND package_ref!=?3",
            )?;
            let values = query
                .query_map(params![state.kind, state.name, state.package_ref], |row| {
                    row.get::<_, String>(0)
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            values
        };
        for value in old {
            let mut previous: McpPackageState = serde_json::from_str(&value)?;
            if previous.state == "unregistered" {
                continue;
            }
            for id in &previous.server_ids {
                tx.execute("UPDATE mcp_servers SET config=json_set(config,'$.enabled',json('false')) WHERE id=?1",[id])?;
            }
            previous.state = "disabled".into();
            previous.updated_at = store::now();
            tx.execute(
                "UPDATE mcp_packages SET body=?2 WHERE package_ref=?1",
                params![previous.package_ref, serde_json::to_string(&previous)?],
            )?;
        }
        for config in configs {
            Self::save_config_in(&tx, config, &config::fingerprint(config)?)?;
        }
        tx.execute("INSERT INTO mcp_packages VALUES (?1,?2,?3,?4) ON CONFLICT(package_ref) DO UPDATE SET body=excluded.body",params![state.package_ref,state.kind,state.name,serde_json::to_string(state)?])?;
        tx.commit()?;
        Ok(())
    }
}

fn package_ref(request: &McpPackageRequest) -> Result<String> {
    if !matches!(request.kind.as_str(), "mcp" | "plugin") {
        return Err(McpError::Configuration(
            "MCP activation requires kind mcp or plugin".into(),
        ));
    }
    for (name, value) in [("name", &request.name), ("revision", &request.revision)] {
        if value.is_empty()
            || value.len() > 128
            || !value
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
            || matches!(value.as_str(), "." | "..")
        {
            return Err(McpError::Configuration(format!("invalid package {name}")));
        }
    }
    Ok(format!(
        "{}/{}@{}",
        request.kind, request.name, request.revision
    ))
}
fn read_package(workspace: &Path, request: &McpPackageRequest) -> Result<Package> {
    let reference = package_ref(request)?;
    let extension = extension_store(workspace)?;
    // Extensions remains the sole writer of installation/history/operations.
    let db = installation_db(workspace)?;
    require_installed(&db, &request.kind, &request.name)?;
    let body: Option<String> = db
        .query_row(
            "SELECT receipt FROM history WHERE kind=?1 AND name=?2 AND revision=?3",
            params![request.kind, request.name, request.revision],
            |row| row.get(0),
        )
        .optional()?;
    let receipt: Value = serde_json::from_str(
        &body.ok_or_else(|| McpError::NotFound("installed package revision".into()))?,
    )?;
    if receipt["kind"] != request.kind
        || receipt["name"] != request.name
        || receipt["revision"] != request.revision
    {
        return Err(McpError::Conflict(
            "installation receipt identity mismatch".into(),
        ));
    }
    let version = receipt["version_path"].as_str().ok_or_else(|| {
        McpError::Configuration("installation receipt omitted version_path".into())
    })?;
    let expected = format!(".versions/{}", request.revision);
    if version != expected {
        return Err(McpError::Configuration(
            "package version_path must identify its fixed archive".into(),
        ));
    }
    let root = safe_path(&extension, version, true)?;
    let entries = receipt["files"].as_array().ok_or_else(|| {
        McpError::Configuration("installation receipt omitted file manifest".into())
    })?;
    let digest = receipt["digest"]
        .as_str()
        .ok_or_else(|| McpError::Configuration("installation receipt omitted digest".into()))?;
    let actual_digest = format!("{:x}", Sha256::digest(serde_json::to_vec(entries)?));
    if actual_digest != digest {
        return Err(McpError::Conflict(
            "installation manifest digest mismatch".into(),
        ));
    }
    let mut expected_paths = BTreeSet::new();
    for entry in entries {
        let relative = entry["path"]
            .as_str()
            .ok_or_else(|| McpError::Configuration("package file omitted path".into()))?;
        if !expected_paths.insert(relative.to_owned()) {
            return Err(McpError::Configuration(
                "duplicate package file path".into(),
            ));
        }
        let directory = entry["kind"] == "directory";
        let path = safe_path(&root, relative, directory)?;
        let metadata = std::fs::metadata(&path)?;
        if !directory {
            let mut file = std::fs::File::open(path)?;
            let mut hash = Sha256::new();
            let mut buffer = [0u8; 65536];
            loop {
                let count = file.read(&mut buffer)?;
                if count == 0 {
                    break;
                }
                hash.update(&buffer[..count]);
            }
            if entry["sha256"] != format!("{:x}", hash.finalize())
                || entry["size_bytes"].as_u64() != Some(metadata.len())
            {
                return Err(McpError::Conflict(format!(
                    "pinned package file changed: {relative}"
                )));
            }
        }
    }
    let mut actual_paths = BTreeSet::new();
    collect_paths(&root, &root, &mut actual_paths)?;
    if actual_paths != expected_paths {
        return Err(McpError::Conflict(
            "pinned package tree differs from its installation receipt".into(),
        ));
    }
    Ok(Package {
        state: McpPackageState {
            package_ref: reference,
            kind: request.kind.clone(),
            name: request.name.clone(),
            revision: request.revision.clone(),
            digest: digest.into(),
            state: "activating".into(),
            server_ids: vec![],
            errors: BTreeMap::new(),
            updated_at: store::now(),
        },
        root,
    })
}
fn installation_db(workspace: &Path) -> Result<rusqlite::Connection> {
    let extension = extension_store(workspace)?;
    let db_path = safe_path(&extension, "extensions.sqlite3", false)?;
    Ok(rusqlite::Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?)
}
fn extension_store(workspace: &Path) -> Result<PathBuf> {
    // The package owner migrates its registry and archives together. Readers
    // keep legacy workspaces usable without creating a second writable store.
    let current = "System/state/extensions";
    if workspace.join(current).join("extensions.sqlite3").is_file() {
        let legacy = workspace.join("Extensions");
        if legacy.join("extensions.sqlite3").is_file()
            && std::fs::canonicalize(&legacy)? != std::fs::canonicalize(workspace.join(current))? {
            return Err(McpError::Conflict("two independent extension registries exist".into()));
        }
        safe_path(workspace, current, true)
    } else {
        safe_path(workspace, "Extensions", true)
    }
}
fn require_installed(db: &rusqlite::Connection, kind: &str, name: &str) -> Result<()> {
    let installed: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM installed WHERE kind=?1 AND name=?2)",
        params![kind, name],
        |row| row.get(0),
    )?;
    if !installed {
        return Err(McpError::Conflict(
            "package is uninstalled; retained versions are available only to existing Tasks".into(),
        ));
    }
    Ok(())
}
fn safe_path(root: &Path, relative: &str, directory: bool) -> Result<PathBuf> {
    let mut path = root.to_owned();
    for part in relative.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." || part.contains(['\\', ':', '\0']) || relative.starts_with('/') {
            return Err(McpError::Configuration(
                "package path must stay inside its version directory".into(),
            ));
        }
        path.push(part);
        let info = std::fs::symlink_metadata(&path)?;
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if info.file_attributes() & 0x400 != 0 {
                return Err(McpError::Configuration(
                    "package path cannot contain reparse points".into(),
                ));
            }
        }
        if info.file_type().is_symlink() {
            return Err(McpError::Configuration(
                "package path cannot contain symbolic links".into(),
            ));
        }
    }
    let info = std::fs::metadata(&path)?;
    if (directory && !info.is_dir()) || (!directory && !info.is_file()) {
        return Err(McpError::Configuration(
            "package path has an unexpected file type".into(),
        ));
    }
    Ok(path)
}
fn collect_paths(root: &Path, path: &Path, paths: &mut BTreeSet<String>) -> Result<()> {
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        let relative = entry
            .path()
            .strip_prefix(root)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        let info = entry.file_type()?;
        safe_path(root, &relative, info.is_dir())?;
        paths.insert(relative);
        if info.is_dir() {
            collect_paths(root, &entry.path(), paths)?;
        }
    }
    Ok(())
}
fn read_json(path: PathBuf) -> Result<Value> {
    let mut file = std::fs::File::open(path)?;
    let mut bytes = vec![];
    file.by_ref()
        .take(1024 * 1024 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > 1024 * 1024 {
        return Err(McpError::Configuration(
            "package manifest exceeds 1 MiB".into(),
        ));
    }
    Ok(serde_json::from_slice(&bytes)?)
}
fn contributions(
    workspace: &Path,
    package: &Package,
    research_python: Option<&Path>,
) -> Result<Vec<McpServerConfig>> {
    let filename = if package.state.kind == "plugin" && package.root.join("plugin.json").exists() {
        "plugin.json"
    } else {
        "manifest.json"
    };
    let manifest = read_json(safe_path(&package.root, filename, false)?)?;
    if manifest
        .get("name")
        .is_some_and(|name| name != &package.state.name)
    {
        return Err(McpError::Configuration(
            "manifest package name differs from installation".into(),
        ));
    }
    let mut source = manifest
        .get("mcpServers")
        .cloned()
        .or_else(|| {
            manifest
                .get("connection")
                .map(|value| json!({"default":value}))
        })
        .ok_or_else(|| {
            McpError::Configuration("manifest does not declare mcpServers or connection".into())
        })?;
    if let Some(path) = source.as_str() {
        let external = read_json(safe_path(&package.root, path, false)?)?;
        source = external.get("mcpServers").cloned().unwrap_or(external);
    }
    let entries = source.as_object().ok_or_else(|| {
        McpError::Configuration("mcpServers must be an object or a package JSON file path".into())
    })?;
    let mut configs = vec![];
    for (name, value) in entries {
        if name.is_empty() {
            return Err(McpError::Configuration(
                "empty MCP contribution name".into(),
            ));
        }
        let mut value = value.clone();
        let object = value
            .as_object_mut()
            .ok_or_else(|| McpError::Configuration("MCP contribution must be an object".into()))?;
        let server_id = format!(
            "pkg_{}",
            &format!(
                "{:x}",
                Sha256::digest(format!("{}\0{name}", package.state.package_ref))
            )[..32]
        );
        object.insert("server_id".into(), json!(server_id));
        object.insert("package_ref".into(), json!(package.state.package_ref));
        object
            .entry("label")
            .or_insert_with(|| json!(format!("{} / {name}", package.state.name)));
        if let Some(kind) = object.remove("type") {
            let transport = match kind.as_str() {
                Some("http" | "streamable-http" | "streamable_http") => "streamable_http",
                Some("stdio") => "stdio",
                _ => {
                    return Err(McpError::Configuration(
                        "unsupported package MCP transport type".into(),
                    ))
                }
            };
            if object
                .get("transport")
                .is_some_and(|current| current != transport)
            {
                return Err(McpError::Configuration(
                    "MCP type and transport disagree".into(),
                ));
            }
            object.insert("transport".into(), json!(transport));
        }
        let has_url = object.contains_key("url");
        object
            .entry("transport")
            .or_insert_with(|| json!(if has_url { "streamable_http" } else { "stdio" }));
        if let Some(env) = object.get_mut("env") {
            let values = env
                .as_object_mut()
                .ok_or_else(|| McpError::Configuration("MCP env must be an object".into()))?;
            let mut refs = serde_json::Map::new();
            for key in values.keys().cloned().collect::<Vec<_>>() {
                let item = values[&key].clone();
                if let Some(text) = item.as_str() {
                    let expanded = expand(text, workspace, package);
                    if let Some(reference) = secret(&expanded)? {
                        refs.insert(key.clone(), serde_json::to_value(reference)?);
                        values.remove(&key);
                    } else {
                        values.insert(key, json!(expanded));
                    }
                } else {
                    refs.insert(key.clone(), serde_json::to_value(secret_object(&item)?)?);
                    values.remove(&key);
                }
            }
            let target = object
                .entry("env_refs")
                .or_insert_with(|| json!({}))
                .as_object_mut()
                .ok_or_else(|| McpError::Configuration("env_refs must be an object".into()))?;
            target.extend(refs);
        }
        if let Some(headers) = object.get_mut("headers") {
            let headers = headers
                .as_object_mut()
                .ok_or_else(|| McpError::Configuration("MCP headers must be an object".into()))?;
            for value in headers.values_mut() {
                let reference = if let Some(text) = value.as_str() {
                    secret(text)?.ok_or_else(|| {
                        McpError::Configuration(
                            "package HTTP headers must use credential references".into(),
                        )
                    })?
                } else {
                    secret_object(value)?
                };
                *value = serde_json::to_value(reference)?;
            }
        }
        let mut config: McpServerConfig = serde_json::from_value(value)?;
        if config.transport == "stdio" {
            let expanded = expand(&config.cwd, workspace, package);
            let relative = if Path::new(&expanded).is_absolute() {
                Path::new(&expanded)
                    .strip_prefix(&package.root)
                    .map_err(|_| {
                        McpError::Configuration(
                            "package cwd must stay inside its pinned version".into(),
                        )
                    })?
                    .to_string_lossy()
                    .replace('\\', "/")
            } else {
                expanded
            };
            let cwd = safe_path(
                &package.root,
                if relative.is_empty() { "." } else { &relative },
                true,
            )?;
            config.cwd = cwd
                .strip_prefix(workspace)
                .map_err(|_| McpError::Configuration("package cwd escaped workspace".into()))?
                .to_string_lossy()
                .replace('\\', "/");
            if let Some(command) = &mut config.command {
                *command = if command == "${RESEARCH_PYTHON}" {
                    let python = research_python.ok_or_else(|| {
                        McpError::Configuration(
                            "this package requires a selected research Python for its execution backend".into(),
                        )
                    })?;
                    if !python.is_absolute() {
                        return Err(McpError::Configuration(
                            "selected research Python must be an absolute executable path on its execution backend".into(),
                        ));
                    }
                    python.to_str().ok_or_else(|| {
                        McpError::Configuration("selected research Python path is not UTF-8".into())
                    })?.to_owned()
                } else {
                    expand(command, workspace, package)
                };
                if command.contains("${") {
                    return Err(McpError::Configuration(
                        "command supports PACKAGE_ROOT/WORKSPACE_ROOT or exactly ${RESEARCH_PYTHON}".into(),
                    ));
                }
            }
            for arg in &mut config.args {
                *arg = expand(arg, workspace, package);
                if arg.contains("${") {
                    return Err(McpError::Configuration("arguments support PACKAGE_ROOT/WORKSPACE_ROOT only; credentials belong in env_refs".into()));
                }
            }
        }
        config::validate(&config, workspace)?;
        configs.push(config);
    }
    Ok(configs)
}
fn expand(value: &str, workspace: &Path, package: &Package) -> String {
    #[cfg(windows)]
    let value = windows_path_template(value);
    value
        .replace("${PACKAGE_ROOT}", &package.root.to_string_lossy())
        .replace("${CLAUDE_PLUGIN_ROOT}", &package.root.to_string_lossy())
        .replace("${WORKSPACE_ROOT}", &workspace.to_string_lossy())
}
#[cfg(windows)]
fn windows_path_template(value: &str) -> std::borrow::Cow<'_, str> {
    // A root-based path may be one argv value or --key=PATH. Preserve arbitrary
    // text/JSON/URIs; only this explicit path suffix uses native separators.
    let (prefix, path) = if value.starts_with("--") {
        value
            .split_once('=')
            .map_or(("", value), |(key, path)| (&value[..key.len() + 1], path))
    } else {
        ("", value)
    };
    let is_path = [
        "${PACKAGE_ROOT}",
        "${CLAUDE_PLUGIN_ROOT}",
        "${WORKSPACE_ROOT}",
    ]
    .iter()
    .any(|marker| {
        path.strip_prefix(*marker)
            .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with(['/', '\\']))
    });
    if is_path {
        format!("{prefix}{}", path.replace('/', "\\")).into()
    } else {
        value.into()
    }
}

#[cfg(all(test, windows))]
mod windows_paths {
    use super::*;

    #[test]
    fn shipped_mcp_paths_keep_verbatim_roots_and_native_suffixes() {
        let root = format!(
            r"\\?\C:\研究 workspace\{}\package",
            "long directory\\".repeat(24)
        );
        let package = Package {
            state: McpPackageState::default(),
            root: PathBuf::from(&root),
        };
        let workspace = Path::new(r"\\?\UNC\server\share\Research");
        for source in [
            include_str!(
                "../../../extensions/aros_extensions/bundled/mcp/research-sources/manifest.json"
            ),
            include_str!(
                "../../../extensions/aros_extensions/bundled/plugins/research-library/plugin.json"
            ),
            include_str!(
                "../../../extensions/aros_extensions/bundled/plugins/research-data/plugin.json"
            ),
        ] {
            let manifest: Value = serde_json::from_str(source).unwrap();
            for server in manifest["mcpServers"].as_object().unwrap().values() {
                let args: Vec<_> = server["args"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|arg| expand(arg.as_str().unwrap(), workspace, &package))
                    .collect();
                assert!(args.contains(&format!(r"{root}\server.py")), "{args:?}");
                if server["args"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|arg| arg == "${WORKSPACE_ROOT}")
                {
                    assert!(args.contains(&workspace.to_string_lossy().into_owned()));
                }
            }
        }
        assert_eq!(
            expand(
                "--config=${WORKSPACE_ROOT}/data/config.json",
                workspace,
                &package
            ),
            r"--config=\\?\UNC\server\share\Research\data\config.json"
        );
        assert_eq!(
            expand("${CLAUDE_PLUGIN_ROOT}/scripts/tool.py", workspace, &package),
            format!(r"{root}\scripts\tool.py")
        );
        assert_eq!(
            expand("https://example.org/api/query?a=b/c", workspace, &package),
            "https://example.org/api/query?a=b/c"
        );
        let embedded = r#"{"path":"${PACKAGE_ROOT}/data","url":"https://example.org/a/b"}"#;
        assert_eq!(
            expand(embedded, workspace, &package),
            embedded.replace("${PACKAGE_ROOT}", &root)
        );
    }
}
fn secret(text: &str) -> Result<Option<McpSecretRef>> {
    if let Some(start) = text.find("${") {
        if !text.ends_with('}') || text[start + 2..text.len() - 1].contains(['{', '}']) {
            return Err(McpError::Configuration(
                "credential template must be a prefix followed by one ${ENV_NAME}".into(),
            ));
        }
        return Ok(Some(McpSecretRef {
            reference: format!("env:{}", &text[start + 2..text.len() - 1]),
            prefix: text[..start].into(),
        }));
    }
    if text.starts_with("env:") || text.starts_with("connection:") || text.starts_with("secret:") {
        return Ok(Some(McpSecretRef {
            reference: text.into(),
            prefix: String::new(),
        }));
    }
    if let Some(name) = text.strip_prefix('$') {
        return Ok(Some(McpSecretRef {
            reference: format!("env:{name}"),
            prefix: String::new(),
        }));
    }
    Ok(None)
}
fn secret_object(value: &Value) -> Result<McpSecretRef> {
    if let Some(name) = value.get("env").and_then(Value::as_str) {
        return Ok(McpSecretRef {
            reference: format!("env:{name}"),
            prefix: value
                .get("prefix")
                .and_then(Value::as_str)
                .unwrap_or("")
                .into(),
        });
    }
    Ok(serde_json::from_value(value.clone())?)
}
