use super::{invalid, LocalResourcePool, LocalResourceSnapshot, ResourceLease};
use crate::{storage, BackendConfig, ExecutionError, LocalExecutor, Result};
use aros_protocol::{ExecutionReceipt, ExecutionRequest};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(Debug)]
pub(crate) struct PoolBinding {
    pub pool: Arc<LocalResourcePool>,
    pub user_id: String,
}
#[derive(Serialize, Deserialize)]
struct StoredBinding {
    root: PathBuf,
    pool_id: String,
    user_id: String,
    /// Only the single-user Host may colocate its owned state in System/state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    personal_state_root: Option<PathBuf>,
}

fn validate_location(
    workspace: &Path,
    state: &Path,
    pool: &Path,
    personal_state_root: Option<&Path>,
) -> Result<()> {
    if let Some(owner) = personal_state_root {
        if fs::canonicalize(owner)? != owner
            || state != owner.join("execution")
            || pool != owner.join("execution-resources")
        {
            return Err(invalid(
                "personal resources and executor must belong to the same Host state directory",
            ));
        }
        if owner.starts_with(workspace)
            && !owner.starts_with(workspace.join("System").join("state"))
        {
            return Err(invalid(
                "personal Host state inside the research workspace must be under System/state",
            ));
        }
    } else if pool.starts_with(workspace) {
        return Err(invalid(
            "shared resource state must remain outside the research workspace",
        ));
    }
    Ok(())
}

pub(crate) fn restore(workspace: &Path, state: &Path) -> Result<Option<PoolBinding>> {
    let stored: StoredBinding = match storage::read_json(&state.join("local-resource-pool.json")) {
        Ok(value) => value,
        Err(ExecutionError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(None)
        }
        Err(error) => return Err(error),
    };
    let pool = Arc::new(LocalResourcePool::reopen(&stored.root)?);
    if pool.settings.pool_id != stored.pool_id {
        return Err(invalid("executor resource pool identity changed"));
    }
    let personal_state_root = stored.personal_state_root.as_deref()
        .map(fs::canonicalize).transpose()?;
    validate_location(
        workspace,
        state,
        &pool.root,
        personal_state_root.as_deref(),
    )?;
    Ok(Some(PoolBinding {
        pool,
        user_id: stored.user_id,
    }))
}

impl LocalExecutor {
    /// Bind before dispatch. Identity comes from the deployment's authenticated
    /// account, never from an execution's model-controlled request.
    pub fn bind_local_resources(&self, pool: Arc<LocalResourcePool>, user_id: &str) -> Result<()> {
        self.bind_resources(pool, user_id, None)
    }

    /// The personal Host owns both sibling stores, including in the visible
    /// System/state layout. This is not the shared, multi-account pool entry.
    /// Explicitly configured shared pools continue to use bind_local_resources.
    pub fn bind_personal_local_resources(
        &self,
        pool: Arc<LocalResourcePool>,
        user_id: &str,
        host_state_root: impl AsRef<Path>,
    ) -> Result<()> {
        self.bind_resources(pool, user_id, Some(fs::canonicalize(host_state_root)?))
    }

