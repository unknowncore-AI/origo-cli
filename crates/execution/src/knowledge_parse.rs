use crate::{
    process::{open_lock, ExecutionIo, ReservedExecution},
    product_worker::{product_worker_module, project_input_paths},
    storage, BackendConfig, ExecutionError, LocalExecutor, PreparedExecution, Result,
};
use aros_protocol::{ExecutionRequest, ExecutionStatus};
use fs2::FileExt;
use serde_json::{json, Value};
use std::path::PathBuf;

impl LocalExecutor {
    pub fn prepare_knowledge_parse(
        &self,
        execution_id: String,
        source: PathBuf,
        parser: Value,
        limits: Value,
        text_state: Option<Value>,
    ) -> Result<PreparedExecution> {
        let seconds = limits["parse_timeout"]
            .as_f64()
            .filter(|value| value.is_finite() && *value > 0.0 && *value < u64::MAX as f64 / 1000.0)
            .ok_or_else(|| invalid("parse_timeout must be positive and finite"))?;
        let source = std::fs::canonicalize(source)?;
        let cache = self
            .state_root
            .join("knowledge-parsers")
            .join(storage::sha256(source.to_string_lossy().as_bytes()));
        std::fs::create_dir_all(&cache)?;
        let mut input = json!({"path":source,"parser":parser,"limits":limits,
            "text_state":text_state,"cache_dir":cache});
        let executor = self.with_process_grants(&[source], &[cache])?;
        let mut request = executor.product_worker_request(
            "aros_research.knowledge.parsing",
            ExecutionRequest {
                execution_id,
                cwd: ".".into(),
                timeout_ms: Some((seconds * 1000.0).ceil() as u64),
                ..Default::default()
            },
        )?;
        if let Some(paths) = executor.product_worker_paths(&request)? {
            project_input_paths(&paths, &mut input, &["/path", "/cache_dir"])?;
        }
        request.stdin = Some(serde_json::to_string(&input)?);
        let directory = executor.execution_dir(&request.execution_id)?;
        if directory.join("request.json").exists() {
            return executor.prepare_retained_parser(request, input);
        }
        executor.prepare_start(request)
    }

    fn prepare_retained_parser(
        &self,
        expected: ExecutionRequest,
        input: Value,
    ) -> Result<PreparedExecution> {
        let id = &expected.execution_id;
        let directory = self.execution_dir(id)?;
        let request = self.execution_request(id)?;
        let saved: Value = serde_json::from_str(
            request
                .stdin
                .as_deref()
                .ok_or_else(|| invalid("Parser input is missing"))?,
        )?;
        if request.run_id.is_some()
            || request.tool_call_id.is_some()
            || product_worker_module(&request) != Some("aros_research.knowledge.parsing")
            || self.execution_io(&directory)? != ExecutionIo::Pipes
            || ["path", "parser", "limits", "cache_dir"]
                .iter()
                .any(|key| saved[*key] != input[*key])
            || (!input["text_state"].is_null() && input["text_state"] != saved["text_state"])
        {
            return Err(ExecutionError::ExecutionConflict(id.clone()));
        }
        let claim = |lock: &std::fs::File| match FileExt::try_lock_exclusive(lock) {
            Ok(()) => Ok(true),
            Err(error) if crate::platform::lock_is_contended(&error) => Ok(false),
            Err(error) => Err(error),
        };
        let launch = open_lock(&directory.join("launch.lock"))?;
        let owner = open_lock(&directory.join("owner.lock"))?;
        let acquired = claim(&launch)? && claim(&owner)?;
        let mut receipt = self
            .receipt_snapshot(id)?
            .ok_or_else(|| ExecutionError::NotFound(id.clone()))?;
        let backend = self.stored_backend(&directory)?;
        if !matches!(
            receipt.status,
            ExecutionStatus::Queued | ExecutionStatus::Unknown | ExecutionStatus::Failed
        ) || receipt.pid.is_some()
            || receipt.started_at.is_some()
            || receipt.backend_execution_id.is_some()
            || directory.join("resource-launch.json").try_exists()?
            || directory.join("terminal-meta.json").try_exists()?
            || directory.join("cancel").try_exists()?
            || crate::job_control::pause_requested(&directory)?
            || (matches!(backend, BackendConfig::Local { .. })
                && self.local_resources.get().is_none())
        {
            return Ok(PreparedExecution::existing(receipt));
        }
        if !acquired {
            return match receipt.status {
                ExecutionStatus::Queued => Ok(PreparedExecution::existing(receipt)),
                _ => Err(ExecutionError::ParserBusy(id.clone())),
            };
        }
        #[cfg(target_os = "linux")]
        let supervisor = self.installed_supervisor_program()?.map(|program| {
            let runtime_root = crate::background::runtime_root(&program)?;
            let runtime = runtime_root.as_deref().map(crate::lease_runtime).transpose()?;
            Ok::<_, ExecutionError>((program, runtime_root, runtime))
        }).transpose()?;
        match std::fs::remove_file(directory.join("supervisor-ready.json")) {
            Ok(()) => (),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            Err(error) => return Err(error.into()),
        }
        self.release_unstarted_allocation(&directory)?;
        receipt.status = ExecutionStatus::Queued;
        receipt.error = None;
        receipt.completed_at = None;
        receipt.resources = None;
        storage::write_json(&directory.join("receipt.json"), &receipt)?;
        let cwd = self.execution_directory_path(&backend, &request.cwd)?;
        let reserved = ReservedExecution {
            directory: directory.clone(),
            cwd,
            owner,
            receipt: receipt.clone(),
        };
        let executor = self.clone();
        #[cfg(target_os = "linux")]
        if let Some((program, runtime_root, runtime)) = supervisor {
            return Ok(PreparedExecution::new(directory, receipt, move || {
                let _runtime = runtime;
                executor.launch_detached(request, reserved, program, runtime_root, Some(launch))
            }));
        }
        Ok(PreparedExecution::new(directory, receipt, move || {
            let result = executor.launch_pipes(request, reserved);
            drop(launch);
            result
        }))
    }
}

