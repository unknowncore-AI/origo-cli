//! Installed scientific environments from deployment config or user registration. A reference pins a definition and
//! its declared materials; it does not turn a writable package tree into a sandbox.
mod discovery;
mod python;
mod registry;
mod research_python;
mod shared_software;
mod software;
mod toolchain;
mod validation;
pub(crate) use python::resolve_program;

use crate::{backends, storage, BackendConfig, LocalExecutor, Result};
use aros_protocol::{
    ExecutionEnvironmentBinding, ExecutionEnvironmentDescriptor, ExecutionEnvironmentRef,
    ExecutionReceipt, ExecutionRequest,
};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

pub use aros_protocol::EnvironmentConfig;

/// Execution operations on the generated, language-neutral environment definition.
pub trait EnvironmentConfigExt {
    fn backend_id(&self) -> &str;
    fn kind(&self) -> &'static str;
    fn reference(&self) -> Result<ExecutionEnvironmentRef>;
    #[doc(hidden)]
    fn validate(&self, backend: &BackendConfig) -> Result<()>;
    #[doc(hidden)]
    fn binding(&self) -> Result<ExecutionEnvironmentBinding>;
}

impl EnvironmentConfigExt for EnvironmentConfig {
    fn backend_id(&self) -> &str {
        match self {
            Self::Python { backend_id, .. }
            | Self::Container { backend_id, .. }
            | Self::Toolchain { backend_id, .. } => backend_id,
        }
    }
    fn kind(&self) -> &'static str {
        match self {
            Self::Python { .. } => "python",
            Self::Container { .. } => "container",
            Self::Toolchain { .. } => "toolchain",
        }
    }
    /// SHA-256 of the compact, recursively key-sorted JSON definition, including
    /// the format version. The reference changes when any path or material changes.
    fn reference(&self) -> Result<ExecutionEnvironmentRef> {
        let (id, version) = match self {
            Self::Python { id, version, .. }
            | Self::Container { id, version, .. }
            | Self::Toolchain { id, version, .. } => (id, version),
        };
        let value = serde_json::json!({"format_version":1,"definition":self});
        // The default serde_json Map is sorted; an explicit recursive map also
        // keeps this contract independent of another crate enabling preserve_order.
        fn canonical(value: &serde_json::Value) -> Result<String> {
            Ok(match value {
                serde_json::Value::Object(map) => {
                    let mut keys: Vec<_> = map.keys().collect();
                    keys.sort();
                    let mut fields = Vec::with_capacity(keys.len());
                    for key in keys {
                        fields.push(format!(
                            "{}:{}",
                            serde_json::to_string(key)?,
                            canonical(&map[key])?
                        ));
                    }
                    format!("{{{}}}", fields.join(","))
                }
                _ => serde_json::to_string(value)?,
            })
        }
        Ok(ExecutionEnvironmentRef {
            id: id.clone(),
            version: version.clone(),
            manifest_sha256: format!("{:x}", Sha256::digest(canonical(&value)?.as_bytes())),
        })
    }
    fn validate(&self, backend: &BackendConfig) -> Result<()> {
        let reference = self.reference()?;
        if reference.id.trim().is_empty() || reference.version.trim().is_empty() {
            return Err(backends::invalid(
                "environment id and version must not be empty",
            ));
        }
        let image = match self {
            Self::Python { image_id, .. } | Self::Toolchain { image_id, .. } => image_id.as_deref(),
            Self::Container { image_id, .. } => Some(image_id.as_str()),
        };
        if matches!(backend, BackendConfig::Container { .. }) {
            if !image.is_some_and(|value| value.strip_prefix("sha256:").is_some_and(is_sha256)) {
                return Err(backends::invalid(
                    "container environment must select an installed immutable image",
                ));
            }
        } else if image.is_some() {
            return Err(backends::invalid("image_id requires a container backend"));
        }
        let material_absolute = |path: &str| match backend {
            BackendConfig::Ssh { .. } => typed_path::Utf8UnixPath::new(path).is_absolute(),
            BackendConfig::Container { .. } => {
                Path::new(path).is_absolute() || typed_path::Utf8UnixPath::new(path).is_absolute()
            }
            _ => Path::new(path).is_absolute(),
        };
        match (self, backend) {
            (
                Self::Python {
                    receipt_path,
                    receipt_sha256,
                    python_sha256,
                    lock_path,
                    lock_sha256,
                    ..
                },
                BackendConfig::Local { .. }
                | BackendConfig::Ssh { .. }
                | BackendConfig::Container { .. },
            ) => {
                for path in [receipt_path, lock_path] {
                    if !material_absolute(path) {
                        return Err(backends::invalid(
                            "environment paths must be absolute on their backend host",
                        ));
                    }
                }
                if [receipt_sha256, python_sha256, lock_sha256]
                    .into_iter()
                    .any(|s| !is_sha256(s))
                {
                    return Err(backends::invalid(
                        "environment materials require lowercase SHA-256 digests",
                    ));
                }
            }
            (
                Self::Toolchain {
                    root,
                    manifest_path,
                    manifest_sha256,
                    ..
                },
                BackendConfig::Local { .. } | BackendConfig::Container { .. },
            ) => {
                if !material_absolute(root)
                    || !material_absolute(manifest_path)
                    || !is_sha256(manifest_sha256)
                {
                    return Err(backends::invalid("toolchain root and manifest must be absolute local paths with a lowercase manifest SHA-256 digest"));
                }
            }
            (Self::Container { image_id, .. }, BackendConfig::Container { .. }) => {
                if !image_id.strip_prefix("sha256:").is_some_and(is_sha256) {
                    return Err(backends::invalid(
                        "container environment requires a complete sha256 image ID",
                    ));
                }
            }
            _ => {
                return Err(backends::invalid(
                    "environment kind does not match its execution backend",
                ))
            }
        }
        Ok(())
    }
    fn binding(&self) -> Result<ExecutionEnvironmentBinding> {
        Ok(ExecutionEnvironmentBinding {
            reference: self.reference()?,
            backend_id: self.backend_id().into(),
            kind: self.kind().into(),
            image_id: match self {
                Self::Python { image_id, .. } | Self::Toolchain { image_id, .. } => {
                    image_id.clone()
                }
                Self::Container { image_id, .. } => Some(image_id.clone()),
            },
            ..Default::default()
        })
    }
}

