use crate::{
    environment_prepare::workspace_path,
    error::{blocking, execution_blocking, ApiError},
    request_json::RequestJson,
    Host,
};
use aros_execution::{product_worker_module, BackendConfig, ExecutionError};
use aros_protocol::{EnvironmentConfig, ExecutionReceipt, ExecutionRequest, OutputStream};
use axum::{
    extract::{Query, State},
    routing::get,
    Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{path::Path, time::Duration};

const WORKER: &str = "aros_research.seedenv_worker";
const PREFIX: &str = "seedenv-prepare-";

pub(crate) fn routes() -> Router<Host> {
    Router::new().route("/v1/seedenv/executions", get(get_result).post(start))
}

#[derive(Deserialize)]
struct ResultQuery {
    execution_id: Option<String>,
}

async fn get_result(
    State(host): State<Host>,
    Query(query): Query<ResultQuery>,
) -> Result<Json<Value>, ApiError> {
    execution_blocking(move || match query.execution_id {
        Some(id) => result(&host, &id),
        None => Ok(
            json!({"latest_execution_id": host.executor.execution_ids_with_prefix(PREFIX, Some(1))?
            .into_iter().find(|id| host.executor.execution_request(id).ok()
                .is_some_and(|request| product_worker_module(&request) == Some(WORKER)))}),
        ),
    })
    .await
    .map(Json)
}

#[derive(Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct Preparation {
    action: String,
    selections: Vec<String>,
    command_id: String,
    package: String,
    package_revision: String,
    home: String,
    #[serde(default)]
    options: Options,
}

#[derive(Default, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct Options {
    #[serde(default)]
    offline: bool,
    #[serde(default)]
    find_links: Vec<String>,
}

async fn start(
    State(host): State<Host>,
    RequestJson(request): RequestJson<Preparation>,
) -> Result<Json<ExecutionReceipt>, ApiError> {
    let owner = host.clone();
    let prepared = blocking(move || Ok(prepare(&owner, request))).await??;
    let receipt = execution_blocking(move || prepared.launch()).await?;
    if receipt.execution_id.starts_with(PREFIX) {
        observe(&host, receipt.execution_id.clone());
    }
    Ok(Json(receipt))
}

fn prepare(
    host: &Host,
    request: Preparation,
) -> Result<aros_execution::PreparedExecution, ApiError> {
    if !matches!(request.action.as_str(), "plan" | "prepare")
        || request.selections.is_empty()
        || request.selections.len() > 512
        || request.selections.iter().any(|name| name.is_empty())
        || request.command_id.trim().is_empty()
    {
        return Err(ApiError::invalid(
            "Choose SeedEnv modules and provide an operation identity",
        ));
    }
    let id = format!(
        "seedenv-{}-{:x}",
        request.action,
        Sha256::digest(request.command_id.as_bytes())
    );
    let original = serde_json::to_value(&request).map_err(ExecutionError::from)?;
    let execution = match host.executor.execution_request(&id) {
        Ok(saved) => {
            let body: Value = serde_json::from_str(saved.stdin.as_deref().unwrap_or("null"))
                .map_err(ExecutionError::from)?;
            if product_worker_module(&saved) != Some(WORKER)
                || ["action", "selections", "command_id", "options"]
                    .iter()
                    .any(|key| body["request"][*key] != original[*key])
            {
                return Err(ExecutionError::ExecutionConflict(id).into());
            }
            saved
        }
        Err(ExecutionError::NotFound(_)) => {
            let preparer = host.environment_preparer.as_ref().ok_or_else(|| {
                ApiError::invalid("SeedEnv needs a declared product Python runtime")
            })?;
            let mut execution = preparer.product_execution(WORKER, id.clone(), &original)?;
            let root = host.executor.workspace().root();
            let package = workspace_path(root, &request.package)?;
            let home = workspace_path(root, &request.home)?;
            if !package.join("seedenv/data/catalog.json").is_file()
                || home == root
                || home.starts_with(&package)
                || package.starts_with(&home)
            {
                return Err(ApiError::invalid("SeedEnv requires an installed package and separate persistent software directory"));
            }
            let backend = host.executor.selected_backend(&execution)?;
            let image_id = match &backend {
                BackendConfig::Container { image, .. } => {
                    if !image.starts_with("sha256:") {
                        return Err(ApiError::invalid("Select an installed immutable container image before preparing software"));
                    }
                    Some(image.clone())
                }
                _ => None,
            };
            let mut body = json!({"request": original, "execution_id": id,
                "workspace": host.executor.product_worker_path(&execution, root)?,
                "package": host.executor.product_worker_path(&execution, &package)?,
                "package_revision": request.package_revision,
                "home": host.executor.product_worker_path(&execution, &home)?,
                "backend_id": backend.id(), "image_id": image_id,
                "existing": existing(host, &execution, backend.id())?});
            let mut options =
                serde_json::to_value(request.options).map_err(ExecutionError::from)?;
            if let Some(links) = options["find_links"].as_array_mut() {
                for link in links {
                    if let Some(path) = link.as_str().filter(|path| Path::new(path).is_absolute()) {
                        *link = host
                            .executor
                            .product_worker_path(&execution, Path::new(path))?
                            .to_string_lossy()
                            .into_owned()
                            .into();
                    }
                }
            }
            body["options"] = options;
            execution.stdin = Some(serde_json::to_string(&body).map_err(ExecutionError::from)?);
            execution
        }
        Err(error) => return Err(error.into()),
    };
    host.harness
        .prepare_owned_execution(execution, None)
        .map_err(Into::into)
}

