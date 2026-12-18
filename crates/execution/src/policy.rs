use crate::{backends::invalid, BackendConfig, ExecutionError, LocalExecutor, Result, Workspace};
use aros_protocol::{ExecutionLimits, ExecutionRequest};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(tag = "access", rename_all = "snake_case", deny_unknown_fields)]
pub enum FilesystemPolicy {
    #[default]
    Unrestricted,
    ReadOnly,
    Restricted {
        #[serde(default)]
        read_only: Vec<PathBuf>,
        #[serde(default)]
        read_write: Vec<PathBuf>,
    },
}

impl From<aros_protocol::ExternalAccess> for FilesystemPolicy {
    fn from(access: aros_protocol::ExternalAccess) -> Self {
        match access {
            aros_protocol::ExternalAccess::None => Self::Restricted { read_only: Vec::new(), read_write: Vec::new() },
            aros_protocol::ExternalAccess::Read => Self::ReadOnly,
            aros_protocol::ExternalAccess::ReadWrite => Self::Unrestricted,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcessNetwork {
    #[default]
    Inherit,
    Isolated,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct ProcessGrants {
    pub read_only: Vec<PathBuf>,
    pub read_write: Vec<PathBuf>,
}

impl ProcessGrants {
    pub(crate) fn is_empty(&self) -> bool {
        self.read_only.is_empty() && self.read_write.is_empty()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct ProcessPathAlias {
    pub source: PathBuf,
    pub target: PathBuf,
    pub writable: bool,
    pub service: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ExecutionPolicy {
    pub default_backend: String,
    pub allowed_backends: Option<Vec<String>>,
    pub filesystem: FilesystemPolicy,
    pub private_paths: Vec<PathBuf>,
    pub network: ProcessNetwork,
    pub limits: ExecutionLimits,
}

impl Default for ExecutionPolicy {
    fn default() -> Self {
        Self {
            default_backend: "local".into(),
            allowed_backends: None,
            filesystem: FilesystemPolicy::default(),
            private_paths: Vec::new(),
            network: ProcessNetwork::default(),
            limits: ExecutionLimits::default(),
        }
    }
}

impl ExecutionPolicy {
    pub fn allows_backend(&self, id: &str) -> bool {
        self.allowed_backends
            .as_ref()
            .is_none_or(|ids| ids.iter().any(|value| value == id))
    }

    pub(crate) fn validate(&self, backends: &[BackendConfig]) -> Result<()> {
        let configured =
            |id: &str| id == "local" || backends.iter().any(|backend| backend.id() == id);
        if !configured(&self.default_backend) || !self.allows_backend(&self.default_backend) {
            return Err(invalid(
                "default execution backend must be configured and allowed by deployment policy",
            ));
        }
        if let Some(ids) = &self.allowed_backends {
            let unique: std::collections::BTreeSet<_> = ids.iter().collect();
            if unique.len() != ids.len() || ids.iter().any(|id| !configured(id)) {
                return Err(invalid(
                    "allowed execution backends must be unique configured identities",
                ));
            }
        }
        if let FilesystemPolicy::Restricted {
            read_only,
            read_write,
        } = &self.filesystem
        {
            for path in read_only.iter().chain(read_write) {
                if !path.is_absolute()
                    || path
                        .components()
                        .any(|part| matches!(part, std::path::Component::ParentDir))
                {
                    return Err(invalid(
                        "filesystem grants require absolute paths without parent components",
                    ));
                }
            }
        }
        for path in &self.private_paths {
            if !path.is_absolute() || path.components().any(|part| matches!(part, std::path::Component::ParentDir)) {
                return Err(invalid("private control paths require absolute paths without parent components"));
            }
        }
        Ok(())
    }

    pub(crate) fn bind(
        &self,
        workspace: &Path,
        state: &Path,
    ) -> Result<(Self, Vec<ProcessPathAlias>)> {
        let mut policy = self.clone();
        let mut aliases = Vec::new();
        if policy.filesystem != FilesystemPolicy::Unrestricted {
            if state.starts_with(workspace) {
                return Err(invalid("restricted execution requires control state outside the research workspace"));
            }
            policy.private_paths.push(state.to_owned());
            for path in &mut policy.private_paths {
                *path = fs::canonicalize(&*path)?;
                if workspace.starts_with(&*path) {
                    return Err(invalid("private control paths cannot contain the research workspace"));
                }
            }
            policy.private_paths.sort();
            policy.private_paths.dedup();
        } else {
            policy.private_paths.clear();
        }
        if let FilesystemPolicy::Restricted {
            read_only,
            read_write,
        } = &mut policy.filesystem
        {
            for (path, writable) in read_only
                .iter_mut()
                .map(|path| (path, false))
                .chain(read_write.iter_mut().map(|path| (path, true)))
            {
                let target = path.clone();
                *path = fs::canonicalize(&target)?;
                if policy.private_paths.iter().any(|private| private.starts_with(&*path) || path.starts_with(private)) {
                    return Err(invalid("filesystem grant includes execution control state"));
                }
                if *path != target {
                    aliases.push(ProcessPathAlias {
                        source: path.clone(),
                        target,
                        writable,
                        service: false,
                    });
                }
            }
            read_only.sort();
            read_only.dedup();
            read_write.sort();
            read_write.dedup();
        }
        Ok((policy, aliases))
    }

    pub(crate) fn apply(&self, request: &ExecutionRequest, backend: &BackendConfig) -> ExecutionRequest {
        if matches!(backend, BackendConfig::Ssh { .. }) {
            return request.clone();
        }
        fn cap<T: PartialOrd + Copy>(requested: Option<T>, maximum: Option<T>) -> Option<T> {
            match (requested, maximum) {
                (Some(value), Some(maximum)) if value < maximum => Some(value),
                (_, Some(maximum)) => Some(maximum),
                (value, None) => value,
            }
        }
        let mut request = request.clone();
        request.limits = ExecutionLimits {
            address_space_bytes: cap(
                request.limits.address_space_bytes,
                self.limits.address_space_bytes,
            ),
            cpu_time_seconds: cap(
                request.limits.cpu_time_seconds,
                self.limits.cpu_time_seconds,
            ),
            memory_bytes: cap(request.limits.memory_bytes, self.limits.memory_bytes),
            cpu_cores: cap(request.limits.cpu_cores, self.limits.cpu_cores),
            pids_limit: cap(request.limits.pids_limit, self.limits.pids_limit),
        };
        request
    }

    pub(crate) fn native_boundary(&self) -> bool {
        self.filesystem != FilesystemPolicy::Unrestricted || self.network != ProcessNetwork::Inherit
    }
}

impl LocalExecutor {
    pub fn policy(&self) -> &ExecutionPolicy {
        &self.options.policy
    }

    pub fn prepare_process(
        &self,
        command: &[String],
        cwd: &Path,
        env: &BTreeMap<String, String>,
    ) -> Result<Command> {
        let request = ExecutionRequest {
            command: command.to_vec(),
            ..Default::default()
        };
        let backend = self.selected_backend(&request)?;
        backend.validate_request(&self.policy().apply(&request, &backend), false)?;
        if !matches!(backend, BackendConfig::Local { .. }) {
            return Err(ExecutionError::Unsupported(
                "persistent process adapter for this execution backend",
            ));
        }
        self.workspace.prepare_process(command, cwd, env)
    }

    pub fn with_process_grants(
        &self,
        read_only: &[PathBuf],
        read_write: &[PathBuf],
    ) -> Result<Self> {
        let mut executor = self.clone();
        let mut grants = (*self.workspace.process_grants).clone();
        let mut aliases = (*self.workspace.process_aliases).clone();
        for (target, paths, writable) in [
            (&mut grants.read_only, read_only, false),
            (&mut grants.read_write, read_write, true),
        ] {
            for path in paths {
                let original = path.clone();
                let path = fs::canonicalize(&original)?;
                if self.policy().private_paths.iter().any(|private| private.starts_with(&path)) || self.state_root.starts_with(&path) {
                    return Err(invalid(
                        "internal process grant must not include the execution control directory",
                    ));
                }
                if path != original {
                    aliases.push(ProcessPathAlias {
                        source: path.clone(),
                        target: original,
                        writable,
                        service: true,
                    });
                }
                if !target.contains(&path) {
                    target.push(path);
                }
            }
        }
        executor.workspace.process_grants = Arc::new(grants);
        executor.workspace.process_aliases = Arc::new(aliases);
        Ok(executor)
    }
}

impl Workspace {
    pub(crate) fn has_process_boundary(&self) -> bool {
        self.process_policy.native_boundary()
            || (self.write_roots.is_some() && !self.process_grants.is_empty())
    }

    pub(crate) fn prepare_process(
        &self,
        command: &[String],
        cwd: &Path,
        env: &BTreeMap<String, String>,
    ) -> Result<Command> {
        if command.is_empty() || command[0].is_empty() {
            return Err(ExecutionError::EmptyCommand);
        }
        let mut environment = env.clone();
        let argv = self.scoped_argv_with_env(command, &mut environment, false)?;
        let mut process = Command::new(&argv[0]);
        process
            .args(&argv[1..])
            .current_dir(cwd)
            .env_clear()
            .envs(crate::process::base_environment(self.root()))
            .envs(environment);
        crate::backends::apply_limits(&mut process, &self.process_policy.limits)?;
        Ok(process)
    }
}
