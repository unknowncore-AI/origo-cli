//! Explicit execution routes. Backend registration contains connection paths,
//! never embedded private keys. Native remote/container identities survive the
//! control connection; their receipts are projected into the local job record.
pub(crate) mod container;
pub(crate) mod container_paths;
pub(crate) mod container_terminal;
mod container_network;
pub use container_network::ContainerNetwork;
pub(crate) use container_network::bind_workspace_networks;
pub(crate) mod ssh;
pub(crate) mod transport;
use crate::EnvironmentConfigExt;
use crate::{
    process::{now, open_lock},
    storage, ExecutionError, LocalExecutor, Result,
};
use aros_protocol::{
    ComputeTargetAuthentication, ExecutionBackendCapabilities, ExecutionLimits, ExecutionReceipt,
    ExecutionRequest, ExecutionStatus, OutputChunk, OutputStream,
};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use std::{fs, io, path::{Path, PathBuf}, thread, time::Duration};

pub(crate) struct Admission {
    _capacity: fs::File,
    pub slot: usize,
    pub activation_lock: Option<fs::File>,
    _resources: Option<crate::resources::ResourceLease>,
}

fn try_exclusive(file: &fs::File) -> Result<bool> {
    match FileExt::try_lock_exclusive(file) {
        Ok(()) => Ok(true),
        Err(error) if crate::platform::lock_is_contended(&error) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn wait_for_activation(lock: fs::File, dir: &Path) -> Result<()> {
    let cancel = dir.join("cancel");
    while !cancel.exists() && !crate::job_control::pause_requested(dir)? && !try_exclusive(&lock)? {
        thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

fn concurrency() -> usize {
    std::thread::available_parallelism()
        .map(|count| count.get().clamp(1, 256))
        .unwrap_or(1)
}
fn remote_concurrency() -> usize {
    // Remote capacity belongs to its deployment, not the client machine.
    4
}
fn ssh_program() -> String {
    "ssh".into()
}
fn python() -> String {
    "python3".into()
}
fn docker() -> String {
    "docker".into()
}
fn docker_endpoint() -> String {
    if cfg!(windows) {
        "npipe:////./pipe/docker_engine".into()
    } else {
        "unix:///var/run/docker.sock".into()
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutorOptions {
    #[serde(default)]
    pub policy: crate::ExecutionPolicy,
    #[serde(default)]
    pub product_python: std::collections::BTreeMap<String, crate::ProductPythonConfig>,
    /// Detached execution owner, normally installed beside the Host binary.
    #[serde(default)]
    pub background_supervisor: Option<std::path::PathBuf>,
    #[serde(default = "concurrency")]
    pub max_concurrent: usize,
    #[serde(default)]
    pub backends: Vec<BackendConfig>,
    #[serde(default)]
    pub environments: Vec<crate::EnvironmentConfig>,
    /// Published local installations, supplied by the deployment, not the workspace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub software_catalog: Option<std::path::PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_connections: Option<crate::UserConnectionOptions>,
}
impl Default for ExecutorOptions {
    fn default() -> Self {
        Self {
            policy: Default::default(),
            product_python: Default::default(),
            background_supervisor: None,
            max_concurrent: concurrency(),
            backends: Vec::new(),
            environments: Vec::new(),
            software_catalog: None,
            user_connections: None,
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedSsh {
    pub transport: crate::ConnectionTransport,
    pub username: String,
    pub port: u16,
    #[serde(default)]
    pub authentication: ComputeTargetAuthentication,
    #[serde(alias = "private_key_file")]
    pub credential_file: PathBuf,
    pub known_hosts_file: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum BackendConfig {
    Local {
        #[serde(default = "concurrency")]
        max_concurrent: usize,
    },
    Ssh {
        backend_id: String,
        target: String,
        workspace_root: String,
        state_root: String,
        #[serde(default = "ssh_program")]
        program: String,
        #[serde(default)]
        options: Vec<String>,
        #[serde(default = "python")]
        python: String,
        #[serde(default = "remote_concurrency")]
        max_concurrent: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        managed: Option<ManagedSsh>,
    },
    Container {
        backend_id: String,
        image: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        network: Option<ContainerNetwork>,
        #[serde(default = "docker")]
        engine: String,
        #[serde(default = "docker_endpoint")]
        endpoint: String,
        #[serde(default = "concurrency")]
        max_concurrent: usize,
    },
}
pub(super) fn invalid(message: impl Into<String>) -> ExecutionError {
    io::Error::new(io::ErrorKind::InvalidInput, message.into()).into()
}
impl BackendConfig {
    pub fn id(&self) -> &str {
        match self {
            Self::Local { .. } => "local",
            Self::Ssh { backend_id, .. } | Self::Container { backend_id, .. } => backend_id,
        }
    }
    pub fn max_concurrent(&self) -> usize {
        match self {
            Self::Local { max_concurrent }
            | Self::Ssh { max_concurrent, .. }
            | Self::Container { max_concurrent, .. } => *max_concurrent,
        }
    }
    pub(crate) fn workspace_root(&self, local: &Path) -> String {
        match self {
            Self::Ssh { workspace_root, .. } => workspace_root.clone(),
            Self::Container { .. } => "/workspace".into(),
            _ => local.to_string_lossy().into_owned(),
        }
    }
    pub(crate) fn validate(&self) -> Result<()> {
        let id = self.id();
        if id.is_empty()
            || id.len() > 128
            || !id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
        {
            return Err(invalid("invalid backend_id"));
        }
        if self.max_concurrent() == 0 || self.max_concurrent() > 256 {
            return Err(invalid("max_concurrent must be between 1 and 256"));
        }
        match self {
            Self::Ssh {
                target,
                workspace_root,
                state_root,
                managed,
                ..
            } => {
                if target.is_empty()
                    || target.starts_with('-')
                    || !workspace_root.starts_with('/')
                    || !(state_root.starts_with('/') || managed.is_some() && state_root.starts_with("~/"))
                {
                    return Err(invalid(
                        "SSH requires a destination and absolute POSIX workspace/state roots",
                    ));
                }
            }
            Self::Container {
                image, endpoint, network, ..
            } => {
                if image.is_empty()
                    || !(endpoint.starts_with("unix://") || endpoint.starts_with("npipe://"))
                {
                    return Err(invalid(
                        "container backend requires a preinstalled image and a local daemon socket",
                    ));
                }
                if let Some(network) = network { network.validate()?; }
            }
            _ => (),
        }
        Ok(())
    }
    pub(crate) fn validate_request(&self, r: &ExecutionRequest, terminal: bool) -> Result<()> {
        if terminal
            && matches!(self, Self::Local { .. }) && r.limits != ExecutionLimits::default()
        {
            return Err(ExecutionError::Unsupported(
                "local PTY resource limits; remote and container limits use their native backend",
            ));
        }
        let l = &r.limits;
        if [l.address_space_bytes, l.cpu_time_seconds, l.memory_bytes]
            .into_iter()
            .flatten()
            .any(|v| v == 0)
            || l.pids_limit == Some(0)
            || l.cpu_cores.is_some_and(|v| !v.is_finite() || v <= 0.0)
        {
            return Err(invalid("resource limits must be positive and finite"));
        }
        match self {
            Self::Container{..} if l.address_space_bytes.is_some()||l.cpu_time_seconds.is_some()=>return Err(ExecutionError::Unsupported("container address-space/CPU-time limits; use memory_bytes/cpu_cores/pids_limit")),
            Self::Local{..}|Self::Ssh{..} if l.memory_bytes.is_some()||l.cpu_cores.is_some()||l.pids_limit.is_some()=>return Err(ExecutionError::Unsupported("memory/CPU-share/PID limits on this backend; use POSIX address_space_bytes/cpu_time_seconds or a container")),
            _=>(),
        }
        #[cfg(not(unix))]
        if matches!(self, Self::Local { .. }) && l != &ExecutionLimits::default() {
            return Err(ExecutionError::Unsupported(
                "local resource limits on this OS",
            ));
        }
        if matches!(self, Self::Ssh { .. }) {
            let path = Path::new(&r.cwd);
            if path.is_absolute()
                || path.components().any(|c| {
                    matches!(
                        c,
                        std::path::Component::ParentDir
                            | std::path::Component::Prefix(_)
                            | std::path::Component::RootDir
                    )
                })
            {
                return Err(invalid(
                    "remote cwd must remain relative to remote workspace",
                ));
            }
        }
        Ok(())
    }
}
impl ExecutorOptions {
    pub(crate) fn validate(&self) -> Result<()> {
        self.policy.validate(&self.backends)?;
        BackendConfig::Local {
            max_concurrent: self.max_concurrent,
        }
        .validate()?;
        let mut ids = std::collections::HashSet::new();
        ids.insert("local");
        for b in &self.backends {
            b.validate()?;
            if !ids.insert(b.id()) {
                return Err(invalid("duplicate or reserved backend_id"));
            }
        }
        for (backend, runtime) in &self.product_python {
            if !ids.contains(backend.as_str()) {
                return Err(invalid("product Python references an unconfigured execution backend"));
            }
            let absolute = |path: &Path| if backend == "local" {
                path.is_absolute()
            } else {
                path.to_str().is_some_and(|path| typed_path::Utf8UnixPath::new(path).is_absolute())
            };
            if !absolute(&runtime.python) || runtime.python_paths.iter().any(|path| !absolute(path)) {
                return Err(invalid("product Python requires absolute interpreter and import paths on its execution backend"));
            }
        }
        let mut versions = std::collections::HashSet::new();
        for environment in &self.environments {
            let reference = environment.reference()?;
            if !versions.insert((environment.backend_id(), reference.id, reference.version)) {
                return Err(invalid("duplicate environment version on the same backend"));
            }
            let local = BackendConfig::Local {
                max_concurrent: self.max_concurrent,
            };
            let backend = if environment.backend_id() == "local" {
                &local
            } else {
                self.backends
                    .iter()
                    .find(|b| b.id() == environment.backend_id())
                    .ok_or_else(|| invalid("environment references an unconfigured backend"))?
            };
            environment.validate(backend)?;
        }
        Ok(())
    }
}
impl LocalExecutor {
    pub fn execution_uses_remote_workspace(&self, request: &ExecutionRequest) -> Result<bool> {
        if !request.execution_id.is_empty() {
            let directory = self.execution_dir(&request.execution_id)?;
            if directory.join("request.json").try_exists()? {
                return Ok(matches!(self.stored_backend(&directory)?, BackendConfig::Ssh { .. }));
            }
        }
        let environment = request.environment_ref.as_ref()
            .or_else(|| self.default_python_environment(request))
            .map(|reference| self.environment_definition(reference))
            .transpose()?;
        let selected = request.backend_id.as_deref()
            .or_else(|| environment.as_ref().map(|entry| entry.backend_id()))
            .unwrap_or(&self.options.policy.default_backend);
        if selected == "local" { return Ok(false) }
        if let Some(backend) = self.options.backends.iter().find(|backend| backend.id() == selected) {
            return Ok(matches!(backend, BackendConfig::Ssh { .. }));
        }
        if self.user_connections_enabled() && self.has_compute_target(selected)? { return Ok(true) }
        Err(invalid(format!("execution backend is not configured: {selected}")))
    }

    pub fn selected_backend(&self, r: &ExecutionRequest) -> Result<BackendConfig> {
        let mut backend = self.configured_backend(r)?;
        if let Some(connection) = &r.network_connection_id {
            if matches!(backend, BackendConfig::Container { .. }) {
                self.bind_connection_network(&mut backend, connection)?;
            } else if !matches!(backend, BackendConfig::Ssh { managed: Some(_), .. }) {
                return Err(invalid("a selected network requires a managed execution backend"));
            }
        } else if !r.command.is_empty() && crate::product_worker_module(r).is_none()
            && matches!(backend, BackendConfig::Container { .. })
            && self.options.user_connections.as_ref().is_some_and(|options| options.backend_id == backend.id())
        {
            if let Some(connection) = self.current_network_connection_id()? {
                self.bind_connection_network(&mut backend, &connection)?;
            }
        }
        Ok(backend)
    }

    pub(crate) fn configured_backend(&self, r: &ExecutionRequest) -> Result<BackendConfig> {
        let environment = self.configured_environment(r)?;
        let selected = r
            .backend_id
            .as_deref()
            .or_else(|| environment.as_ref().map(|e| e.backend_id()))
            .unwrap_or(&self.options.policy.default_backend);
        let configured = match selected {
            "local" => BackendConfig::Local {
                max_concurrent: self.options.max_concurrent,
            }.into(),
            id => self
                .options
                .backends
                .iter()
                .find(|b| b.id() == id)
                .cloned(),
        };
        let mut backend = if let Some(backend) = configured {
            if !self.options.policy.allows_backend(selected) {
                return Err(invalid(format!("execution backend is outside deployment policy: {selected}")));
            }
            backend
        } else if self.options.user_connections.is_some() {
            self.configured_compute_backend(selected)?
                .ok_or_else(|| invalid(format!("execution backend is not configured: {selected}")))?
        } else {
            return Err(invalid(format!("execution backend is not configured: {selected}")));
        };
        backend.validate()?;
        self.check_backend_policy(&backend)?;
        if let Some(image_id) = &r.container_image_id {
            let BackendConfig::Container { image, .. } = &mut backend else {
                return Err(invalid("container_image_id requires a container backend"));
            };
            if !image_id.strip_prefix("sha256:").is_some_and(crate::environments::is_sha256) {
                return Err(invalid("container_image_id must be an installed image ID resolved by the container engine"));
            }
            let environment_image = environment.as_ref().and_then(|definition| match definition {
                crate::EnvironmentConfig::Python { image_id, .. }
                | crate::EnvironmentConfig::Toolchain { image_id, .. } => image_id.as_ref(),
                crate::EnvironmentConfig::Container { image_id, .. } => Some(image_id),
            });
            if environment_image.is_some_and(|selected| selected != image_id) {
                return Err(invalid("container_image_id differs from the selected environment image"));
            }
            *image = image_id.clone();
        }
        Ok(backend)
    }

    pub fn pin_container_image(&self, request: &mut ExecutionRequest) -> Result<()> {
        let backend = self.selected_backend(request)?;
        if let BackendConfig::Container { image, .. } = &backend {
            if request.container_image_id.is_none() {
                let resolved = container::image_id(&backend, image).map_err(|error| {
                    invalid(format!("Configured image {image} is unavailable on execution backend {}: {error}", backend.id()))
                })?;
                request.backend_id = Some(backend.id().into());
                request.container_image_id = Some(resolved);
            }
        }
        Ok(())
    }

    fn check_backend_policy(&self, backend: &BackendConfig) -> Result<()> {
        if self.policy().native_boundary() && matches!(backend, BackendConfig::Ssh { managed: None, .. }) {
            return Err(ExecutionError::Unsupported("deployment filesystem/network policy on the SSH execution adapter"));
        }
        if self.policy().filesystem == crate::FilesystemPolicy::ReadOnly && !matches!(backend, BackendConfig::Local { .. }) {
            return Err(ExecutionError::Unsupported("outside-workspace read access on a nonlocal backend; assign its shared directories explicitly"));
        }
        Ok(())
    }
    /// Frozen backend for an existing execution, without probing native IO or
    /// consulting a possibly changed installation configuration.
    pub fn execution_backend(&self, id: &str) -> Result<BackendConfig> {
        let directory = self.execution_dir(id)?;
        if !directory.join("request.json").try_exists()? {
            return Err(ExecutionError::NotFound(id.into()));
        }
        self.stored_backend(&directory)
    }

    pub(crate) fn stored_backend(&self, dir: &Path) -> Result<BackendConfig> {
        match storage::read_json(&dir.join("backend.json")) {
            Ok(b) => Ok(b),
            Err(ExecutionError::Io(e)) if e.kind() == io::ErrorKind::NotFound => {
                Ok(BackendConfig::Local {
                    max_concurrent: self.options.max_concurrent,
                })
            }
            Err(e) => Err(e),
        }
    }
    pub(crate) fn admit(
        &self,
        b: &BackendConfig,
        request: &ExecutionRequest,
        dir: &Path,
        receipt: &mut ExecutionReceipt,
    ) -> Result<Option<Admission>> {
        if request.environment_ref.is_some() && !dir.join("cancel").exists() {
            crate::job_control::await_admission(dir, receipt)?;
            if let Some(slot) = self.prepare_python(b, request, dir, receipt)? {
                return Ok(Some(slot));
            }
            if receipt.status == ExecutionStatus::Cancelled {
                return Ok(None);
            }
        }
        self.reserve_capacity(b, request, dir, receipt, None)
    }

    pub(crate) fn reserve_capacity(
        &self,
        b: &BackendConfig,
        request: &ExecutionRequest,
        dir: &Path,
        receipt: &mut ExecutionReceipt,
        activation_path: Option<&Path>,
    ) -> Result<Option<Admission>> {
        let resources = self.resource_ticket(b, request, dir)?;
        let slots = self.state_root.join("capacity").join(b.id());
        fs::create_dir_all(&slots)?;
        let acquire_slot = || -> Result<Option<Admission>> {
            for index in 0..b.max_concurrent() {
                let slot = open_lock(&slots.join(format!("{index}.lock")))?;
                if !try_exclusive(&slot)? {
                    continue;
                }
                if matches!(b, BackendConfig::Container { .. })
                    && container::slot_active(b, &self.state_root, index)?
                {
                    continue;
                }
                let activation_lock = if let Some(path) = activation_path {
                    let lock = open_lock(path)?;
                    if !try_exclusive(&lock)? {
                        drop(slot);
                        if let Some(ticket) = &resources {
                            ticket.while_blocked(|| wait_for_activation(lock, dir))?;
                        }
                        return Ok(None);
                    }
                    Some(lock)
                } else {
                    None
                };
                return Ok(Some(Admission {
                    _capacity: slot,
                    slot: index,
                    activation_lock,
                    _resources: None,
                }));
            }
            Ok(None)
        };
        let capacity = if let Some(resources) = &resources {
            resources.acquire(receipt, acquire_slot)?
        } else {
            loop {
                crate::job_control::await_admission(dir, receipt)?;
                if dir.join("cancel").exists() {
                    break None;
                }
                if let Some(capacity) = acquire_slot()? {
                    // A daemon capacity probe may outlive a queued pause.
                    if crate::job_control::pause_requested(dir)? {
                        drop(capacity);
                        continue;
                    }
                    break Some(capacity);
                }
                thread::sleep(Duration::from_millis(
                    if matches!(b, BackendConfig::Container { .. }) { 500 } else { 50 },
                ));
            }
        };
        if let Some(mut admission) = capacity {
            admission._resources = resources;
            Ok(Some(admission))
        } else {
            crate::job_control::cancel_before_start(dir, receipt)?;
            Ok(None)
        }
    }

    pub(crate) fn backend_dispatch(
        &self,
        b: &BackendConfig,
        r: &ExecutionRequest,
        cwd: &Path,
        dir: &Path,
        receipt: &mut ExecutionReceipt,
    ) -> Result<()> {
        let request = self.options.policy.apply(r, b);
        let r = &request;
        if matches!(b, BackendConfig::Ssh { .. }) {
            if dir.join("cancel").exists() {
                receipt.status = ExecutionStatus::Cancelled;
                receipt.completed_at = Some(now());
                storage::write_json(&dir.join("receipt.json"), receipt)?;
                return Ok(());
            }
            return ssh::start(b, r, dir, receipt);
        }
        let Some(admission) = self.admit(b, r, dir, receipt)? else {
            return Ok(());
        };
        crate::job_control::await_admission(dir, receipt)?;
        let (b, mut r) = self.activate_environment(b, r, cwd, dir, receipt)?;
        self.apply_resource_environment(&b, &mut r, receipt);
        match &b {
            BackendConfig::Local { .. } => {
                crate::process::supervise(&r, &self.workspace, cwd, dir, receipt, crate::process::ProcessMode::Local, self.process_owner.as_deref())
            }
            BackendConfig::Container { .. } => {
                container::run(self, &b, &r, cwd, dir, receipt, admission.slot)
            }
            _ => unreachable!(),
        }
    }
    pub(crate) fn external_receipt(
        &self,
        b: &BackendConfig,
        dir: &Path,
        receipt: &ExecutionReceipt,
    ) -> Result<ExecutionReceipt> {
        match b {
            BackendConfig::Ssh { .. } => ssh::receipt(b, dir, receipt),
            BackendConfig::Container { .. } => container::receipt(b, dir, receipt),
            _ => Ok(receipt.clone()),
        }
    }
    pub(crate) fn external_cancel(
        &self,
        b: &BackendConfig,
        dir: &Path,
        receipt: &ExecutionReceipt,
    ) -> Result<ExecutionReceipt> {
        match b {
            BackendConfig::Ssh { .. } => ssh::cancel(b, dir, receipt),
            BackendConfig::Container { .. } => container::cancel(b, dir, receipt),
            _ => Ok(receipt.clone()),
        }
    }
    pub(crate) fn external_output(
        &self,
        b: &BackendConfig,
        dir: &Path,
        id: &str,
        stream: OutputStream,
        offset: u64,
        max: usize,
    ) -> Result<Option<OutputChunk>> {
        let receipt: ExecutionReceipt = storage::read_json(&dir.join("receipt.json"))?;
        if receipt.backend_execution_id.is_none() {
            return Ok(None);
        }
        match b {
            BackendConfig::Ssh { .. } => Ok(Some(ssh::output(b, dir, id, stream, offset, max)?)),
            BackendConfig::Container { .. } => {
                container::sync_output(b, dir, id, stream, offset)?;
                Ok(None)
            }
            _ => Ok(None),
        }
    }
    pub fn backend_capabilities(&self) -> Result<Vec<ExecutionBackendCapabilities>> {
        let mut items = vec![BackendConfig::Local {
            max_concurrent: self.options.max_concurrent,
        }];
        items.extend(self.options.backends.clone());
        items.retain(|backend| self.options.policy.allows_backend(backend.id()));
        let mut capabilities: Vec<_> = items.iter().map(|b| {
            let mut cap=ExecutionBackendCapabilities{backend_id:b.id().into(),kind:match b{BackendConfig::Local{..}=>"local",BackendConfig::Ssh{..}=>"ssh",BackendConfig::Container{..}=>"container"}.into(),workspace_root:b.workspace_root(self.workspace.root()),max_concurrent:b.max_concurrent() as u64,pty:true,snapshots:matches!(b,BackendConfig::Local{..}),..Default::default()};
            let probe=self.check_backend_policy(b).and_then(|()| match b {BackendConfig::Local{..}=>Ok(serde_json::json!({"logical_cpus":std::thread::available_parallelism().ok().map(|v|v.get()),"memory_bytes":local_memory()})),BackendConfig::Ssh{..}=>ssh::probe(b),BackendConfig::Container{..}=>container::probe(b)});
            match probe {Ok(v)=>{cap.available=true;cap.logical_cpus=v.get("logical_cpus").and_then(|v|v.as_u64());cap.cpu_cores=v.get("cpu_cores").and_then(|v|v.as_f64());cap.memory_bytes=v.get("memory_bytes").and_then(|v|v.as_u64());if let Some(limits)=v.get("supported_limits").and_then(serde_json::Value::as_array){cap.supported_limits=limits.iter().filter_map(|v|v.as_str().map(str::to_owned)).collect();}},Err(e)=>{cap.available=false;cap.detail=Some(e.to_string());}}
            cap.write_scope = cap.available && match b {BackendConfig::Local{..}=>crate::write_scope::local_supported(),BackendConfig::Container{..}=>true,BackendConfig::Ssh{..}=>false};
            if matches!(b, BackendConfig::Local{..}) {
                if let Err(error) = crate::write_scope::local_support() {
                    cap.detail = Some(format!("Filesystem write_scope unavailable: {error}"));
                }
            }
            if !matches!(b,BackendConfig::Container{..}) {cap.supported_limits=if cfg!(unix)||matches!(b,BackendConfig::Ssh{..}){vec!["address_space_bytes","cpu_time_seconds"]}else{vec![]}.into_iter().map(str::to_owned).collect();}cap
        }).collect();
        capabilities.extend(self.compute_targets()?.into_iter().map(|target| ExecutionBackendCapabilities {
            backend_id: target.backend_id,
            kind: "ssh".into(),
            workspace_root: target.target.workspace_root,
            max_concurrent: target.target.max_concurrent,
            available: target.state == aros_protocol::ComputeTargetState::Available,
            detail: target.detail.or_else(|| (target.state == aros_protocol::ComputeTargetState::NotChecked)
                .then(|| "This target has not been checked".into())),
            logical_cpus: target.logical_cpus,
            cpu_cores: target.cpu_cores,
            memory_bytes: target.memory_bytes,
            pty: true,
            write_scope: false,
            supported_limits: vec!["address_space_bytes".into(), "cpu_time_seconds".into()],
            ..Default::default()
        }));
        Ok(capabilities)
    }
}
fn local_memory() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let text = fs::read_to_string("/proc/meminfo").ok()?;
        text.lines()
            .find(|l| l.starts_with("MemTotal:"))?
            .split_whitespace()
            .nth(1)?
            .parse::<u64>()
            .ok()?
            .checked_mul(1024)
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}
pub(crate) fn apply_limits(
    command: &mut std::process::Command,
    limits: &ExecutionLimits,
) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let memory = limits.address_space_bytes;
        let cpu = limits.cpu_time_seconds;
        unsafe {
            command.pre_exec(move || {
                if let Some(v) = memory {
                    let limit = libc::rlimit {
                        rlim_cur: v as _,
                        rlim_max: v as _,
                    };
                    if libc::setrlimit(libc::RLIMIT_AS, &limit) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                }
                if let Some(v) = cpu {
                    let limit = libc::rlimit {
                        rlim_cur: v as _,
                        rlim_max: v as _,
                    };
                    if libc::setrlimit(libc::RLIMIT_CPU, &limit) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (command, limits);
    }
    Ok(())
}

pub(super) fn native_identity(dir: &Path, id: &str) -> Result<String> {
    let identity = fs::read_to_string(dir.parent().unwrap().parent().unwrap().join("executor-id"))?;
    Ok(format!("aros-{}-{id}", identity.trim()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn product_python_paths_follow_the_execution_backend() {
        for backend in [
            json!({"kind":"container", "backend_id":"research", "image":"installed-image"}),
            json!({"kind":"ssh", "backend_id":"research", "target":"worker", "workspace_root":"/research", "state_root":"/control"}),
        ] {
            let mut options: ExecutorOptions = serde_json::from_value(json!({
                "backends":[backend],
                "product_python":{"research":{"python":"/usr/bin/python3", "python_paths":["/opt/origo/research"]}}
            })).unwrap();
            options.validate().unwrap();
            let runtime = options.product_python.get_mut("research").unwrap();
            runtime.python = r"C:\Python\python.exe".into();
            assert!(options.validate().is_err());
            let runtime = options.product_python.get_mut("research").unwrap();
            runtime.python = "/usr/bin/python3".into();
            runtime.python_paths = vec![r"C:\Origo\research".into()];
            assert!(options.validate().is_err());
        }
        let mut options = ExecutorOptions::default();
        options.product_python.insert("local".into(), crate::ProductPythonConfig {
            python: std::env::current_exe().unwrap(), python_paths: Vec::new(),
        });
        options.validate().unwrap();
        options.product_python.get_mut("local").unwrap().python = "relative-python".into();
        assert!(options.validate().is_err());
    }
}