fn existing(
    host: &Host,
    request: &ExecutionRequest,
    backend: &str,
) -> aros_execution::Result<Vec<Value>> {
    let mut entries = Vec::new();
    let project = |path: &str| -> aros_execution::Result<String> {
        let native = host.executor.product_worker_host_path(request, path)?;
        Ok(host
            .executor
            .product_worker_path(request, &native)?
            .to_string_lossy()
            .into_owned())
    };
    for entry in host.executor.execution_environments()? {
        if !entry.enabled || !entry.available || entry.backend_id != backend {
            continue;
        }
        let Some(binding) = &entry.binding else {
            continue;
        };
        if let Some(python) = &binding.python {
            entries.push(json!({"reference": entry.reference, "command": [project(python)?]}));
        } else if let EnvironmentConfig::Toolchain {
            root,
            manifest_path,
            ..
        } = host.executor.environment_definition(&entry.reference)?
        {
            let path = host
                .executor
                .product_worker_host_path(request, &manifest_path)?;
            let manifest: Value = serde_json::from_slice(&std::fs::read(path)?)?;
            let worker_root = project(&root)?;
            let mut commands = serde_json::Map::new();
            let mut environment = serde_json::Map::new();
            if let Some(programs) = manifest["executables"].as_object() {
                for (name, program) in programs {
                    if let Some(relative) = program["path"].as_str() {
                        commands.insert(
                            name.clone(),
                            Path::new(&worker_root)
                                .join(relative)
                                .to_string_lossy()
                                .into_owned()
                                .into(),
                        );
                    }
                }
            }
            if let Some(values) = manifest["base_environment"].as_object() {
                for (name, relative) in values {
                    if let Some(relative) = relative.as_str() {
                        environment.insert(
                            name.clone(),
                            Path::new(&worker_root)
                                .join(relative)
                                .to_string_lossy()
                                .into_owned()
                                .into(),
                        );
                    }
                }
            }
            entries.push(json!({"reference": entry.reference, "commands": commands, "environment": environment}));
        }
    }
    entries.extend(host.executor.published_software_commands(request)?);
    Ok(entries)
}

