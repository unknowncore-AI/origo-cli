use crate::{
    environment_prepare::workspace_path,
    error::{blocking, execution_blocking, ApiError},
    request_json::RequestJson,
    Host,
};
use aros_execution::{ExecutionError, LocalExecutor};
use aros_protocol::{ExecutionReceipt, ExecutionRequest};
use axum::{extract::State, Json};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::path::PathBuf;

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub(crate) enum SourceExecutionRequest {
    Run {
        run_id: String,
        tool_call_id: String,
    },
    User {
        arguments: serde_json::Value,
        command_id: Option<String>,
    },
}

pub(crate) async fn prepare(
    State(host): State<Host>,
    RequestJson(request): RequestJson<SourceExecutionRequest>,
) -> Result<Json<ExecutionReceipt>, ApiError> {
    let prepared = blocking(move || Ok(prepare_source(&host, request))).await??;
    execution_blocking(move || prepared.launch())
        .await
        .map(Json)
}

fn prepare_source(
    host: &Host,
    request: SourceExecutionRequest,
) -> Result<aros_execution::PreparedExecution, ApiError> {
    let (run_id, tool_call_id) = match request {
        SourceExecutionRequest::Run {
            run_id,
            tool_call_id,
        } => (run_id, tool_call_id),
        SourceExecutionRequest::User {
            arguments,
            command_id,
        } => return prepare_user_source(host, arguments, command_id),
    };
    let (scope, _) = host.harness.run_identity(&run_id)?;
    host.validate_user(&scope.user_id)?;
    let record = host.harness.read_tool_call(&run_id, &tool_call_id)?;
    let action = record
        .call
        .arguments
        .get("action")
        .and_then(|value| value.as_str());
    if record.call.name != "extensions"
        || !matches!(
            action,
            Some("source_search" | "source_inspect" | "source_install")
        )
    {
        return Err(ApiError::invalid(
            "The saved tool call is not an extension source operation",
        ));
    }
    let cache_query = matches!(action, Some("source_search" | "source_inspect"));
    let executor = if cache_query {
        let root = registry_root(&host.executor)?;
        host.executor.with_process_grants(&[], &[root])?
    } else {
        host.executor.as_ref().clone()
    };
    let command_id = format!("{run_id}:{tool_call_id}");
    let execution_id = format!(
        "extension-source-{:x}",
        Sha256::digest(command_id.as_bytes())
    );
    let execution = match host.executor.execution_request(&execution_id) {
        Ok(execution) => {
            if execution.run_id.as_deref() != Some(run_id.as_str())
                || execution.tool_call_id.as_deref() != Some(tool_call_id.as_str())
            {
                return Err(ExecutionError::ExecutionConflict(execution_id).into());
            }
            execution
        }
        Err(ExecutionError::NotFound(_)) => {
            if record.status != "external" {
                return Err(ApiError::invalid(
                    "The extension tool call has no pending operation",
                ));
            }
            let body = json!({
                "workspace": host.executor.workspace().root(), "arguments": record.call.arguments,
                "command_id": command_id,
            });
            let mut execution = source_execution(host, &executor, execution_id, &body)?;
            execution.run_id = Some(run_id);
            execution.tool_call_id = Some(tool_call_id);
            execution
        }
        Err(error) => return Err(error.into()),
    };
    host.harness
        .prepare_owned_execution_using(&executor, execution, None)
        .map_err(Into::into)
}

fn prepare_user_source(
    host: &Host,
    arguments: serde_json::Value,
    command_id: Option<String>,
) -> Result<aros_execution::PreparedExecution, ApiError> {
    if !matches!(
        arguments.get("action").and_then(serde_json::Value::as_str),
        Some("source_search" | "source_inspect" | "source_install")
    ) {
        return Err(ApiError::invalid(
            "Expected an extension source search, inspection or installation",
        ));
    }
    let root = host.executor.workspace().root();
    let body = json!({"workspace": root, "arguments": arguments, "command_id": command_id});
    let identity = match &command_id {
        Some(id) => id.clone(),
        None => {
            let mut random = [0u8; 16];
            getrandom::fill(&mut random).map_err(|_| {
                ApiError::invalid("Could not create an extension operation identity")
            })?;
            format!("{:x}", Sha256::digest(random))
        }
    };
    let id = format!(
        "extension-source-{:x}",
        Sha256::digest(serde_json::to_vec(&json!([root, identity])).map_err(ExecutionError::from)?)
    );
    let execution = match host.executor.execution_request(&id) {
        Ok(execution) => {
            let saved = execution
                .stdin
                .as_deref()
                .and_then(|body| serde_json::from_str::<serde_json::Value>(body).ok());
            if execution.run_id.is_some()
                || execution.tool_call_id.is_some()
                || saved.as_ref().map(source_request) != Some(&body)
            {
                return Err(ExecutionError::ExecutionConflict(id).into());
            }
            execution
        }
        Err(ExecutionError::NotFound(_)) => source_execution(host, &host.executor, id, &body)?,
        Err(error) => return Err(error.into()),
    };
    host.harness
        .prepare_owned_execution(execution, None)
        .map_err(Into::into)
}