pub(crate) fn is_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

impl LocalExecutor {
    pub fn environment_definition(
        &self,
        reference: &ExecutionEnvironmentRef,
    ) -> Result<EnvironmentConfig> {
        Ok(self.lookup_environment(reference)?.definition)
    }

    pub fn environment_preparation_result(
        &self,
        execution_id: &str,
    ) -> Result<Option<serde_json::Value>> {
        let path = self
            .execution_dir(execution_id)?
            .join("environment-registration.json");
        match std::fs::read(path) {
            Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    pub fn save_environment_preparation_result(
        &self,
        execution_id: &str,
        value: &serde_json::Value,
    ) -> Result<()> {
        let directory = self.execution_dir(execution_id)?;
        self.execution_request(execution_id)?;
        storage::write_json(&directory.join("environment-registration.json"), value)
    }

    fn environment_material_path(&self, definition: &EnvironmentConfig, path: &str) -> Result<PathBuf> {
        let path = self.product_worker_host_path(&ExecutionRequest {
            backend_id: Some(definition.backend_id().into()),
            ..Default::default()
        }, path)?;
        if !path.is_absolute() {
            return Err(backends::invalid("environment material has no absolute path on this host"));
        }
        Ok(path)
    }

    fn environment_backend(&self, definition: &EnvironmentConfig) -> Result<BackendConfig> {
        let backend = self.selected_backend(&ExecutionRequest {
            backend_id: Some(definition.backend_id().into()),
            ..Default::default()
        })?;
        definition.validate(&backend)?;
        self.verify_toolchain_access(definition, &backend)?;
        pinned_backend(backend, definition)
    }

    fn verify_toolchain_access(&self, definition: &EnvironmentConfig, backend: &BackendConfig) -> Result<()> {
        let EnvironmentConfig::Toolchain { root, .. } = definition else { return Ok(()) };
        let root = std::fs::canonicalize(self.environment_material_path(definition, root)?)?;
        let roots = match backend {
            BackendConfig::Local { .. } => crate::process_boundary::read_roots(&self.workspace),
            BackendConfig::Container { .. } => {
                let mut roots = vec![self.workspace.root().to_owned()];
                if let crate::FilesystemPolicy::Restricted { read_only, read_write } = &self.policy().filesystem {
                    roots.extend(read_only.iter().chain(read_write).cloned());
                }
                roots.extend(self.workspace.process_grants.read_only.iter().cloned());
                roots.extend(self.workspace.process_grants.read_write.iter().cloned());
                Some(roots)
            }
            _ => return Err(backends::invalid("toolchain kind does not match its execution backend")),
        };
        if self.policy().private_paths.iter().any(|private| root.starts_with(private) || private.starts_with(&root))
            || roots.is_some_and(|roots| !roots.iter().any(|allowed| root.starts_with(allowed)))
        {
            return Err(backends::invalid("toolchain installation is outside the assigned execution filesystem"));
        }
        Ok(())
    }

    fn verify_environment(
        &self,
        definition: &EnvironmentConfig,
        deployed: bool,
        reuse: bool,
        scope: Option<&aros_protocol::WorkspaceWriteScope>,
    ) -> Result<ExecutionEnvironmentBinding> {
        let backend = self.environment_backend(definition)?;
        match (&backend, definition) {
            (BackendConfig::Ssh { .. }, EnvironmentConfig::Python { .. }) => {
                backends::ssh::environment(&backend, definition)
            }
            (_, EnvironmentConfig::Python { .. }) => python::verify_scoped(
                definition,
                self,
                !deployed,
                reuse,
                |command| self.probe_environment(&backend, command, scope, None),
            ),
            (_, EnvironmentConfig::Toolchain { .. }) => {
                if let BackendConfig::Container { image, .. } = &backend {
                    backends::container::image_id(&backend, image)?;
                }
                toolchain::verify(definition, self, !deployed, reuse)
            }
            (_, EnvironmentConfig::Container { image_id, .. }) => {
                let actual = backends::container::image_id(&backend, image_id)?;
                if actual != *image_id {
                    return Err(backends::invalid("container image identity changed"));
                }
                let mut binding = definition.binding()?;
                binding.image_id = Some(actual);
                Ok(binding)
            }
        }
    }

    fn probe_environment(
        &self,
        backend: &BackendConfig,
        command: Vec<String>,
        scope: Option<&aros_protocol::WorkspaceWriteScope>,
        parent: Option<&ExecutionRequest>,
    ) -> Result<()> {
        let mut executor = self.clone();
        let mut options = (*executor.options).clone();
        for configured in &mut options.backends {
            if configured.id() == backend.id() {
                *configured = backend.clone();
            }
        }
        executor.options = std::sync::Arc::new(options);
        let id = format!("environment-probe-{}", uuid::Uuid::new_v4().simple());
        executor.start(ExecutionRequest {
            execution_id: id.clone(),
            backend_id: Some(backend.id().into()),
            command,
            timeout_ms: Some(15_000),
            write_scope: scope.cloned(),
            ..Default::default()
        })?;
        let receipt = executor.wait(&id, std::time::Duration::from_secs(30))?;
        if !receipt.status.is_terminal() {
            executor.request_cancel(&id)?;
            executor.wait(&id, std::time::Duration::from_secs(5))?;
            return Err(backends::invalid(
                "environment check could not finish within its execution window",
            ));
        }
        if receipt.status != aros_protocol::ExecutionStatus::Completed
            || receipt.exit_code != Some(0)
        {
            let output = executor.read_output(&id, aros_protocol::OutputStream::Stderr, 0, 4096)?;
            if let Some(job) = parent {
                let length = job.max_output_bytes.unwrap_or(u64::MAX).min(output.data.len() as u64);
                let dir = self.execution_dir(&job.execution_id)?;
                std::fs::write(dir.join("stderr"), &output.data[..length as usize])?;
            }
            return Err(backends::invalid(format!(
                "selected environment check failed: {}{}",
                receipt.error.as_deref().unwrap_or(""),
                String::from_utf8_lossy(&output.data)
            )));
        }
        Ok(())
    }

    /// Resolve one exact version without probing or changing installed materials.
    /// Disabled entries remain selectable here; ordinary execution admission
    /// rejects them for new jobs, while enable/disable can address the same entry.
    pub fn resolve_environment(
        &self,
        backend_id: Option<&str>,
        id: &str,
        version: &str,
    ) -> Result<ExecutionEnvironmentRef> {
        let mut entries = registry::selection(&self.state_root, backend_id, id, version)?;
        for definition in &self.options.environments {
            let reference = definition.reference()?;
            if reference.id != id
                || reference.version != version
                || backend_id.is_some_and(|backend| backend != definition.backend_id())
            {
                continue;
            }
            if let Some(entry) = entries
                .iter()
                .find(|entry| entry.definition.backend_id() == definition.backend_id())
            {
                if entry.definition != *definition {
                    return Err(registry::conflict());
                }
            } else {
                entries.push(registry::Entry {
                    definition: definition.clone(),
                    enabled: true,
                    deployed: true,
                });
            }
        }
        match entries.as_slice() {
            [entry] => entry.definition.reference(),
            [] => Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "environment version is not registered; select an exact registered id/version",
            )
            .into()),
            _ => Err(backends::invalid(
                "environment id/version exists on multiple backends; specify backend_id",
            )),
        }
    }