fn result(host: &Host, id: &str) -> aros_execution::Result<Value> {
    let request = host.executor.execution_request(id)?;
    if product_worker_module(&request) != Some(WORKER) {
        return Err(ExecutionError::NotFound(id.into()));
    }
    let receipt = host
        .executor
        .receipt_observed(id)?
        .ok_or_else(|| ExecutionError::NotFound(id.into()))?;
    let mut view = json!({"receipt": receipt});
    if !receipt.status.is_terminal() || !matches!(receipt.exit_code, Some(0 | 2)) {
        return Ok(view);
    }
    if let Some(saved) = host.executor.environment_preparation_result(id)? {
        view.as_object_mut()
            .unwrap()
            .extend(saved.as_object().cloned().unwrap_or_default());
        return Ok(view);
    }
    let mut bytes = Vec::new();
    loop {
        let chunk =
            host.executor
                .read_output(id, OutputStream::Stdout, bytes.len() as u64, 1024 * 1024)?;
        bytes.extend(chunk.data);
        if bytes.len() > 8 * 1024 * 1024 {
            return Err(std::io::Error::other("SeedEnv result exceeds the supported size").into());
        }
        if chunk.next_offset >= chunk.total_bytes {
            break;
        }
    }
    let output: Value = serde_json::from_slice(&bytes)?;
    view["result"] = output["result"].clone();
    if id.starts_with(PREFIX) {
        let mut environments = Vec::new();
        let mut errors: Vec<String> = serde_json::from_value(
            output
                .get("registration_errors")
                .cloned()
                .unwrap_or(json!([])),
        )?;
        if let Some(definitions) = output["registrations"].as_array() {
            for value in definitions {
                let definition = serde_json::from_value::<EnvironmentConfig>(value.clone());
                match definition
                    .map_err(ExecutionError::from)
                    .and_then(|definition| host.executor.register_environment(definition))
                {
                    Ok(entry) => environments.push(entry),
                    Err(error) => errors.push(error.to_string()),
                }
            }
        }
        let reused: Vec<aros_protocol::ExecutionEnvironmentRef> =
            serde_json::from_value(output.get("reused").cloned().unwrap_or(json!([])))?;
        if !reused.is_empty() {
            environments.extend(
                host.executor
                    .execution_environments()?
                    .into_iter()
                    .filter(|entry| reused.contains(&entry.reference)),
            );
        }
        let saved = json!({"result": view["result"], "environments": environments, "registration_errors": errors});
        host.executor
            .save_environment_preparation_result(id, &saved)?;
        view.as_object_mut()
            .unwrap()
            .extend(saved.as_object().unwrap().clone());
    }
    Ok(view)
}

fn observe(host: &Host, id: String) {
    if !host.seedenv_observations.lock().unwrap().insert(id.clone()) {
        return;
    }
    let host = host.clone();
    let mut shutdown = host.shutdown.subscribe();
    tokio::spawn(async move {
        loop {
            let owner = host.clone();
            let execution_id = id.clone();
            match execution_blocking(move || {
                let value = result(&owner, &execution_id)?;
                Ok(serde_json::from_value::<ExecutionReceipt>(
                    value["receipt"].clone(),
                )?)
            })
            .await
            {
                Ok(receipt) if receipt.status.is_terminal() => break,
                Ok(_) => {}
                Err(error) => {
                    tracing::error!(execution_id=%id, error=%error.1.message, "SeedEnv environment registration failed");
                    break;
                }
            }
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(1)) => {},
                _ = shutdown.changed() => break,
            }
        }
        host.seedenv_observations.lock().unwrap().remove(&id);
    });
}

pub(crate) async fn recover(host: &Host) -> Result<(), String> {
    let executor = host.executor.clone();
    let pending = execution_blocking(move || {
        let mut pending = Vec::new();
        for id in executor.execution_ids_with_prefix(PREFIX, None)? {
            if executor.environment_preparation_result(&id)?.is_none()
                && executor
                    .execution_request(&id)
                    .ok()
                    .is_some_and(|request| product_worker_module(&request) == Some(WORKER))
            {
                pending.push(id);
            }
        }
        Ok(pending)
    })
    .await
    .map_err(|error| error.1.message)?;
    for id in pending {
        observe(host, id);
    }
    Ok(())
}
