//! The installed research interpreter is an execution environment, not only a
//! discovery file. Definitions stay in the existing versioned registry.
use super::{registry, EnvironmentConfig, EnvironmentConfigExt};
use crate::{
    backends::{invalid, transport},
    storage, LocalExecutor, PdfRendererConfig, Result,
};
use aros_protocol::{ExecutionEnvironmentRef, ExecutionRequest};
use serde_json::{json, Value};
use std::{fs, process::Command, time::Duration};

const ID: &str = "qiushi-python";
const PROBE: &str = "import json,sys,sysconfig,importlib.metadata as m;print(json.dumps({'prefix':sys.prefix,'python':sys.version,'implementation':sys.implementation.name,'abi':sysconfig.get_config_var('SOABI'),'platform':sysconfig.get_platform(),'packages':sorted((d.metadata['Name'],d.version) for d in m.distributions() if d.metadata['Name'])}))";

impl LocalExecutor {
    pub(crate) fn register_research_python(
        &self,
        config: &PdfRendererConfig,
    ) -> Result<ExecutionEnvironmentRef> {
        let output = transport::run_with_environment(
            Command::new(&config.python).args(["-I", "-B", "-X", "utf8", "-c", PROBE]),
            None,
            1024 * 1024,
            Duration::from_secs(15),
            crate::process::base_environment(self.workspace.root()),
        )?;
        if !output.success || output.truncated {
            return Err(invalid(
                "installed research Python could not describe its environment",
            ));
        }
        let mut base: Value = serde_json::from_slice(&output.stdout)?;
        let packages = base
            .as_object_mut()
            .ok_or_else(|| invalid("invalid research Python environment"))?
            .remove("packages")
            .unwrap_or_else(|| json!([]));
        let lock_bytes = serde_json::to_vec(&packages)?;
        let lock_digest = storage::sha256(&lock_bytes);
        let python_digest = storage::sha256(&fs::read(&config.python)?);
        let receipt = json!({"format_version": 1, "kind": "python-runtime", "base": base,
            "extension_python": config.python});
        let receipt_bytes = serde_json::to_vec(&receipt)?;
        let receipt_digest = storage::sha256(&receipt_bytes);
        let _dispatch = self.dispatch_lock()?;
        let entries = registry::list(&self.state_root)?;
        let mut next = 1;
        for entry in entries {
            let reference = entry.definition.reference()?;
            if reference.id != ID || entry.definition.backend_id() != "local" {
                continue;
            }
            if let Some(number) = reference.version.strip_prefix("installed-").and_then(|v| v.parse::<u64>().ok()) {
                next = next.max(number + 1);
            }
            let EnvironmentConfig::Python {
                receipt_sha256,
                python_sha256,
                lock_sha256,
                ..
            } = &entry.definition
            else {
                continue;
            };
            if entry.deployed
                && receipt_sha256 == &receipt_digest
                && python_sha256 == &python_digest
                && lock_sha256 == &lock_digest
            {
                return entry.definition.reference();
            }
        }
        let version = format!("installed-{next}");
        let materials = self.state_root.join("research-python").join(&version);
        fs::create_dir_all(&materials)?;
        let receipt_path = materials.join("environment.json");
        let lock_path = materials.join("packages.json");
        storage::atomic_write(&receipt_path, &receipt_bytes)?;
        storage::atomic_write(&lock_path, &lock_bytes)?;
        let definition = EnvironmentConfig::Python {
            image_id: None,
            id: ID.into(),
            version,
            backend_id: "local".into(),
            receipt_path: receipt_path.to_string_lossy().into_owned(),
            receipt_sha256: receipt_digest,
            python_sha256: python_digest,
            lock_path: lock_path.to_string_lossy().into_owned(),
            lock_sha256: lock_digest,
        };
        registry::save(&self.state_root, &definition, true, None)?;
        definition.reference()
    }

    pub(crate) fn default_python_environment(
        &self,
        request: &ExecutionRequest,
    ) -> Option<&ExecutionEnvironmentRef> {
        if request.environment_ref.is_some()
            || request
                .backend_id
                .as_deref()
                .is_some_and(|id| id != "local")
            || request.env.keys().any(|key| {
                ["PATH", "VIRTUAL_ENV", "PYTHONHOME", "PYTHONPATH", "PYTHONUSERBASE", "PYTHONNOUSERSITE"]
                    .iter()
                    .any(|name| {
                        if cfg!(windows) {
                            key.eq_ignore_ascii_case(name)
                        } else {
                            key.as_str() == *name
                        }
                    })
            })
        {
            return None;
        }
        let program = request.command.first()?;
        let selected = if cfg!(windows) {
            ["python", "python.exe", "python3", "python3.exe"]
                .iter()
                .any(|name| program.eq_ignore_ascii_case(name))
        } else {
            matches!(program.as_str(), "python" | "python3")
        };
        selected.then(|| self.research_environment.get()).flatten()
    }
}