    fn lookup_environment(&self, reference: &ExecutionEnvironmentRef) -> Result<registry::Entry> {
        if let Some(entry) = registry::exact(&self.state_root, reference)? {
            return Ok(entry);
        }
        for definition in &self.options.environments {
            if definition.reference()? == *reference {
                if registry::identity(&self.state_root, definition)?.is_some() {
                    return Err(registry::conflict());
                }
                return Ok(registry::Entry {
                    definition: definition.clone(),
                    enabled: true,
                    deployed: true,
                });
            }
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "environment version is not registered; select an available exact reference",
        )
        .into())
    }

    fn check_environment_identity(&self, definition: &EnvironmentConfig) -> Result<bool> {
        let reference = definition.reference()?;
        let mut deployed = false;
        for configured in &self.options.environments {
            let configured_ref = configured.reference()?;
            if configured.backend_id() == definition.backend_id()
                && configured_ref.id == reference.id
                && configured_ref.version == reference.version
            {
                if configured_ref != reference {
                    return Err(registry::conflict());
                }
                deployed = true;
            }
        }
        if let Some(existing) = registry::identity(&self.state_root, definition)? {
            if existing.definition != *definition {
                return Err(registry::conflict());
            }
            deployed |= existing.deployed;
        }
        Ok(deployed)
    }

    pub(crate) fn configured_environment(
        &self,
        r: &ExecutionRequest,
    ) -> Result<Option<EnvironmentConfig>> {
        let Some(reference) = r
            .environment_ref
            .as_ref()
            .or_else(|| self.default_python_environment(r))
        else {
            if r.environment_scope.is_some() {
                return Err(backends::invalid(
                    "environment_scope requires an environment_ref",
                ));
            }
            return Ok(None);
        };
        let entry = self.lookup_environment(reference)?;
        if r.environment_scope.is_some()
            && !matches!(entry.definition, EnvironmentConfig::Toolchain { .. })
        {
            return Err(backends::invalid(
                "environment_scope requires a toolchain environment",
            ));
        }
        if !entry.enabled {
            return Err(backends::invalid(
                "environment version is disabled for new executions",
            ));
        }
        if r.backend_id
            .as_ref()
            .is_some_and(|id| id != entry.definition.backend_id())
        {
            return Err(backends::invalid(
                "environment belongs to a different execution backend",
            ));
        }
        // reserve holds dispatch.lock. Persist a first-use deployment definition
        // so later config edits cannot reuse this version for different materials.
        if registry::exact(&self.state_root, reference)?.is_none() {
            registry::save(&self.state_root, &entry.definition, true, None)?;
        }
        Ok(Some(entry.definition))
    }

    /// Verify real installed materials, then atomically register an immutable
    /// version. Repeating registration preserves an existing disabled state.
    pub fn register_environment(
        &self,
        definition: EnvironmentConfig,
    ) -> Result<ExecutionEnvironmentDescriptor> {
        let deployed = self.check_environment_identity(&definition)?;
        let binding = self.verify_environment(&definition, deployed, false, None)?;
        let lock = self.dispatch_lock()?;
        self.check_environment_identity(&definition)?;
        let entry = registry::save(&self.state_root, &definition, deployed, None)?;
        drop(lock);
        self.refresh_software_view()?;
        descriptor(&entry, Some(binding))
    }

    /// Stop future selection. Already registered jobs retain environment.json
    /// and finish or cancel through the ordinary execution receipt.
    pub fn disable_environment(
        &self,
        reference: &ExecutionEnvironmentRef,
    ) -> Result<ExecutionEnvironmentDescriptor> {
        let lock = self.dispatch_lock()?;
        let entry = self.lookup_environment(reference)?;
        let entry = registry::save(
            &self.state_root,
            &entry.definition,
            entry.deployed,
            Some(false),
        )?;
        drop(lock);
        self.refresh_software_view()?;
        descriptor(&entry, None)
    }

    /// Re-enable the same installed version after checking its current materials.
    pub fn enable_environment(
        &self,
        reference: &ExecutionEnvironmentRef,
    ) -> Result<ExecutionEnvironmentDescriptor> {
        let entry = self.lookup_environment(reference)?;
        let binding = self.verify_environment(&entry.definition, entry.deployed, false, None)?;
        let lock = self.dispatch_lock()?;
        let entry = registry::save(
            &self.state_root,
            &entry.definition,
            entry.deployed,
            Some(true),
        )?;
        drop(lock);
        self.refresh_software_view()?;
        descriptor(&entry, Some(binding))
    }

    /// Inspect registered versions, reusing unchanged local validations. Remote
    /// backends retain their live checks. Disabled or invalid entries remain visible.
    pub fn execution_environments(&self) -> Result<Vec<ExecutionEnvironmentDescriptor>> {
        self.execution_environments_for_scope(None)
    }

    pub fn execution_environments_for_scope(
        &self,
        scope: Option<&aros_protocol::WorkspaceWriteScope>,
    ) -> Result<Vec<ExecutionEnvironmentDescriptor>> {
        let mut entries = registry::list(&self.state_root)?;
        for definition in &self.options.environments {
            if !entries.iter().any(|entry| entry.definition == *definition) {
                entries.push(registry::Entry {
                    definition: definition.clone(),
                    enabled: true,
                    deployed: true,
                });
            }
        }
        entries
            .iter()
            .map(|entry| {
                let mut item = descriptor(entry, None)?;
                if entry.enabled {
                    let result = (|| {
                        if registry::identity(&self.state_root, &entry.definition)?
                            .is_some_and(|stored| stored.definition != entry.definition)
                        {
                            return Err(registry::conflict());
                        }
                        self.verify_environment(&entry.definition, entry.deployed, true, scope)
                    })();
                    match result {
                        Ok(binding) => {
                            item.available = true;
                            item.binding = Some(binding);
                        }
                        Err(error) => item.detail = Some(error.to_string()),
                    }
                }
                Ok(item)
            })
            .collect()
    }

    pub(crate) fn prepare_python(
        &self,
        backend: &BackendConfig,
        request: &ExecutionRequest,
        directory: &Path,
        receipt: &mut ExecutionReceipt,
    ) -> Result<Option<backends::Admission>> {
        let Some(definition @ EnvironmentConfig::Python { .. }) =
            stored_definition(request, directory)?
        else {
            return Ok(None);
        };
        definition.validate(backend)?;
        if !matches!(backend, BackendConfig::Local { .. }) {
            let pinned = pinned_backend(backend.clone(), &definition)?;
            python::verify_scoped(&definition, self, false, true, |command| {
                self.probe_environment(&pinned, command, request.write_scope.as_ref(), Some(request))
            })?;
            return Ok(None);
        }
        let mut reserved = None;
        let checked = validation::installed(
            &self.state_root, &definition, self.workspace.root(), false, true,
            |path| {
                reserved = self.reserve_capacity(backend, request, directory, receipt, Some(path))?;
                reserved
                    .as_mut()
                    .and_then(|slot| slot.activation_lock.take())
                    .ok_or_else(|| backends::invalid("Python activation cancelled"))
            },
            |materials| {
                let installed = python::verify_materials(&definition, self, false, materials)?;
                let probe = ExecutionRequest {
                    execution_id: request.execution_id.clone(),
                    command: installed.probe_command()?,
                    timeout_ms: Some(15_000),
                    max_output_bytes: Some(4096),
                    write_scope: request.write_scope.clone(),
                    ..Default::default()
                };
                self.probe_local_python(&self.options.policy.apply(&probe, backend), directory, request)?;
                Ok(installed)
            },
        );
        if receipt.status == aros_protocol::ExecutionStatus::Cancelled {
            return Ok(None);
        }
        if directory.join("cancel").exists() {
            crate::job_control::cancel_before_start(directory, receipt)?;
            return Ok(None);
        }
        checked?;
        Ok(reserved)
    }

    fn probe_local_python(
        &self,
        probe: &ExecutionRequest,
        directory: &Path,
        request: &ExecutionRequest,
    ) -> Result<()> {
        use crate::process::{new_receipt, supervise, ExecutionIo, ProcessMode};
        let scratch = tempfile::tempdir_in(directory)?;
        let path = scratch.path();
        storage::write_json(&path.join("io.json"), &ExecutionIo::Pipes)?;
        let mut receipt = new_receipt(probe);
        let pooled = self.local_resources.get().is_some();
        supervise(
            probe, &self.workspace, self.workspace.root(), directory, &mut receipt,
            ProcessMode::Preparation { scratch: path, pooled },
            self.process_owner.as_deref(),
        )?;
        if receipt.status == aros_protocol::ExecutionStatus::Cancelled {
            return Err(backends::invalid("Python activation cancelled"));
        }
        if receipt.status != aros_protocol::ExecutionStatus::Completed || receipt.exit_code != Some(0) {
            let error = std::fs::read(path.join("stderr"))?;
            let length = request.max_output_bytes.unwrap_or(u64::MAX).min(error.len() as u64);
            std::fs::write(directory.join("stderr"), &error[..length as usize])?;
            return Err(backends::invalid(format!(
                "selected environment check failed: {}{}",
                receipt.error.as_deref().unwrap_or(""),
                String::from_utf8_lossy(&error)
            )));
        }
        if pooled {
            std::fs::remove_file(directory.join("resource-launch.json"))?;
        }
        Ok(())
    }

    /// Called after queue admission. Uses the saved definition, never the current
    /// registry, so replacing deployment configuration cannot retarget queued work.
    pub(crate) fn activate_environment(
        &self,
        backend: &BackendConfig,
        request: &ExecutionRequest,
        cwd: &Path,
        directory: &Path,
        receipt: &mut ExecutionReceipt,
    ) -> Result<(BackendConfig, ExecutionRequest)> {
        let Some(definition) = stored_definition(request, directory)? else {
            #[allow(unused_mut)]
            let mut selected = request.clone();
            #[cfg(windows)]
            if matches!(backend, BackendConfig::Local { .. })
                && !selected
                    .env
                    .keys()
                    .any(|key| key.eq_ignore_ascii_case("PATH"))
            {
                if let Some(path) = crate::process::execution_path(self.research_python()) {
                    selected
                        .env
                        .insert("PATH".into(), path.to_string_lossy().into_owned());
                }
            }
            return Ok((backend.clone(), selected));
        };
        definition.validate(backend)?;
        self.verify_toolchain_access(&definition, backend)?;
        let backend = pinned_backend(backend.clone(), &definition)?;
        let container = matches!(backend, BackendConfig::Container { .. });
        let (binding, backend, request) = match &definition {
            EnvironmentConfig::Python { .. } => {
                let path = environment_path(&backend, self.workspace.root())?;
                let (mut installed, validated) =
                    python::installed(&definition, self)?;
                let request =
                    python::activate(request, cwd, &mut installed.binding, &path, container, &self.workspace)?;
                let request = if validated {
                    request
                } else {
                    installed.before_execution(request)?
                };
                (installed.binding, backend, request)
            }
            EnvironmentConfig::Toolchain { .. } => {
                let path = environment_path(&backend, self.workspace.root())?;
                let (binding, request) = toolchain::activate(
                    &definition,
                    request,
                    self,
                    cwd,
                    &path,
                    &backend,
                )?;
                (binding, backend, request)
            }
            EnvironmentConfig::Container { image_id, .. } => {
                let actual = backends::container::image_id(&backend, image_id)?;
                if &actual != image_id {
                    return Err(backends::invalid("container image identity changed"));
                }
                let mut backend = backend.clone();
                let BackendConfig::Container { image, .. } = &mut backend else {
                    return Err(backends::invalid("saved environment backend mismatch"));
                };
                *image = actual.clone();
                let mut binding = definition.binding()?;
                binding.image_id = Some(actual);
                // Relative argv is resolved by the pinned image's own PATH.
                binding.resolved_program = request
                    .command
                    .first()
                    .filter(|p| p.starts_with('/'))
                    .cloned();
                (binding, backend, request.clone())
            }
        };
        receipt.environment = Some(binding);
        storage::write_json(&directory.join("receipt.json"), receipt)?;
        Ok((backend, request))
    }
}