    fn bind_resources(
        &self,
        pool: Arc<LocalResourcePool>,
        user_id: &str,
        personal_state_root: Option<PathBuf>,
    ) -> Result<()> {
        if user_id.is_empty()
            || user_id.len() > 128
            || !user_id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
        {
            return Err(invalid("resource user_id must be an ASCII identifier"));
        }
        validate_location(
            self.workspace.root(),
            &self.state_root,
            &pool.root,
            personal_state_root.as_deref(),
        )?;
        let _dispatch = self.dispatch_lock()?;
        if let Some(current) = self.local_resources.get() {
            if current.pool.root != pool.root
                || current.pool.settings != pool.settings
                || current.user_id != user_id
            {
                return Err(invalid(
                    "executor is already bound to a different resource pool/account",
                ));
            }
            return Ok(());
        }
        if let Some(stored) = restore(self.workspace.root(), &self.state_root)? {
            if stored.pool.root != pool.root || stored.user_id != user_id {
                return Err(invalid("persisted executor resource binding differs"));
            }
        } else {
            // One-time migration check. Existing unmanaged jobs cannot be
            // silently treated as zero resource use when binding a new pool.
            for entry in fs::read_dir(self.state_root.join("executions"))? {
                let directory = entry?.path();
                if !directory.join("request.json").is_file() {
                    continue;
                }
                let receipt: ExecutionReceipt =
                    storage::read_json(&directory.join("receipt.json"))?;
                if !receipt.status.is_terminal()
                    && !matches!(self.stored_backend(&directory)?, BackendConfig::Ssh { .. })
                {
                    return Err(invalid("finish or reconcile existing unpooled local jobs before attaching shared resource admission"));
                }
            }
        }
        storage::write_json(
            &self.state_root.join("local-resource-pool.json"),
            &StoredBinding {
                root: pool.root.clone(),
                pool_id: pool.settings.pool_id.clone(),
                user_id: user_id.into(),
                personal_state_root,
            },
        )?;
        self.local_resources
            .set(PoolBinding {
                pool,
                user_id: user_id.into(),
            })
            .map_err(|_| invalid("resource binding was set concurrently"))?;
        Ok(())
    }

    /// Aggregate capacity, not another user's workload identities or paths.
    pub fn resource_snapshot(&self) -> Result<Option<LocalResourceSnapshot>> {
        self.local_resources
            .get()
            .map(|binding| binding.pool.snapshot())
            .transpose()
    }

    pub fn execution_waiting_for_resources(&self, execution_id: &str) -> Result<bool> {
        let Some(binding) = self.local_resources.get() else { return Ok(false); };
        binding.pool.waiting_for_resources(&binding.user_id, &self.execution_dir(execution_id)?)
    }

    pub(crate) fn user_container_slice(&self) -> Option<String> {
        let binding = self.local_resources.get()?;
        let environment = binding.pool.settings.user_environment.as_ref()?;
        Some(format!("{}-{:x}.slice", environment.container_slice_prefix,
            Sha256::digest(format!("{}\0{}", binding.pool.settings.pool_id, binding.user_id).as_bytes())))
    }

    pub(crate) fn uses_user_environment(&self) -> bool {
        self.local_resources.get().is_some_and(|binding| binding.pool.settings.user_environment.is_some())
    }

    pub(crate) fn validate_resources(
        &self,
        backend: &BackendConfig,
        request: &ExecutionRequest,
    ) -> Result<()> {
        if matches!(backend, BackendConfig::Ssh { .. }) {
            if request.resources.is_some() {
                return Err(ExecutionError::Unsupported(
                    "shared local resource admission for SSH; remote limits remain backend-owned",
                ));
            }
            return Ok(());
        }
        if let Some(binding) = self.local_resources.get() {
            if binding.pool.settings.user_environment.is_some() && !matches!(backend, BackendConfig::Container { .. }) {
                return Err(invalid("user environment resources require the container backend"));
            }
            binding.pool.normalize(request)?;
        } else if request.resources.is_some() {
            return Err(ExecutionError::Unsupported(
                "resource reservations require a configured shared local pool",
            ));
        }
        Ok(())
    }

    pub(crate) fn resource_ticket(
        &self,
        backend: &BackendConfig,
        request: &ExecutionRequest,
        directory: &Path,
    ) -> Result<Option<ResourceLease>> {
        if matches!(backend, BackendConfig::Ssh { .. }) {
            return Ok(None);
        }
        self.local_resources
            .get()
            .map(|binding| {
                binding
                    .pool
                    .enqueue(&binding.user_id, request, directory, backend)
            })
            .transpose()
    }

