use crate::{backends::invalid, storage, BackendConfig, LocalExecutor, Result};
use aros_protocol::{
    ComputeTarget, ComputeTargetAuthentication, ComputeTargetState, ComputeTargetWrite,
    ExecutionRequest,
};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fs, io, path::PathBuf};

#[derive(Clone, Serialize, Deserialize)]
struct StoredTarget {
    target: ComputeTargetWrite,
    binding_id: String,
    #[serde(
        default,
        alias = "private_key_file",
        skip_serializing_if = "Option::is_none"
    )]
    credential_file: Option<PathBuf>,
    #[serde(default)]
    observation: Option<TargetObservation>,
}

#[derive(Clone, Serialize, Deserialize)]
struct TargetObservation {
    #[serde(default)]
    observed_at: Option<String>,
    state: ComputeTargetState,
    detail: Option<String>,
    logical_cpus: Option<u64>,
    #[serde(default)]
    cpu_cores: Option<f64>,
    #[serde(default)]
    memory_limit_bytes: Option<u64>,
}

impl LocalExecutor {
    pub(crate) fn has_compute_target(&self, target_id: &str) -> Result<bool> {
        Ok(self.stored_compute_targets()?.contains_key(target_id))
    }

    fn stored_compute_targets(&self) -> Result<BTreeMap<String, StoredTarget>> {
        match storage::read_json(&self.state_root.join("compute-targets.json")) {
            Ok(targets) => Ok(targets),
            Err(crate::ExecutionError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
                Ok(BTreeMap::new())
            }
            Err(error) => Err(error),
        }
    }

    fn compute_target_view(&self, entry: StoredTarget, active_jobs: u64) -> ComputeTarget {
        let mut view = ComputeTarget {
            observed_at: None,
            backend_id: entry.target.target_id.clone(),
            target: entry.target,
            state: if self.options.user_connections.is_some() {
                ComputeTargetState::NotChecked
            } else {
                ComputeTargetState::Unavailable
            },
            detail: self
                .options
                .user_connections
                .is_none()
                .then(|| "User connections are not enabled on this execution host".into()),
            logical_cpus: None,
            cpu_cores: None,
            memory_bytes: None,
            active_jobs,
        };
        if self.options.user_connections.is_some() {
            if entry.credential_file.is_none() {
                view.state = ComputeTargetState::AuthenticationRequired;
                view.detail = Some(missing_credential(view.target.authentication).into());
            } else if let Some(observation) = entry.observation {
                view.state = observation.state;
                view.observed_at = observation.observed_at;
                view.detail = observation.detail;
                view.logical_cpus = observation.logical_cpus;
                view.cpu_cores = observation.cpu_cores;
                view.memory_bytes = observation.memory_limit_bytes;
            }
        }
        view
    }

    pub fn compute_targets(&self) -> Result<Vec<ComputeTarget>> {
        let active = self.compute_job_counts()?;
        Ok(self
            .stored_compute_targets()?
            .into_values()
            .map(|entry| {
                let count = active.get(&entry.target.target_id).copied().unwrap_or(0);
                self.compute_target_view(entry, count)
            })
            .collect())
    }

    pub fn compute_target(&self, target_id: &str) -> Result<ComputeTarget> {
        let entry = self
            .stored_compute_targets()?
            .remove(target_id)
            .ok_or_else(|| crate::ExecutionError::NotFound(target_id.into()))?;
        let active = self
            .compute_job_counts()?
            .get(target_id)
            .copied()
            .unwrap_or(0);
        Ok(self.compute_target_view(entry, active))
    }

    fn compute_job_counts(&self) -> Result<BTreeMap<String, u64>> {
        let ids = {
            let db = self.index.lock().unwrap();
            let mut query = db
                .prepare("SELECT id FROM execution_order WHERE terminal=0")
                .map_err(io::Error::other)?;
            let rows = query
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(io::Error::other)?;
            rows.collect::<std::result::Result<Vec<_>, _>>()
                .map_err(io::Error::other)?
        };
        let mut counts = BTreeMap::new();
        for id in ids {
            let directory = self.execution_dir(&id)?;
            let receipt: aros_protocol::ExecutionReceipt =
                match storage::read_json(&directory.join("receipt.json")) {
                    Ok(receipt) => receipt,
                    Err(crate::ExecutionError::Io(error))
                        if error.kind() == io::ErrorKind::NotFound =>
                    {
                        continue
                    }
                    Err(error) => return Err(error),
                };
            if receipt.status.is_terminal() {
                continue;
            }
            if let BackendConfig::Ssh {
                backend_id,
                managed: Some(_),
                ..
            } = self.stored_backend(&directory)?
            {
                *counts.entry(backend_id).or_default() += 1;
            }
        }
        Ok(counts)
    }