fn source_request(body: &serde_json::Value) -> &serde_json::Value {
    body.get("request").unwrap_or(body)
}

fn source_execution(
    host: &Host,
    executor: &LocalExecutor,
    id: String,
    body: &serde_json::Value,
) -> Result<ExecutionRequest, ApiError> {
    let preparer = host.environment_preparer.as_ref().ok_or_else(|| {
        ApiError::from(ExecutionError::Unsupported(
            "extension preparation requires a declared product Python runtime",
        ))
    })?;
    let mut execution =
        preparer.product_execution("aros_research.extension_execution", id, body)?;
    let workspace = executor.product_worker_path(&execution, executor.workspace().root())?;
    if workspace != executor.workspace().root() {
        execution.stdin = Some(
            serde_json::to_string(&json!({"request": body, "workspace": workspace}))
                .map_err(ExecutionError::from)?,
        );
    }
    Ok(execution)
}

fn registry_root(executor: &LocalExecutor) -> Result<PathBuf, ApiError> {
    let root = executor.workspace().root();
    let current = workspace_path(root, "System/state/extensions")?;
    if current != root.join("System/state/extensions") {
        return Err(ApiError::invalid(
            "Extension storage must retain its workspace directory",
        ));
    }
    let legacy = root.join("Extensions");
    if let Ok(metadata) = legacy.symlink_metadata() {
        let resolved = workspace_path(root, "Extensions")?;
        if resolved != current {
            if !metadata.is_dir() || metadata.is_symlink() {
                return Err(ApiError::invalid(
                    "Extension storage requires a real directory",
                ));
            }
            if current.join("extensions.sqlite3").is_file() {
                return Err(ApiError::invalid(
                    "Two extension registries exist in this workspace",
                ));
            }
            return Ok(resolved);
        }
    }
    std::fs::create_dir_all(&current).map_err(ExecutionError::from)?;
    Ok(current)
}

#[cfg(test)]
mod tests {
    use super::*;
    use aros_harness::Harness;
    use std::sync::Arc;

    #[test]
    fn saved_source_requests_replay_without_rebinding_the_worker() {
        let temporary = tempfile::tempdir().unwrap();
        let executor = Arc::new(
            LocalExecutor::open(
                temporary.path().join("workspace"),
                temporary.path().join("execution"),
            )
            .unwrap(),
        );
        let host = Host::new(
            Harness::open(temporary.path().join("harness.sqlite"), executor.clone()).unwrap(),
            executor.clone(),
        );
        let arguments = json!({"action": "source_search", "source_id": "bundled"});
        for command_id in ["original-body", "projected-workspace"] {
            let body = json!({"workspace": executor.workspace().root(),
                "arguments": arguments, "command_id": command_id});
            let payload = if command_id == "original-body" {
                body
            } else {
                json!({"request": body, "workspace": "/workspace"})
            };
            let id = format!(
                "extension-source-{:x}",
                Sha256::digest(
                    serde_json::to_vec(&json!([executor.workspace().root(), command_id])).unwrap()
                )
            );
            let execution = ExecutionRequest {
                execution_id: id.clone(),
                command: vec![std::env::current_exe()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()],
                stdin: Some(serde_json::to_string(&payload).unwrap()),
                ..Default::default()
            };
            let prepared = executor.prepare_start(execution.clone()).unwrap();
            assert!(prepared.is_new());
            for _ in 0..2 {
                let replay = prepare_user_source(&host, arguments.clone(), Some(command_id.into()))
                    .unwrap_or_else(|error| panic!("{}", error.1.message));
                assert!(!replay.is_new());
                assert_eq!(executor.execution_request(&id).unwrap(), execution);
            }
            let conflict = prepare_user_source(
                &host,
                json!({"action": "source_search", "source_id": "installed"}),
                Some(command_id.into()),
            );
            assert!(matches!(
                conflict,
                Err(ApiError(axum::http::StatusCode::CONFLICT, _))
            ));
        }
    }

    #[test]
    fn request_keeps_run_and_user_ownership_distinct() {
        for value in [
            json!({"run_id":"run","tool_call_id":"call"}),
            json!({"arguments":{"action":"source_search"},"command_id":"query"}),
        ] {
            assert!(serde_json::from_value::<SourceExecutionRequest>(value).is_ok());
        }
        for value in [
            json!({"run_id":"run","tool_call_id":"call","arguments":{}}),
            json!({"run_id":"run","arguments":{}}),
            json!({"arguments":{},"backend_id":"local"}),
        ] {
            assert!(serde_json::from_value::<SourceExecutionRequest>(value).is_err());
        }
    }
}
