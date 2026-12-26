use crate::{
    backends::{container_paths::ContainerPaths, invalid},
    BackendConfig, ExecutionError, ExecutionPolicy, FilesystemPolicy, LocalExecutor,
    ProcessNetwork, Result, Workspace,
};
use aros_protocol::{ExecutionRequest, ExternalAccess};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    fs::File,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::{Arc, OnceLock},
};

const BOOTSTRAP: &str = "import json,runpy,sys;sys.path[:0]=json.loads(sys.argv[1]);sys.argv=sys.argv[2:];runpy.run_module(sys.argv[0],run_name='__main__',alter_sys=True)";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProductPythonConfig {
    pub python: PathBuf,
    #[serde(default)]
    pub python_paths: Vec<PathBuf>,
}

#[derive(Debug, Default)]
pub(crate) struct ProductPythonBinding {
    value: OnceLock<(ProductPythonConfig, Vec<File>)>,
}

impl ProductPythonBinding {
    pub(crate) fn get(&self) -> Option<&ProductPythonConfig> {
        self.value.get().map(|(config, _)| config)
    }

    fn bind(&self, config: ProductPythonConfig) -> Result<()> {
        if self.value.get().is_none() {
            let mut roots = BTreeSet::new();
            for path in std::iter::once(&config.python).chain(&config.python_paths) {
                if let Some(root) = std::path::absolute(path)?
                    .ancestors()
                    .find(|root| root.join("bin/origo").is_file())
                {
                    roots.insert(std::fs::canonicalize(root)?);
                }
            }
            let leases = roots.iter().map(|root| crate::lease_runtime(root))
                .collect::<std::io::Result<Vec<_>>>()?;
            let _ = self.value.set((config.clone(), leases));
        }
        if self.get() != Some(&config) {
            return Err(ExecutionError::FileOperationConflict(
                "product Python is already bound for this executor".into(),
            ));
        }
        Ok(())
    }
}

#[cfg(windows)]
#[derive(Deserialize)]
struct WorkspaceMigration {
    directory_aliases: Vec<DirectoryAlias>,
}

#[cfg(windows)]
#[derive(Deserialize)]
struct DirectoryAlias {
    from: String,
    to: String,
}

// Access selection and extension migration must agree on what the machine can run.
pub(crate) fn migration_network(access: ExternalAccess) -> ProcessNetwork {
    if cfg!(target_os = "linux") && access != ExternalAccess::ReadWrite {
        ProcessNetwork::Isolated
    } else {
        ProcessNetwork::Inherit
    }
}

impl ProductPythonConfig {
    pub fn from_environment() -> Option<Self> {
        env::var_os("AROS_RESEARCH_PYTHON").map(|python| Self {
            python: python.into(),
            python_paths: env::var_os("AROS_RESEARCH_PYTHONPATH")
                .map(|paths| {
                    env::split_paths(&paths)
                        .filter(|path| !path.as_os_str().is_empty())
                        .collect()
                })
                .unwrap_or_default(),
        })
    }

    pub fn module_command(&self, module: &str) -> Result<Command> {
        let paths = self
            .python_paths
            .iter()
            .map(std::fs::canonicalize)
            .collect::<std::io::Result<Vec<_>>>()?;
        let mut command = self.python_command()?;
        command.args(module_arguments(module, &paths)?);
        Ok(command)
    }