    pub fn save_compute_target(
        &self,
        target: ComputeTargetWrite,
        credential: &str,
    ) -> Result<ComputeTarget> {
        if self.options.user_connections.is_none() {
            return Err(invalid(
                "User connections are not enabled on this execution host",
            ));
        }
        validate_target(&target)?;
        if credential_is_empty(target.authentication, credential) {
            return Err(invalid(missing_credential(target.authentication)));
        }
        if target.target_id == "local"
            || self
                .options
                .backends
                .iter()
                .any(|backend| backend.id() == target.target_id)
        {
            return Err(invalid(
                "Compute target identity is already used by a deployment backend",
            ));
        }
        let _dispatch = self.dispatch_lock()?;
        let mut targets = self.stored_compute_targets()?;
        if let Some(previous) = targets.get(&target.target_id) {
            if previous.target == target && same_credential(previous, credential)? {
                return self.compute_target(&target.target_id);
            }
        }
        let entry = self.project_compute_target(target, credential)?;
        targets.insert(entry.target.target_id.clone(), entry.clone());
        storage::write_json(&self.state_root.join("compute-targets.json"), &targets)?;
        self.compute_target(&entry.target.target_id)
    }

    pub fn refresh_compute_credential(&self, reference: &str, credential: &str) -> Result<usize> {
        let _dispatch = self.dispatch_lock()?;
        let mut targets = self.stored_compute_targets()?;
        let mut updated = 0;
        for entry in targets
            .values_mut()
            .filter(|entry| entry.target.credential_ref == reference)
        {
            if !same_credential(entry, credential)? {
                *entry = self.project_compute_target(entry.target.clone(), credential)?;
                updated += 1;
            }
        }
        if updated > 0 {
            storage::write_json(&self.state_root.join("compute-targets.json"), &targets)?;
        }
        Ok(updated)
    }

    fn project_compute_target(
        &self,
        target: ComputeTargetWrite,
        credential: &str,
    ) -> Result<StoredTarget> {
        let binding_id = uuid::Uuid::new_v4().simple().to_string();
        if credential_is_empty(target.authentication, credential) {
            return Ok(StoredTarget {
                target,
                binding_id,
                credential_file: None,
                observation: None,
            });
        }
        let directory = self.state_root.join("compute-targets").join(&binding_id);
        fs::create_dir_all(&directory)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))?;
        }
        let credential_file = directory.join("credential");
        storage::atomic_write(&credential_file, credential.as_bytes())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&credential_file, fs::Permissions::from_mode(0o600))?;
        }
        Ok(StoredTarget {
            target,
            binding_id,
            credential_file: Some(credential_file),
            observation: None,
        })
    }

    pub fn remove_compute_target(&self, target_id: &str) -> Result<()> {
        let _dispatch = self.dispatch_lock()?;
        let mut targets = self.stored_compute_targets()?;
        if targets.remove(target_id).is_some() {
            storage::write_json(&self.state_root.join("compute-targets.json"), &targets)?;
        }
        Ok(())
    }

    pub fn check_compute_target(&self, target_id: &str) -> Result<ComputeTarget> {
        let original = self
            .stored_compute_targets()?
            .remove(target_id)
            .ok_or_else(|| crate::ExecutionError::NotFound(target_id.into()))?;
        if original.credential_file.is_none() {
            return self.compute_target(target_id);
        }
        let mut view = self.compute_target_view(
            original.clone(),
            self.compute_job_counts()?
                .get(target_id)
                .copied()
                .unwrap_or(0),
        );
        let observed = self
            .selected_backend(&ExecutionRequest {
                backend_id: Some(target_id.into()),
                ..Default::default()
            })
            .and_then(|backend| crate::backends::ssh::probe(&backend));
        match observed {
            Ok(value) => {
                view.state = ComputeTargetState::Available;
                view.detail = None;
                view.logical_cpus = value
                    .get("logical_cpus")
                    .and_then(serde_json::Value::as_u64);
                view.cpu_cores = value.get("cpu_cores").and_then(serde_json::Value::as_f64);
                view.memory_bytes = value
                    .get("memory_bytes")
                    .and_then(serde_json::Value::as_u64);
            }
            Err(error) => {
                view.state = ComputeTargetState::Unavailable;
                view.detail = Some(error.to_string());
            }
        }
        let _dispatch = self.dispatch_lock()?;
        let mut targets = self.stored_compute_targets()?;
        if let Some(current) = targets.get_mut(target_id) {
            if current.binding_id == original.binding_id {
                view.observed_at = Some(crate::process::now());
                current.observation = Some(TargetObservation {
                    observed_at: view.observed_at.clone(),
                    state: view.state,
                    detail: view.detail.clone(),
                    logical_cpus: view.logical_cpus,
                    cpu_cores: view.cpu_cores,
                    memory_limit_bytes: view.memory_bytes,
                });
                storage::write_json(&self.state_root.join("compute-targets.json"), &targets)?;
                return Ok(view);
            }
        }
        self.compute_target(target_id)
    }

    pub(crate) fn configured_compute_backend(
        &self,
        backend_id: &str,
    ) -> Result<Option<BackendConfig>> {
        let Some(entry) = self.stored_compute_targets()?.remove(backend_id) else {
            return Ok(None);
        };
        let credential_file = entry
            .credential_file
            .ok_or_else(|| invalid(missing_credential(entry.target.authentication)))?;
        let transport =
            self.resolve_connection_transport(entry.target.network_connection_id.as_deref())?;
        let state_root = match entry.target.state_root {
            Some(path) => path,
            None => format!(
                "~/.origo/execution/{}/{}",
                self.identity()?.trim(),
                entry.binding_id
            ),
        };
        Ok(Some(BackendConfig::Ssh {
            backend_id: entry.target.target_id,
            target: entry.target.host,
            workspace_root: entry.target.workspace_root,
            state_root,
            program: "ssh".into(),
            options: Vec::new(),
            python: entry.target.python,
            max_concurrent: entry.target.max_concurrent as usize,
            managed: Some(crate::backends::ManagedSsh {
                transport,
                username: entry.target.username,
                port: entry.target.port as u16,
                authentication: entry.target.authentication,
                credential_file,
                known_hosts_file: format!("/connection/ssh/{}/known_hosts", entry.binding_id),
            }),
        }))
    }
}