fn pinned_backend(
    mut backend: BackendConfig,
    definition: &EnvironmentConfig,
) -> Result<BackendConfig> {
    let image_id = match definition {
        EnvironmentConfig::Python { image_id, .. }
        | EnvironmentConfig::Toolchain { image_id, .. } => image_id.as_ref(),
        EnvironmentConfig::Container { image_id, .. } => Some(image_id),
    };
    if let Some(image_id) = image_id {
        let BackendConfig::Container { image, .. } = &mut backend else {
            return Err(backends::invalid("saved environment backend mismatch"));
        };
        *image = image_id.clone();
    }
    Ok(backend)
}

fn environment_path(backend: &BackendConfig, workspace: &Path) -> Result<std::ffi::OsString> {
    if let BackendConfig::Container { image, .. } = backend {
        let result = backends::container::checked(
            backend,
            &[
                "image".into(),
                "inspect".into(),
                "--format".into(),
                "{{json .Config.Env}}".into(),
                image.clone(),
            ],
        )?;
        let environment: Option<Vec<String>> = serde_json::from_slice(&result.stdout)?;
        return Ok(environment
            .unwrap_or_default()
            .into_iter()
            .find_map(|value| value.strip_prefix("PATH=").map(str::to_owned))
            .unwrap_or_else(|| {
                "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into()
            })
            .into());
    }
    Ok(crate::process::base_environment(workspace)
        .into_iter()
        .find(|(name, _)| name == "PATH")
        .map(|(_, value)| value)
        .unwrap_or_default())
}

pub(crate) fn stored_definition(
    request: &ExecutionRequest,
    dir: &Path,
) -> Result<Option<EnvironmentConfig>> {
    if request.environment_ref.is_none() && !dir.join("environment.json").exists() {
        return Ok(None);
    }
    let definition: EnvironmentConfig = storage::read_json(&dir.join("environment.json"))?;
    if let Some(reference) = &request.environment_ref {
        if definition.reference()? != *reference {
            return Err(backends::invalid(
                "saved environment definition does not match the request",
            ));
        }
    }
    Ok(Some(definition))
}

fn descriptor(
    entry: &registry::Entry,
    binding: Option<ExecutionEnvironmentBinding>,
) -> Result<ExecutionEnvironmentDescriptor> {
    Ok(ExecutionEnvironmentDescriptor {
        reference: entry.definition.reference()?,
        backend_id: entry.definition.backend_id().into(),
        kind: entry.definition.kind().into(),
        enabled: entry.enabled,
        available: entry.enabled && binding.is_some(),
        binding,
        detail: (!entry.enabled)
            .then(|| "Disabled for new executions; existing jobs keep their frozen version".into()),
    })
}
