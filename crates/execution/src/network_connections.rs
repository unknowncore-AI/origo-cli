use crate::{backends::{container, invalid}, process::open_lock, storage, BackendConfig, ContainerNetwork, LocalExecutor, Result};
use aros_protocol::{ConnectionField, ConnectionFieldKind, CurrentNetworkSelection, NetworkAdapter, NetworkConnection, NetworkConnectionState, NetworkConnectionWrite};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{collections::{BTreeMap, BTreeSet}, fs, io, path::PathBuf, process::Command};

mod storage_usage;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserConnectionOptions {
    pub backend_id: String,
    pub image: String,
    #[serde(default)]
    pub adapters: Vec<NetworkAdapterConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adapter_catalog: Option<PathBuf>,
    #[serde(default = "connection_memory")]
    pub memory_bytes: u64,
    #[serde(default = "connection_cpus")]
    pub cpu_cores: f64,
}

fn connection_memory() -> u64 { 1024 * 1024 * 1024 }
fn connection_cpus() -> f64 { 1.0 }

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetworkAdapterConfig {
    pub adapter_id: String,
    pub label: String,
    pub image: String,
    #[serde(default)]
    pub fields: Vec<ConnectionField>,
    #[serde(default)]
    pub desktop_port: Option<u16>,
    #[serde(default)]
    pub probe_command: Vec<String>,
    #[serde(default)]
    pub tun: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NetworkAdapterCatalog {
    adapters: Vec<NetworkAdapterConfig>,
}

impl UserConnectionOptions {
    fn available_adapters(&self) -> Result<Vec<NetworkAdapterConfig>> {
        let Some(path) = &self.adapter_catalog else { return Ok(self.adapters.clone()) };
        let catalog: NetworkAdapterCatalog = storage::read_json(path)?;
        let mut ids = BTreeSet::new();
        for adapter in &catalog.adapters {
            if !ids.insert(&adapter.adapter_id) {
                return Err(invalid("network adapter catalog contains duplicate identities"));
            }
        }
        Ok(catalog.adapters)
    }
}

impl NetworkAdapterConfig {
    fn validate_fields(&self, parameters: &BTreeMap<String, String>, credential_refs: &BTreeMap<String, String>) -> Result<()> {
        for field in &self.fields {
            let supplied = if field.kind == ConnectionFieldKind::Secret { credential_refs.get(&field.name) } else { parameters.get(&field.name) };
            if field.required && supplied.is_none_or(|text| text.trim().is_empty()) && field.default_value.is_none() {
                return Err(invalid(format!("{} is required", field.label)));
            }
        }
        for (name, secret) in parameters.keys().map(|n| (n, false)).chain(credential_refs.keys().map(|n| (n, true))) {
            if !self.fields.iter().any(|field| &field.name == name && (field.kind == ConnectionFieldKind::Secret) == secret) {
                return Err(invalid("connection field does not match its installed adapter"));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ConnectionTransport {
    pub engine: String,
    pub endpoint: String,
    pub container_id: String,
}

#[derive(Serialize, Deserialize)]
struct SavedConnection {
    connection: NetworkConnection,
    transport: Option<ConnectionTransport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    adapter: Option<NetworkAdapterConfig>,
}

pub(crate) fn connection_id(id: &str) -> Result<()> {
    if id.is_empty() || id.len() > 96 || !id.bytes().all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c)) {
        return Err(invalid("connection identity must contain letters, digits, underscores or hyphens"));
    }
    Ok(())
}

fn private_directory(path: &std::path::Path) -> Result<()> {
    fs::create_dir_all(path)?;
    #[cfg(unix)] {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

impl LocalExecutor {
    pub fn user_connections_enabled(&self) -> bool {
        self.options.user_connections.is_some()
    }

    pub fn current_network_connection_id(&self) -> Result<Option<String>> {
        if !self.user_connections_enabled() { return Ok(None) }
        let root = self.state_root.join("network-connections");
        fs::create_dir_all(&root)?;
        let lock = open_lock(&root.join("selection.lock"))?;
        lock.lock_exclusive()?;
        let path = root.join("selection.json");
        match storage::read_json::<CurrentNetworkSelection>(&path) {
            Ok(selection) => return Ok(selection.connection_id),
            Err(crate::ExecutionError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {},
            Err(error) => return Err(error),
        }
        let mut selected = None;
        for record in self.saved_network_connections()? {
            if matches!(record.connection.state, NetworkConnectionState::Connected | NetworkConnectionState::AuthenticationRequired)
                && record.transport.is_some()
            {
                if selected.is_some() { return Ok(None) }
                selected = Some(record.connection.connection_id);
            }
        }
        if selected.is_some() {
            storage::write_json(&path, &CurrentNetworkSelection { connection_id: selected.clone() })?;
        }
        Ok(selected)
    }

    pub fn set_current_network(&self, selection: CurrentNetworkSelection) -> Result<()> {
        self.connection_options()?;
        let _dispatch = self.dispatch_lock()?;
        if let Some(id) = &selection.connection_id {
            self.resolve_connection_transport(Some(id))?;
        }
        let root = self.state_root.join("network-connections");
        fs::create_dir_all(&root)?;
        let lock = open_lock(&root.join("selection.lock"))?;
        lock.lock_exclusive()?;
        storage::write_json(&root.join("selection.json"), &selection)
    }

    fn connection_options(&self) -> Result<&UserConnectionOptions> {
        self.options.user_connections.as_ref().ok_or_else(|| invalid("user connections are not enabled on this deployment"))
    }

    fn connection_backend(&self) -> Result<&BackendConfig> {
        let options = self.connection_options()?;
        self.options.backends.iter().find(|backend| matches!(backend,
            BackendConfig::Container { backend_id, network: Some(ContainerNetwork::Named(_)), .. } if backend_id == &options.backend_id))
            .ok_or_else(|| invalid("user connections require a managed container network"))
    }

    fn network_directory(&self, id: &str) -> Result<PathBuf> {
        connection_id(id)?;
        Ok(self.state_root.join("network-connections").join(id))
    }

    fn network_record(&self, id: &str) -> Result<SavedConnection> {
        storage::read_json(&self.network_directory(id)?.join("connection.json"))
    }

    fn adapter(&self, id: &str) -> Result<NetworkAdapterConfig> {
        self.connection_options()?.available_adapters()?.into_iter().find(|adapter| adapter.adapter_id == id)
            .ok_or_else(|| invalid("network adapter is not installed"))
    }

    fn connection_adapter(&self, record: &SavedConnection) -> Result<NetworkAdapterConfig> {
        if let Some(adapter) = &record.adapter { return Ok(adapter.clone()) }
        if record.transport.is_some() {
            return self.connection_options()?.adapters.iter()
                .find(|adapter| adapter.adapter_id == record.connection.adapter_id).cloned()
                .ok_or_else(|| invalid("retain the original inline adapter configuration until this existing client is disconnected"));
        }
        self.adapter(&record.connection.adapter_id)
    }

    pub fn network_adapters(&self) -> Result<Vec<NetworkAdapter>> {
        let Some(options) = &self.options.user_connections else { return Ok(Vec::new()) };
        Ok(options.available_adapters()?.into_iter().map(|adapter| NetworkAdapter {
            adapter_id: adapter.adapter_id, label: adapter.label, available: true,
            fields: adapter.fields, browser_login: adapter.desktop_port.is_some(), detail: None,
        }).collect())
    }

    pub fn network_connections(&self) -> Result<Vec<NetworkConnection>> {
        let records = self.saved_network_connections()?;
        if records.is_empty() { return Ok(Vec::new()) }
        let mut result = Vec::new();
        let running = self.connection_backend().and_then(|backend| {
            let owner = fs::read_to_string(self.state_root.join("executor-id"))?;
            let output = container::checked(backend, &["ps".into(), "--filter".into(),
                format!("label=aros.connection_owner={}", owner.trim()), "--no-trunc".into(), "--format".into(), "{{.ID}}".into()])?;
            Ok(String::from_utf8_lossy(&output.stdout).lines().map(str::to_owned).collect::<BTreeSet<_>>())
        });
        for record in records {
            let mut item = record.connection;
            item.active_jobs = record.transport.as_ref().map(|t| self.connection_jobs(&t.container_id)).transpose()?.unwrap_or(0);
            if let Some(transport) = &record.transport {
                if !running.as_ref().is_ok_and(|names| names.contains(&transport.container_id)) {
                    item.state = NetworkConnectionState::Failed;
                    item.detail = Some(if running.is_err() { "Cannot reach the connection runtime." } else { "The connection client stopped." }.into());
                    item.login_url = None;
                }
            }
            result.push(item);
        }
        result.sort_by(|a, b| a.label.cmp(&b.label));
        Ok(result)
    }

    fn saved_network_connections(&self) -> Result<Vec<SavedConnection>> {
        let root = self.state_root.join("network-connections");
        if !root.exists() { return Ok(Vec::new()) }
        let mut records = Vec::new();
        for entry in fs::read_dir(root)? {
            let path = entry?.path().join("connection.json");
            if path.is_file() { records.push(storage::read_json::<SavedConnection>(&path)?); }
        }
        records.sort_by(|a, b| a.connection.label.cmp(&b.connection.label));
        Ok(records)
    }

    pub fn refresh_connection_guide(&self) -> Result<()> {
        if !self.user_connections_enabled() { return Ok(()) }
        self.publish_connection_guide(
            &self.saved_network_connections()?.into_iter().map(|record| record.connection).collect::<Vec<_>>(),
            &self.compute_targets()?,
            self.current_network_connection_id()?.as_deref(),
        )
    }

    pub fn save_network_connection(&self, value: NetworkConnectionWrite) -> Result<NetworkConnection> {
        connection_id(&value.connection_id)?;
        if value.connection_id == "default" || value.label.trim().is_empty() { return Err(invalid("choose a connection name")); }
        let adapter = self.adapter(&value.adapter_id)?;
        adapter.validate_fields(&value.parameters, &value.credential_refs)?;
        let directory = self.network_directory(&value.connection_id)?;
        private_directory(&directory)?;
        let _lock = open_lock(&directory.join("connection.lock"))?;
        _lock.lock_exclusive()?;
        if directory.join("connection.json").is_file() {
            let previous = self.network_record(&value.connection_id)?;
            if previous.transport.is_some() || previous.adapter.is_some() { return Err(invalid("disconnect this connection before changing its configuration")); }
        }
        let item = NetworkConnection {
            connection_id: value.connection_id, label: value.label.trim().into(), adapter_id: value.adapter_id,
            parameters: value.parameters, credential_refs: value.credential_refs, state: NetworkConnectionState::Disconnected,
            ..Default::default()
        };
        storage::write_json(&directory.join("connection.json"), &SavedConnection { connection: item.clone(), transport: None, adapter: None })?;
        Ok(item)
    }

    pub fn connect_network(&self, id: &str, credentials: BTreeMap<String, String>) -> Result<NetworkConnection> {
        let directory = self.network_directory(id)?;
        let _lock = open_lock(&directory.join("connection.lock"))?;
        _lock.lock_exclusive()?;
        let mut record = self.network_record(id)?;
        let adapter = self.connection_adapter(&record)?;
        if record.transport.is_none() {
            adapter.validate_fields(&record.connection.parameters, &record.connection.credential_refs)?;
            let mut parameters = record.connection.parameters.clone();
            let packages = directory.join("runtime/installers");
            for field in &adapter.fields {
                if let Some(default) = &field.default_value { parameters.entry(field.name.clone()).or_insert(default.clone()); }
                if field.kind == ConnectionFieldKind::Secret && field.required && !credentials.contains_key(&field.name) {
                    return Err(invalid(format!("{} credential is not available", field.label)));
                }
                if field.kind == ConnectionFieldKind::File {
                    connection_id(&field.name)?;
                    if let Some(path) = parameters.get(&field.name) {
                        let source = self.workspace.resolve_existing(path)?;
                        if !source.is_file() { return Err(invalid("select an uploaded client installation file")); }
                        private_directory(&packages)?;
                        fs::copy(source, packages.join(&field.name))?;
                        parameters.insert(field.name.clone(), format!("/installer/{}", field.name));
                    }
                }
            }
            let config = json!({"connection_id":id,"adapter_id":adapter.adapter_id,"parameters":parameters,"credentials":credentials});
            record.adapter = Some(adapter.clone());
            record.connection.state = NetworkConnectionState::Connecting;
            record.connection.detail = None;
            storage::write_json(&directory.join("connection.json"), &record)?;
            let transport = match self.start_connection_unit(id, &adapter.image, adapter.tun, &config) {
                Ok(transport) => transport,
                Err(error) => {
                    record.connection.state = NetworkConnectionState::Failed;
                    record.connection.detail = Some("The connection client could not start. Disconnect and connect again.".into());
                    storage::write_json(&directory.join("connection.json"), &record)?;
                    return Err(error);
                }
            };
            record.transport = Some(transport);
            storage::write_json(&directory.join("connection.json"), &record)?;
        } else if record.adapter.is_none() {
            record.adapter = Some(adapter.clone());
            storage::write_json(&directory.join("connection.json"), &record)?;
        }
        let transport = record.transport.as_ref().expect("connection has a transport");
        let backend = self.connection_backend()?;
        let state = self.inspect_connection(backend, &transport.container_id)?;
        if state["State"]["Running"] != true {
            record.connection.state = NetworkConnectionState::Failed;
            record.connection.detail = Some("The connection client stopped. Disconnect and connect again.".into());
        } else if !adapter.probe_command.is_empty() {
            let mut arguments = vec!["exec".into(), transport.container_id.clone()];
            arguments.extend(adapter.probe_command.clone());
            let probe = container::checked(backend, &arguments).and_then(|output| {
                let probe: Value = serde_json::from_slice(&output.stdout)?;
                let state = serde_json::from_value(probe["state"].clone())?;
                Ok((state, probe["detail"].as_str().map(str::to_owned)))
            });
            match probe {
                Ok((state, detail)) => { record.connection.state = state; record.connection.detail = detail; }
                Err(_) => {
                    record.connection.state = NetworkConnectionState::Failed;
                    record.connection.detail = Some("The client could not report its state. Check the client or reconnect.".into());
                }
            }
        }
        record.connection.login_url = adapter.desktop_port.filter(|_| matches!(record.connection.state,
            NetworkConnectionState::AuthenticationRequired | NetworkConnectionState::Connected))
            .map(|_| format!("/api/v1/connections/networks/{id}/browser/vnc.html?autoconnect=1&resize=remote&path=api/v1/connections/networks/{id}/browser/websockify"));
        record.connection.active_jobs = self.connection_jobs(&transport.container_id)?;
        storage::write_json(&directory.join("connection.json"), &record)?;
        self.current_network_connection_id()?;
        Ok(record.connection)
    }

    pub fn disconnect_network(&self, id: &str) -> Result<NetworkConnection> {
        self.disconnect_network_inner(id, false)
    }

    fn disconnect_network_inner(&self, id: &str, remove: bool) -> Result<NetworkConnection> {
        let _dispatch = self.dispatch_lock()?;
        let directory = self.network_directory(id)?;
        let _lock = open_lock(&directory.join("connection.lock"))?;
        _lock.lock_exclusive()?;
        let mut record = self.network_record(id)?;
        let mut transport = record.transport.clone();
        if transport.is_none() && record.adapter.is_some() {
            let backend = self.connection_backend()?;
            let BackendConfig::Container { engine, endpoint, .. } = backend else { unreachable!() };
            let units = container::checked(backend, &["ps".into(), "-aq".into(), "--no-trunc".into(),
                "--filter".into(), format!("label=aros.connection_owner={}", self.identity()?.trim()),
                "--filter".into(), format!("label=aros.connection={id}")])?;
            if let Some(container_id) = String::from_utf8_lossy(&units.stdout).lines().next() {
                transport = Some(ConnectionTransport { engine: engine.clone(), endpoint: endpoint.clone(), container_id: container_id.into() });
            }
        }
        if let Some(transport) = &transport {
            if self.connection_jobs(&transport.container_id)? != 0 { return Err(invalid("this connection is used by running tasks")); }
            let backend = self.connection_backend()?;
            let units = container::checked(backend, &["ps".into(), "-aq".into(), "--no-trunc".into(),
                "--filter".into(), format!("id={}", transport.container_id)])?;
            if String::from_utf8_lossy(&units.stdout).lines().any(|id| id == transport.container_id) {
                self.inspect_connection(backend, &transport.container_id)?;
                container::checked(backend, &["rm".into(), "--force".into(), transport.container_id.clone()])?;
            }
        }
        record.transport = None;
        record.adapter = None;
        record.connection.state = NetworkConnectionState::Disconnected;
        record.connection.detail = None;
        record.connection.login_url = None;
        record.connection.active_jobs = 0;
        storage::write_json(&directory.join("connection.json"), &record)?;
        {
            let root = self.state_root.join("network-connections");
            let lock = open_lock(&root.join("selection.lock"))?;
            lock.lock_exclusive()?;
            let path = root.join("selection.json");
            if path.try_exists()? && storage::read_json::<CurrentNetworkSelection>(&path)?.connection_id.as_deref() == Some(id) {
                storage::write_json(&path, &CurrentNetworkSelection { connection_id: None })?;
            }
        }
        let _ = fs::remove_file(directory.join("runtime/config.json"));
        if remove {
            let runtime = directory.join("runtime");
            if runtime.exists() {
                let script = "from pathlib import Path; import shutil\nfor p in Path('/connection').iterdir():\n if p.is_dir() and not p.is_symlink(): shutil.rmtree(p)\n else: p.unlink()\n";
                container::checked(self.connection_backend()?, &[
                    "run".into(), "--rm".into(), "--network".into(), "none".into(), "--read-only".into(),
                    "--cap-drop".into(), "ALL".into(), "--cap-add".into(), "DAC_OVERRIDE".into(),
                    "--cap-add".into(), "FOWNER".into(), "--memory".into(), "128m".into(),
                    "--cpus".into(), "0.25".into(), "--pids-limit".into(), "32".into(),
                    "--volume".into(), format!("{}:/connection", runtime.display()),
                    "--entrypoint".into(), "python3".into(), self.connection_options()?.image.clone(),
                    "-c".into(), script.into(),
                ])?;
                fs::remove_dir(runtime)?;
            }
            fs::remove_file(directory.join("connection.json"))?;
        }
        Ok(record.connection)
    }

    pub fn remove_network_connection(&self, id: &str) -> Result<()> {
        self.disconnect_network_inner(id, true)?;
        Ok(())
    }

    fn inspect_connection(&self, backend: &BackendConfig, name: &str) -> Result<Value> {
        let output = container::checked(backend, &["inspect".into(), name.into()])?;
        let values: Vec<Value> = serde_json::from_slice(&output.stdout)?;
        let value = values.into_iter().next().ok_or_else(|| invalid("connection client is not running"))?;
        let owner = fs::read_to_string(self.state_root.join("executor-id"))?;
        if value["Config"]["Labels"]["aros.connection_owner"].as_str() != Some(owner.trim()) {
            return Err(invalid("connection does not belong to this workspace"));
        }
        Ok(value)
    }

    fn start_connection_unit(&self, id: &str, image: &str, tun: bool, config: &Value) -> Result<ConnectionTransport> {
        let backend = self.connection_backend()?;
        let BackendConfig::Container { engine, endpoint, network: Some(ContainerNetwork::Named(network)), .. } = backend else { unreachable!() };
        let owner = fs::read_to_string(self.state_root.join("executor-id"))?;
        let name = format!("origo-connection-{}-{id}", owner.trim());
        let runtime = self.network_directory(id)?.join("runtime");
        private_directory(&runtime)?;
        private_directory(&runtime.join("ssh"))?;
        if !runtime.join("resolv.conf").exists() {
            storage::atomic_write(&runtime.join("resolv.conf"), b"nameserver 127.0.0.11\noptions ndots:0\n")?;
        }
        storage::write_json(&runtime.join("config.json"), config)?;
        if let Ok(value) = self.inspect_connection(backend, &name) {
            if value["State"]["Running"] != true { container::checked(backend, &["start".into(), name.clone()])?; }
        } else {
            let mut host = json!({
                "NetworkMode":network,"RestartPolicy":{"Name":"unless-stopped"},"PidsLimit":256,
                "Mounts":[{"Type":"bind","Source":runtime,"Target":"/connection"},
                    {"Type":"bind","Source":runtime.join("resolv.conf"),"Target":"/etc/resolv.conf"}],
                "CapDrop":["ALL"],"CapAdd":["CHOWN","DAC_OVERRIDE","FOWNER","SETUID","SETGID"],
                "SecurityOpt":["no-new-privileges"],"Memory":self.connection_options()?.memory_bytes,
                "NanoCpus":(self.connection_options()?.cpu_cores * 1_000_000_000.0) as u64
            });
            if tun {
                host["CapAdd"].as_array_mut().expect("array").push(json!("NET_ADMIN"));
                host["Devices"] = json!([{"PathOnHost":"/dev/net/tun","PathInContainer":"/dev/net/tun","CgroupPermissions":"rwm"}]);
            }
            let installers = runtime.join("installers");
            if installers.is_dir() {
                host["Mounts"].as_array_mut().expect("mounts").push(json!({
                    "Type":"bind","Source":installers,"Target":"/installer","ReadOnly":true
                }));
            }
            if let Some(slice) = self.user_container_slice() { host["CgroupParent"] = json!(slice); }
            container::api_post(backend, &format!("/containers/create?name={name}"), &json!({
                "Image":image,"Labels":{"aros.connection_owner":owner.trim(),"aros.connection":id},"HostConfig":host
            }))?;
            container::checked(backend, &["start".into(), name.clone()])?;
        }
        let observed = self.inspect_connection(backend, &name)?;
        let container_id = observed["Id"].as_str().ok_or_else(|| invalid("connection runtime has no native identity"))?.to_owned();
        Ok(ConnectionTransport { engine: engine.clone(), endpoint: endpoint.clone(), container_id })
    }

    pub(crate) fn resolve_connection_transport(&self, id: Option<&str>) -> Result<ConnectionTransport> {
        if let Some(id) = id {
            let record = self.network_record(id)?;
            if !matches!(record.connection.state, NetworkConnectionState::Connected | NetworkConnectionState::AuthenticationRequired) {
                return Err(invalid(format!("Network '{}' is not connected. Connect it in Extensions > Connections.", record.connection.label)));
            }
            let transport = record.transport.ok_or_else(|| invalid("connect the selected network first"))?;
            let state = self.inspect_connection(self.connection_backend()?, &transport.container_id)?;
            if state["State"]["Running"] != true { return Err(invalid("selected connection client is not running")); }
            return Ok(transport);
        }
        let directory = self.network_directory("default")?;
        private_directory(&directory)?;
        let _lock = open_lock(&directory.join("connection.lock"))?;
        _lock.lock_exclusive()?;
        self.start_connection_unit("default", &self.connection_options()?.image, false, &json!({"connection_id":"default","parameters":{},"credentials":{}}))
    }

    pub(crate) fn bind_connection_network(&self, backend: &mut BackendConfig, id: &str) -> Result<()> {
        let transport = self.resolve_connection_transport(Some(id))?;
        let BackendConfig::Container { engine, endpoint, network, .. } = backend else {
            return Err(invalid("a personal network requires a container execution target"));
        };
        if engine != &transport.engine || endpoint != &transport.endpoint { return Err(invalid("network and task use different execution hosts")); }
        *network = Some(ContainerNetwork::Connection {
            connection_container: transport.container_id,
            resolv_conf: self.network_directory(id)?.join("runtime/resolv.conf"),
        });
        Ok(())
    }

    pub fn connection_browser_address(&self, id: &str) -> Result<String> {
        let record = self.network_record(id)?;
        let port = self.connection_adapter(&record)?.desktop_port.ok_or_else(|| invalid("this connection has no browser login"))?;
        let transport = record.transport.ok_or_else(|| invalid("start this connection before signing in"))?;
        let state = self.inspect_connection(self.connection_backend()?, &transport.container_id)?;
        let networks = state["NetworkSettings"]["Networks"].as_object().ok_or_else(|| invalid("connection network is unavailable"))?;
        let address = networks.values().find_map(|v| v["IPAddress"].as_str().filter(|s| !s.is_empty())).ok_or_else(|| invalid("connection network has no address"))?;
        let ip: std::net::IpAddr = address.parse().map_err(|_| invalid("connection has an invalid address"))?;
        Ok(format!("{ip}:{port}"))
    }

    pub fn connection_browser_transport(&self, id: &str) -> Result<Command> {
        let record = self.network_record(id)?;
        let port = self.connection_adapter(&record)?.desktop_port.ok_or_else(|| invalid("this connection has no browser login"))?;
        let transport = record.transport.ok_or_else(|| invalid("start this connection before signing in"))?;
        let state = self.inspect_connection(self.connection_backend()?, &transport.container_id)?;
        if state["State"]["Running"] != true { return Err(invalid("the connection client is not running")); }
        let mut command = Command::new(&transport.engine);
        command.args(["--host", &transport.endpoint, "exec", "--interactive", &transport.container_id,
            "python3", "-I", "-u", "-c", include_str!("connection_desktop.py"), &port.to_string()]);
        command.env_clear().envs(crate::backends::transport::environment());
        #[cfg(windows)] {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x08000000);
        }
        Ok(command)
    }

    fn connection_jobs(&self, container: &str) -> Result<u64> {
        let db = self.index.lock().unwrap();
        let mut query = db.prepare("SELECT id FROM execution_order WHERE terminal=0").map_err(std::io::Error::other)?;
        let ids = query.query_map([], |row| row.get::<_, String>(0)).map_err(std::io::Error::other)?;
        let mut count = 0;
        for id in ids {
            let directory = self.execution_dir(&id.map_err(std::io::Error::other)?)?;
            let path = directory.join("backend.json");
            if !path.is_file() { continue }
            let backend: Value = storage::read_json(&path)?;
            let owned = backend.pointer("/managed/transport/container_id").and_then(Value::as_str) == Some(container)
                || backend.pointer("/network/connection_container").and_then(Value::as_str) == Some(container);
            if !owned { continue }
            let receipt: aros_protocol::ExecutionReceipt = storage::read_json(&directory.join("receipt.json"))?;
            if !receipt.status.is_terminal() { count += 1; }
        }
        Ok(count)
    }
}