fn credential_is_empty(authentication: ComputeTargetAuthentication, credential: &str) -> bool {
    match authentication {
        ComputeTargetAuthentication::PrivateKey => credential.trim().is_empty(),
        ComputeTargetAuthentication::Password => credential.is_empty(),
    }
}

fn missing_credential(authentication: ComputeTargetAuthentication) -> &'static str {
    match authentication {
        ComputeTargetAuthentication::PrivateKey => "The selected SSH credential has no private key",
        ComputeTargetAuthentication::Password => "The selected SSH credential has no password",
    }
}

fn same_credential(entry: &StoredTarget, credential: &str) -> Result<bool> {
    let Some(path) = &entry.credential_file else {
        return Ok(credential_is_empty(entry.target.authentication, credential));
    };
    match fs::read_to_string(path) {
        Ok(stored) => Ok(stored == credential),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn validate_target(target: &ComputeTargetWrite) -> Result<()> {
    if target.target_id.is_empty()
        || target.target_id.len() > 128
        || !target
            .target_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
    {
        return Err(invalid(
            "Compute target identity must contain 1-128 letters, digits, dashes or underscores",
        ));
    }
    if target.host.is_empty()
        || target.host.starts_with('-')
        || target.host.chars().any(|character| {
            character.is_whitespace() || character.is_control() || character == '/'
        })
        || target.username.is_empty()
        || target.username.chars().any(char::is_control)
    {
        return Err(invalid(
            "SSH requires a host name or address and a username",
        ));
    }
    if target.port == 0
        || target.port > 65535
        || target.max_concurrent == 0
        || target.max_concurrent > 256
    {
        return Err(invalid(
            "SSH port must be 1-65535 and concurrency must be 1-256",
        ));
    }
    if !target.workspace_root.starts_with('/')
        || target.workspace_root == "/"
        || target
            .state_root
            .as_ref()
            .is_some_and(|root| !root.starts_with('/'))
    {
        return Err(invalid("SSH workspace and explicit state paths must be absolute POSIX paths; workspace cannot be /"));
    }
    if target.passphrase_ref.is_some() {
        return Err(invalid("SSH private key passphrases are not supported"));
    }
    if target.credential_ref.is_empty() || target.python.trim().is_empty() {
        return Err(invalid(
            "SSH requires a credential reference and a nonempty Python program",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