    pub fn software_read_roots(&self) -> Result<Vec<PathBuf>> {
        let mut command = self.python_command()?;
        command.args([
            "-I",
            "-B",
            "-c",
            "import json,os,sys;print(json.dumps([sys.prefix,sys.base_prefix,sys.exec_prefix,sys.base_exec_prefix,os.path.dirname(getattr(sys,'_base_executable',sys.executable))]))",
        ]);
        let output = command.output()?;
        if !output.status.success() {
            return Err(invalid(format!(
                "The selected Python could not identify its software directories ({}): {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        let mut roots: Vec<PathBuf> = serde_json::from_slice(&output.stdout)?;
        roots.extend(
            self.python_paths
                .iter()
                .map(std::fs::canonicalize)
                .collect::<std::io::Result<Vec<_>>>()?,
        );
        roots.sort();
        roots.dedup();
        Ok(roots)
    }

    pub fn migrate_workspace(&self, root: &Path, access: ExternalAccess) -> Result<Output> {
        let root = std::fs::canonicalize(root)?;
        let mut command = self.module_command("aros_extensions")?;
        command
            .args(["migrate-workspace", "--workspace"])
            .arg(&root);
        if access == ExternalAccess::ReadWrite {
            return Ok(command.output()?);
        }
        #[cfg(windows)]
        command.arg("--defer-aliases");
        let mut workspace = Workspace::open(&root)?;
        let mut read_only = Vec::new();
        let mut aliases = Vec::new();
        for target in self.software_read_roots()? {
            let source = std::fs::canonicalize(&target)?;
            if source != target {
                aliases.push(crate::policy::ProcessPathAlias {
                    source: source.clone(),
                    target,
                    writable: false,
                    service: true,
                });
            }
            read_only.push(source);
        }
        read_only.sort();
        read_only.dedup();
        workspace.process_policy = Arc::new(ExecutionPolicy {
            filesystem: FilesystemPolicy::Restricted {
                read_only,
                read_write: Vec::new(),
            },
            network: migration_network(access),
            ..Default::default()
        });
        workspace.process_aliases = Arc::new(aliases);
        let arguments = std::iter::once(command.get_program())
            .chain(command.get_args())
            .map(|value| {
                value
                    .to_str()
                    .map(str::to_owned)
                    .ok_or_else(|| invalid("workspace migration arguments must be UTF-8"))
            })
            .collect::<Result<Vec<_>>>()?;
        let mut process =
            workspace.prepare_process(&arguments, workspace.root(), &BTreeMap::new())?;
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            process.creation_flags(0x08000000);
        }
        let output = process.output()?;
        #[cfg(windows)]
        if output.status.success() {
            let migration: WorkspaceMigration = serde_json::from_slice(&output.stdout)?;
            if !migration.directory_aliases.is_empty() {
                for alias in migration.directory_aliases {
                    let source = workspace.bind_entry(&alias.from, false)?;
                    let target = workspace.bind_entry(&alias.to, false)?;
                    source.ensure_directory_alias_to(&target)?;
                }
                let output = process.output()?;
                if output.status.success() {
                    let migration: WorkspaceMigration = serde_json::from_slice(&output.stdout)?;
                    if !migration.directory_aliases.is_empty() {
                        return Err(ExecutionError::FileOperationConflict(
                            "workspace migration changed while creating compatibility paths".into(),
                        ));
                    }
                }
                return Ok(output);
            }
        }
        Ok(output)
    }

    fn python_command(&self) -> Result<Command> {
        let cwd = env::current_dir()?;
        let python = crate::environments::resolve_program(
            self.python
                .to_str()
                .ok_or_else(|| invalid("product Python path must be UTF-8"))?,
            &cwd,
            &env::var_os("PATH").unwrap_or_default(),
        )?;
        let mut command = Command::new(&python);
        command
            .current_dir(
                python
                    .parent()
                    .ok_or_else(|| invalid("product Python has no directory"))?,
            )
            .env_clear();
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            for name in ["SystemRoot", "WINDIR"] {
                if let Some(value) = env::var_os(name) {
                    command.env(name, value);
                }
            }
            command.creation_flags(0x08000000);
        }
        Ok(command)
    }
}

fn module_arguments(module: &str, paths: &[PathBuf]) -> Result<Vec<String>> {
    Ok(vec![
        "-I".into(),
        "-B".into(),
        "-u".into(),
        "-X".into(),
        "utf8".into(),
        "-c".into(),
        BOOTSTRAP.into(),
        serde_json::to_string(paths)?,
        module.into(),
    ])
}

pub fn product_worker_module(request: &ExecutionRequest) -> Option<&str> {
    (request.command.get(7).map(String::as_str) == Some(BOOTSTRAP))
        .then(|| request.command.get(9).map(String::as_str))
        .flatten()
}

impl LocalExecutor {
    pub fn product_worker_path(&self, request: &ExecutionRequest, path: &Path) -> Result<PathBuf> {
        self.execution_path(request, path)
    }

    pub fn execution_path(&self, request: &ExecutionRequest, path: &Path) -> Result<PathBuf> {
        match self.product_worker_paths(request)? {
            Some(paths) => Ok(paths.mount_target(path)?.into()),
            None => Ok(path.into()),
        }
    }

    pub fn product_worker_host_path(
        &self,
        request: &ExecutionRequest,
        path: &str,
    ) -> Result<PathBuf> {
        self.execution_host_path(request, path)
    }

    pub fn execution_host_path(
        &self,
        request: &ExecutionRequest,
        path: &str,
    ) -> Result<PathBuf> {
        Ok(self
            .product_worker_paths(request)?
            .and_then(|paths| paths.restore(path))
            .unwrap_or_else(|| path.into())
            .into())
    }

    pub(crate) fn execution_directory_path(
        &self,
        backend: &BackendConfig,
        path: &str,
    ) -> Result<PathBuf> {
        if matches!(backend, BackendConfig::Ssh { .. }) {
            return Ok(path.into());
        }
        let restored = if matches!(backend, BackendConfig::Container { .. }) {
            ContainerPaths::new(self.workspace())?
                .restore(path)
                .map(PathBuf::from)
        } else {
            None
        };
        let path = restored.as_deref().unwrap_or_else(|| Path::new(path));
        let relative = if matches!(backend, BackendConfig::Container { .. }) {
            path.strip_prefix(self.workspace().root()).unwrap_or(path)
        } else {
            path
        };
        self.workspace().resolve_existing(
            relative
                .to_str()
                .ok_or_else(|| invalid("execution path must be UTF-8"))?,
        )
    }

    pub(crate) fn product_worker_paths(
        &self,
        request: &ExecutionRequest,
    ) -> Result<Option<ContainerPaths>> {
        matches!(
            self.selected_backend(request)?,
            BackendConfig::Container { .. }
        )
        .then(|| ContainerPaths::new(self.workspace()))
        .transpose()
    }

    pub fn bind_product_python(&self, config: ProductPythonConfig) -> Result<()> {
        if config.python.as_os_str().is_empty() {
            return Err(invalid(
                "product worker requires a selected Python interpreter",
            ));
        }
        self.pdf_renderer.bind(config)
    }

    pub fn product_python(&self, request: &ExecutionRequest) -> Result<ProductPythonConfig> {
        let backend = self.configured_backend(request)?;
        if let Some(config) = self.options.product_python.get(backend.id()) {
            return Ok(config.clone());
        }
        if matches!(backend, BackendConfig::Local { .. }) {
            if let Some(config) = self.pdf_renderer.get() {
                return Ok(config.clone());
            }
        }
        Err(ExecutionError::Unsupported(
            "the selected execution backend has no declared product Python runtime",
        ))
    }

    pub fn product_worker_request(
        &self,
        module: &str,
        mut request: ExecutionRequest,
    ) -> Result<ExecutionRequest> {
        let backend = self.configured_backend(&request)?;
        let config = self.product_python(&request)?;
        request.command = vec![config
            .python
            .to_str()
            .ok_or_else(|| invalid("product Python path must be UTF-8"))?
            .into()];
        request
            .command
            .extend(module_arguments(module, &config.python_paths)?);
        request.backend_id = Some(backend.id().into());
        Ok(request)
    }
}

pub(crate) fn project_input_paths(
    paths: &ContainerPaths,
    input: &mut serde_json::Value,
    fields: &[&str],
) -> Result<()> {
    for field in fields {
        if let Some(value) = input.pointer_mut(field).filter(|value| !value.is_null()) {
            let path = value
                .as_str()
                .ok_or_else(|| invalid("worker path must be a string"))?;
            *value = paths.mount_target(Path::new(path))?.into();
        }
    }
    Ok(())
}