    pub(crate) fn resource_notify(&self) {
        if let Some(binding) = self.local_resources.get() {
            binding.pool.notify();
        }
    }

    pub(crate) fn release_unstarted_allocation(&self, directory: &Path) -> Result<()> {
        if let Some(binding) = self.local_resources.get() {
            binding.pool.release_unstarted_allocation(&binding.user_id, directory)?;
        }
        Ok(())
    }

    pub(crate) fn release_resources_for_purge(&self, directory: &Path) -> Result<bool> {
        let Some(binding) = self.local_resources.get() else {
            return Ok(true);
        };
        let lease: Option<(String, String)> = binding.pool.db.lock().unwrap().query_row(
            "SELECT id,backend FROM leases WHERE user_id=?1 AND directory=?2",
            params![binding.user_id, directory.to_string_lossy()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional().map_err(super::sql)?;
        let Some((id, backend)) = lease else {
            return Ok(true);
        };
        if !super::native::finished(directory, &serde_json::from_str(&backend)?)? {
            return Ok(false);
        }
        binding.pool.remove(&id)?;
        Ok(true)
    }

    pub(crate) fn apply_resource_environment(&self, backend: &BackendConfig, request: &mut ExecutionRequest, receipt: &ExecutionReceipt) {
        let environment = self.local_resources.get().and_then(|binding| binding.pool.settings.user_environment.as_ref());
        apply_environment(backend, request, receipt, environment);
    }
}

fn apply_environment(backend: &BackendConfig, request: &mut ExecutionRequest, receipt: &ExecutionReceipt, environment: Option<&super::UserEnvironmentResources>) {
    let Some(binding) = &receipt.resources else {
        return;
    };
    let mut cpu_millis = if binding.cpu_millis == 0 {
        environment.map_or(0, |user| user.cpu_millis)
    } else { binding.cpu_millis };
    let mut memory_bytes = if binding.memory_bytes == 0 {
        environment.map_or(0, |user| user.memory_bytes)
    } else { binding.memory_bytes };
    if let Some(limit) = request.limits.cpu_cores {
        cpu_millis = cpu_millis.min((limit * 1000.0).ceil() as u64);
    }
    if let Some(limit) = request.limits.memory_bytes {
        memory_bytes = memory_bytes.min(limit);
    }
    if matches!(backend, BackendConfig::Container { .. }) && request.resources.is_some() {
        let cpu_cores = cpu_millis as f64 / 1000.0;
        request.limits.cpu_cores = Some(request.limits.cpu_cores.map_or(cpu_cores, |limit| limit.min(cpu_cores)));
        request.limits.memory_bytes = Some(memory_bytes);
    }
    request.env.insert(
        "AROS_RESOURCE_CPU_MILLIS".into(),
        cpu_millis.to_string(),
    );
    request.env.insert(
        "AROS_RESOURCE_MEMORY_BYTES".into(),
        memory_bytes.to_string(),
    );
    let threads = cpu_millis.div_ceil(1000).max(1).to_string();
    for name in [
        "OMP_NUM_THREADS", "OPENBLAS_NUM_THREADS", "MKL_NUM_THREADS",
        "NUMEXPR_NUM_THREADS", "VECLIB_MAXIMUM_THREADS",
    ] {
        if !request.env.keys().any(|key| {
            if cfg!(windows) { key.eq_ignore_ascii_case(name) } else { key == name }
        }) {
            request.env.insert(name.into(), threads.clone());
        }
    }
    let devices = binding
        .gpus
        .iter()
        .map(|g| g.device_id.as_str())
        .collect::<Vec<_>>()
        .join(",");
    request
        .env
        .insert("CUDA_VISIBLE_DEVICES".into(), devices.clone());
    request.env.insert(
        "NVIDIA_VISIBLE_DEVICES".into(),
        if devices.is_empty() {
            "void".into()
        } else {
            devices
        },
    );
}