fn invalid(message: &str) -> ExecutionError {
    std::io::Error::new(std::io::ErrorKind::InvalidInput, message).into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backends::container_paths::ContainerPaths;

    #[test]
    fn parser_resume_preserves_native_launch_witnesses_and_pause() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("material.txt");
        std::fs::write(&source, "retained material").unwrap();
        let executor =
            LocalExecutor::open(temp.path().join("workspace"), temp.path().join("state")).unwrap();
        executor
            .bind_product_python(crate::ProductPythonConfig {
                python: std::env::current_exe().unwrap(),
                python_paths: Vec::new(),
            })
            .unwrap();
        let pool = std::sync::Arc::new(
            crate::LocalResourcePool::open(
                temp.path().join("pool"),
                crate::LocalResourcePoolConfig {
                    cpu_millis: Some(1000),
                    memory_bytes: Some(1024 * 1024 * 1024),
                    max_processes: 1,
                    ..Default::default()
                },
            )
            .unwrap(),
        );
        executor.bind_local_resources(pool, "test-user").unwrap();
        for witness in ["pid", "started", "native", "launch", "pause", "unstarted"] {
            let prepare = || {
                executor.prepare_knowledge_parse(
                    witness.into(),
                    source.clone(),
                    json!({"format":"text","fingerprint":"fixed"}),
                    json!({"parse_timeout":30}),
                    None,
                )
            };
            drop(prepare().unwrap());
            let directory = executor.execution_dir(witness).unwrap();
            let mut receipt = executor.receipt_snapshot(witness).unwrap().unwrap();
            receipt.status = ExecutionStatus::Unknown;
            receipt.completed_at = None;
            match witness {
                "pid" => receipt.pid = Some(std::process::id()),
                "started" => receipt.started_at = Some(crate::process::now()),
                "native" => receipt.backend_execution_id = Some("retained-native".into()),
                "launch" => storage::write_json(
                    &directory.join("resource-launch.json"),
                    &json!({"phase":"starting","pid":null}),
                )
                .unwrap(),
                "pause" => storage::write_json(
                    &directory.join("job-control.json"),
                    &json!({"sequence":1,"action":"pause"}),
                )
                .unwrap(),
                "unstarted" => (),
                _ => unreachable!(),
            }
            storage::write_json(&directory.join("receipt.json"), &receipt).unwrap();
            let before = std::fs::read(directory.join("receipt.json")).unwrap();
            for name in ["launch.lock", "owner.lock"] {
                let held = open_lock(&directory.join(name)).unwrap();
                FileExt::lock_exclusive(&held).unwrap();
                let result = prepare();
                FileExt::unlock(&held).unwrap();
                if witness == "unstarted" {
                    assert!(matches!(result, Err(ExecutionError::ParserBusy(id)) if id == witness));
                } else {
                    assert_eq!(result.unwrap().launch().unwrap(), receipt, "{witness}");
                }
                assert_eq!(std::fs::read(directory.join("receipt.json")).unwrap(), before);
            }
            let prepared = prepare().unwrap();
            if witness == "unstarted" {
                assert!(prepared.is_new());
                continue;
            }
            assert!(!prepared.is_new(), "{witness}");
            assert_eq!(prepared.launch().unwrap(), receipt, "{witness}");
            assert_eq!(
                std::fs::read(directory.join("receipt.json")).unwrap(),
                before,
                "{witness}"
            );
        }
    }

    #[test]
    fn container_parse_paths_preserve_original_parser_and_checkpoint() {
        let mut paths = ContainerPaths::from_root(r"\\?\C:\Research").unwrap();
        paths.register(r"\\?\D:\Universe\objects").unwrap();
        paths.register(r"\\?\D:\State\knowledge-parsers").unwrap();
        let mut input = json!({"path":r"\\?\D:\Universe\objects\source.bin",
            "cache_dir":r"\\?\D:\State\knowledge-parsers\source",
            "parser":{"filename":r"C:\Research\paper.txt","source_sha256":"source-id"},
            "text_state":{"cursor":{"unit":1,"character":10},"offset":27},
            "limits":{"parse_timeout":30}});
        let original = input.clone();
        project_input_paths(&paths, &mut input, &["/path", "/cache_dir"]).unwrap();
        assert_eq!(input["path"], "/host/d/Universe/objects/source.bin");
        assert_eq!(input["cache_dir"], "/host/d/State/knowledge-parsers/source");
        for field in ["parser", "text_state", "limits"] {
            assert_eq!(input[field], original[field]);
        }
    }
}
