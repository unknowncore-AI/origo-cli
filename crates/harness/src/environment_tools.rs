//! Environment catalog commands share the job tool and execution owner.
use crate::{tools::tool_value, Harness, HarnessError, Result};
use aros_execution::{ExecutionError, LocalExecutor};
use aros_protocol::{
    EnvironmentConfig, EnvironmentPrepareRequest, ExecutionEnvironmentBinding,
    ExecutionEnvironmentDescriptor, ExecutionEnvironmentRef, ExecutionRequest, ToolCall,
    ToolResult, ToolSpec,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::Path;

pub(crate) const USAGE: &str = concat!(
    " environment_prepare takes preparation, creates a new version through the installed preparer, and immediately returns a background job. Optional preset scientific-python prepares CPU research libraries; research-tex prepares reusable LuaLaTeX/XeLaTeX/BibTeX tools for the bundled templates. destination, cache_dir, requirements_files and other preparation paths are relative to the current directory or absolute within the research root. Observe it with wait/collect/output, then pass the returned environment_file to environment_register. Existing base interpreters/toolchain roots may be absolute; toolchain manifest paths remain relative to that installation. Preparation does not register an environment automatically.",
    " environment_register reads the saved environment_file and registers that installed version. Pass the returned environment.reference as environment_ref in subsequent jobs. environment_disable/environment_enable take environment_ref; disable affects only future jobs, and enable checks the same version again. Registration never re-enables a disabled version or overwrites a version with different materials."
);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EnvironmentSelection {
    id: String,
    version: String,
    // Frozen catalogs and callers may still supply the original full reference.
    #[serde(default)]
    manifest_sha256: Option<String>,
}

impl EnvironmentSelection {
    pub(crate) fn resolve(self, executor: &LocalExecutor, backend_id: Option<&str>) -> Result<ExecutionEnvironmentRef> {
        if let Some(manifest_sha256) = self.manifest_sha256 {
            return Ok(ExecutionEnvironmentRef { id: self.id, version: self.version, manifest_sha256 });
        }
        executor.resolve_environment(backend_id, &self.id, &self.version)
            .map_err(|error| HarnessError::Execution(error.to_string()))
    }
}

/// Resolve compact selections once. A retry retains its accepted environment
/// reference; Execution still compares every request field for idempotency.
pub(crate) fn execution_request(
    executor: &LocalExecutor,
    mut request: ExecutionRequest,
    selection: Option<EnvironmentSelection>,
) -> Result<ExecutionRequest> {
    let Some(selection) = selection else { return Ok(request) };
    if selection.manifest_sha256.is_some() {
        request.environment_ref = Some(selection.resolve(executor, request.backend_id.as_deref())?);
        return Ok(request);
    }
    match executor.execution_request(&request.execution_id) {
        Ok(stored) => {
            if !stored.environment_ref.as_ref().is_some_and(|reference| {
                reference.id == selection.id && reference.version == selection.version
            }) {
                return Err(HarnessError::Execution(
                    ExecutionError::ExecutionConflict(request.execution_id).to_string(),
                ));
            }
            request.environment_ref = stored.environment_ref;
        }
        Err(ExecutionError::NotFound(_)) => {
            request.environment_ref = Some(selection.resolve(executor, request.backend_id.as_deref())?);
        }
        Err(error) => return Err(HarnessError::Execution(error.to_string())),
    }
    Ok(request)
}

fn reference_view(reference: &ExecutionEnvironmentRef) -> Value {
    json!({"id":reference.id,"version":reference.version})
}

pub(crate) fn binding_view(binding: &ExecutionEnvironmentBinding) -> Value {
    let mut value = json!({
        "reference":reference_view(&binding.reference),
        "backend_id":binding.backend_id,"kind":binding.kind
    });
    for (key, value_ref) in [
        ("resolved_program", &binding.resolved_program),
        ("python", &binding.python),
        ("scope_root", &binding.scope_root),
        ("writable_root", &binding.writable_root),
    ] {
        if let Some(text) = value_ref { value[key] = json!(text); }
    }
    value
}

pub(crate) fn descriptor_view(executor: &LocalExecutor, descriptor: &ExecutionEnvironmentDescriptor) -> Value {
    let mut value = json!({
        "reference":reference_view(&descriptor.reference),
        "backend_id":descriptor.backend_id,"kind":descriptor.kind,
        "available":descriptor.available,"enabled":descriptor.enabled,
        "selection":"environment_ref"
    });
    if let Some(detail) = &descriptor.detail { value["detail"] = json!(detail); }
    if let Ok(commands) = executor.environment_software_commands(&descriptor.reference) {
        if !commands.is_empty() { value["commands"] = json!(commands); }
    }
    value
}

pub(crate) fn relative_working_paths(value: &mut Value, root: &Path, directory: &str) {
    if value["backend_id"] != "local" {
        return;
    }
    let binding = if value.get("binding").is_some() { &mut value["binding"] } else { value };
    for key in ["scope_root", "writable_root"] {
        if let Some(path) = binding[key].as_str().filter(|path| Path::new(path).is_absolute()) {
            if let Ok(relative) = crate::scope_paths::resolve_path(root, ".", path) {
                binding[key] = json!(crate::scope_paths::display(directory, &relative));
            }
        }
    }
}

// Each model schema is self-contained. Expand only the referenced preparation
// definitions, without sending the whole public protocol to a model.
fn inline_schema(value: &Value, schema: &Value) -> Value {
    match value {
        Value::Object(object) => {
            if let Some(reference) = object.get("$ref").and_then(Value::as_str) {
                return inline_schema(
                    schema
                        .pointer(
                            reference
                                .strip_prefix('#')
                                .expect("local contract reference"),
                        )
                        .expect("bundled contract definition"),
                    schema,
                );
            }
            object
                .iter()
                .map(|(key, value)| (key.clone(), inline_schema(value, schema)))
                .collect()
        }
        Value::Array(values) => values
            .iter()
            .map(|value| inline_schema(value, schema))
            .collect(),
        _ => value.clone(),
    }
}

pub(crate) fn extend_spec(spec: &mut ToolSpec) {
    let actions = spec.input_schema["anyOf"]
        .as_array_mut()
        .expect("job actions");
    actions.extend([
        crate::job_tools::action_schema(&["environment_prepare"], &["preparation"], &[]),
        crate::job_tools::action_schema(&["environment_register"], &["environment_file"], &[]),
        crate::job_tools::action_schema(&["environment_disable","environment_enable"], &["environment_ref"], &["backend_id"]),
    ]);
    let schema: Value =
        serde_json::from_str(aros_protocol::SCHEMA_JSON).expect("bundled protocol schema");
    spec.input_schema["properties"]["environment_file"] = json!({
        "type":"string",
        "description":"environment_register: environment-config.json returned by preparation. Pass its environment_file unchanged; the program loads the saved definition. Paths are relative to the current directory or absolute within the research root."
    });
    let mut preparation = inline_schema(&schema["$defs"]["EnvironmentPrepareRequest"], &schema);
    preparation["properties"]
        .as_object_mut()
        .expect("preparation properties")
        .remove("execution_id");
    preparation["required"]
        .as_array_mut()
        .expect("preparation required fields")
        .retain(|key| key != "execution_id");
    preparation["description"] = json!("environment_prepare: create a version and return a background job; collect its environment_file and register it separately. File paths are relative to the current directory or absolute within the research root; base interpreters/toolchain roots may also reference installed software elsewhere. See job help for details.");
    spec.input_schema["properties"]["preparation"] = preparation;
    spec.input_schema["properties"]["environment_ref"]["description"] = json!("Select {id,version} from job software or environments for start, environment_disable or environment_enable; environments can inspect that exact version even if unavailable. Use backend_id if the same version exists on multiple backends. Enable verifies that version; disable affects future jobs only.");
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Action {
    EnvironmentPrepare {
        preparation: Value,
    },
    EnvironmentRegister {
        #[serde(default)]
        environment_file: Option<String>,
        // Existing frozen Runs can finish calls with the original native shape.
        #[serde(default)]
        environment: Option<EnvironmentConfig>,
    },
    EnvironmentDisable {
        environment_ref: EnvironmentSelection,
        #[serde(default)]
        backend_id: Option<String>,
    },
    EnvironmentEnable {
        environment_ref: EnvironmentSelection,
        #[serde(default)]
        backend_id: Option<String>,
    },
}

pub(crate) async fn invoke(
    harness: &Harness,
    run_id: &str,
    call: &ToolCall,
) -> Result<Option<ToolResult>> {
    if !matches!(
        call.arguments["action"].as_str(),
        Some(
            "environment_prepare"
                | "environment_register"
                | "environment_disable"
                | "environment_enable"
        )
    ) {
        return Ok(None);
    }
    let action: Action = serde_json::from_value(call.arguments.clone())
        .map_err(|error| crate::job_tools::invalid_arguments(&call.arguments, error))?;
    if !matches!(action, Action::EnvironmentPrepare { .. })
        && harness.blocking_run(run_id, Harness::tool_context).await?.write_scope.is_some()
    {
        return Err(HarnessError::InvalidRequest("write_scope does not permit changing the shared environment registry".into()));
    }
    if let Action::EnvironmentPrepare { preparation } = action {
        let harness = harness.clone();
        let run_id = run_id.to_owned();
        let call = call.clone();
        return tokio::task::spawn_blocking(move || prepare(&harness, &run_id, &call, preparation))
            .await
            .map_err(|error| HarnessError::Execution(error.to_string()))?
            .map(Some);
    }
    let descriptor = harness.blocking_run(run_id, move |harness, id| {
        harness.run_identity(id)?;
        let executor = &harness.inner.executor;
        let descriptor = match action {
            Action::EnvironmentRegister { environment_file, environment } => {
                let definition = match (environment_file, environment) {
                    (Some(path), None) => {
                        let run = harness.inner.store.get_state(id)?;
                        let directory = crate::scope_paths::directory(&run.spec.working_directory)?;
                        let path = crate::scope_paths::resolve_execution_path(executor, &ExecutionRequest::default(), &directory, &path)?;
                        let file = executor.workspace().open_read(&path).map_err(|error| {
                            HarnessError::Execution(format!("cannot read environment file {path}: {error}"))
                        })?;
                        serde_json::from_reader(file).map_err(|error| {
                            HarnessError::InvalidRequest(format!("invalid environment file {path}: {error}"))
                        })?
                    }
                    (None, Some(definition)) => definition,
                    _ => return Err(HarnessError::InvalidRequest(
                        "environment_register requires environment_file from a completed preparation".into(),
                    )),
                };
                executor.register_environment(definition)
            }
            Action::EnvironmentDisable { environment_ref, backend_id } => {
                executor.disable_environment(&environment_ref.resolve(executor, backend_id.as_deref())?)
            }
            Action::EnvironmentEnable { environment_ref, backend_id } => {
                executor.enable_environment(&environment_ref.resolve(executor, backend_id.as_deref())?)
            }
            Action::EnvironmentPrepare { .. } => unreachable!("preparation handled above"),
        }.map_err(|error| HarnessError::Execution(error.to_string()))?;
        Ok(descriptor_view(executor, &descriptor))
    }).await?;
    Ok(Some(tool_value(call, json!({"environment":descriptor}))))
}

fn prepare(
    harness: &Harness,
    run_id: &str,
    call: &ToolCall,
    mut value: Value,
) -> Result<ToolResult> {
    let preparer = harness.inner.environment_preparer.get().ok_or_else(|| {
        HarnessError::Configuration(
            "environment preparation requires the Host's installed research interpreter".into(),
        )
    })?;
    let object = value
        .as_object_mut()
        .ok_or_else(|| HarnessError::InvalidRequest("preparation must be an object".into()))?;
    if object.contains_key("execution_id") {
        return Err(HarnessError::InvalidRequest(
            "preparation.execution_id is assigned by the Harness; omit it".into(),
        ));
    }
    object.insert(
        "execution_id".into(),
        format!("job-{}", call.tool_call_id).into(),
    );
    let mut request: EnvironmentPrepareRequest =
        serde_json::from_value(value).map_err(|error| {
            HarnessError::InvalidRequest(format!("invalid environment preparation: {error}"))
        })?;
    let run = harness.inner.store.get_state(run_id)?;
    let directory = crate::scope_paths::directory(&run.spec.working_directory)?;
    let root = harness.inner.executor.workspace().root();
    let executor = &harness.inner.executor;
    let route = ExecutionRequest::default();
    request.destination = crate::scope_paths::resolve_execution_path(executor, &route, &directory, &request.destination)?;
    if let Some(path) = &mut request.cache_dir {
        *path = crate::scope_paths::resolve_execution_path(executor, &route, &directory, path)?;
    }
    for path in &mut request.requirements_files {
        *path = crate::scope_paths::resolve_execution_path(executor, &route, &directory, path)?;
    }
    let local_path = |value: &str| -> Result<String> {
        if value.starts_with('/') || Path::new(value).is_absolute() {
            Ok(executor.execution_host_path(&route, value)
                .map_err(|error| HarnessError::Execution(error.to_string()))?
                .to_string_lossy().into_owned())
        } else {
            Ok(root
                .join(crate::scope_paths::resolve(&directory, value)?)
                .to_string_lossy()
                .into_owned())
        }
    };
    if let Some(path) = &mut request.base_python {
        *path = local_path(path)?;
    }
    if let Some(base) = &mut request.shared_base {
        base.lock_path = local_path(&base.lock_path)?;
    }
    if let Some(toolchain) = &mut request.toolchain {
        toolchain.root = local_path(&toolchain.root)?;
    }
    for link in &mut request.find_links {
        if !["http://", "https://", "file://"]
            .iter()
            .any(|scheme| link.starts_with(scheme))
        {
            *link = local_path(link)?;
        }
    }
    let mut execution =
        preparer(request).map_err(|error| HarnessError::Execution(error.to_string()))?;
    execution.cwd = directory;
    crate::job_tools::start_background(harness, run_id, call, "environment_prepare", execution, None)
}
