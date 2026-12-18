
use aros_protocol::*;
use aros_storage::{params, OptionalExtension, Transaction};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::store::emit;
use crate::{Harness, HarnessError, Result};

#[path = "tool_dispatch.rs"]
mod dispatch;
mod executions;
#[cfg(test)]
mod permissions_tests;

/// Legacy named schemas for callers that explicitly construct RunSpec.tools.
/// New default catalogs use Harness::available_tools(); stored catalogs remain
/// authoritative, and a model cannot invoke an unadvertised capability.
pub fn builtin_tools() -> Vec<ToolSpec> {
    let mut tools=vec![
        crate::mcp_tools::spec(),
        crate::job_tools::spec(),
        crate::remote_tool::spec(),
        crate::file_tools::search_spec(),
        crate::file_ops::spec(),
        crate::git_tools::spec(),
        ToolSpec {name:"ask".into(),description:"Ask a substantive question and wait for the human reply. Use ordinary messages for nonblocking discoveries and explanations.".into(),input_schema:json!({"type":"object","properties":{"question":{"type":"string"},"choices":{"type":"array","items":{"type":"string"}}},"required":["question"],"additionalProperties":false})},
        ToolSpec {name:"shell".into(),description:"Run explicit argv. Local cwd is relative to the research directory; remote cwd is relative to the selected server's workspace. Saved connections provide network access and login. Use an installed shell for shell syntax.".into(),input_schema:json!({"type":"object","properties":{"command":{"type":"array","items":{"type":"string"},"minItems":1},"cwd":{"type":"string","default":"."},"env":{"type":"object","additionalProperties":{"type":"string"}},"timeout_ms":{"type":"integer","minimum":1},"max_output_bytes":{"type":"integer","minimum":1}},"required":["command"],"additionalProperties":false})},
        ToolSpec {name:"read_image".into(),description:"View an image with its original reference; requires a vision-capable model. Paths are relative to the current directory or absolute within the research root.".into(),input_schema:json!({"type":"object","properties":{"path":{"type":"string"},"max_dimension":{"type":"integer","minimum":1,"default":1600},"max_bytes":{"type":"integer","minimum":1,"default":2097152}},"required":["path"],"additionalProperties":false})},
        crate::file_tools::read_spec(),
        ToolSpec {name:"write_file".into(),description:"Write UTF-8 text atomically. Paths are relative to the current directory or absolute within the research root.".into(),input_schema:json!({"type":"object","properties":{"path":{"type":"string"},"content":{"type":"string"},"expected_sha256":{"type":"string"}},"required":["path","content"],"additionalProperties":false})},
        ToolSpec {name:"edit_file".into(),description:"Replace one unique exact text occurrence. Paths are relative to the current directory or absolute within the research root.".into(),input_schema:json!({"type":"object","properties":{"path":{"type":"string"},"old":{"type":"string"},"new":{"type":"string"},"expected_sha256":{"type":"string"}},"required":["path","old","new"],"additionalProperties":false})},
        ToolSpec {name:"list_files".into(),description:"List directory entries; continue the same path using next_cursor as cursor. Paths are relative to the current directory or absolute within the research root.".into(),input_schema:json!({"type":"object","properties":{"path":{"type":"string","default":"."},"max_entries":{"type":"integer","minimum":1},"cursor":{"type":"string"}},"additionalProperties":false})},
    ];
    if let Some(shell)=tools.iter_mut().find(|tool|tool.name=="shell") {
        shell.input_schema["properties"]["backend_id"]=json!({"type":"string","description":"Omit for local research. Use a registered server ID from the connections guide or job backends for remote execution."});
        shell.input_schema["properties"]["environment_ref"]=execution_environment_schema();
        shell.input_schema["properties"]["environment_scope"]=json!({"type":"string","description":"Toolchain writable scope, relative to the research working directory; defaults to cwd. Use the research root for shared state or the project directory for project-specific state."});
        shell.input_schema["properties"]["limits"]=execution_limits_schema();
        shell.input_schema["properties"]["resources"]=serde_json::from_str::<Value>(SCHEMA_JSON).expect("bundled protocol schema")["$defs"]["ExecutionResources"].clone();
        shell.input_schema["properties"]["resources"]["description"]=json!("CPU/memory/GPU reservation. Explicit CPU/memory amounts also cap this job on container backends. job resources shows capacity and defaults; GPUs default to zero.");
        shell.input_schema["properties"]["limits"]["description"]=json!("OS restrictions; lower CPU/memory limits still apply on containers.");
        shell.input_schema["properties"]["environment_ref"]["description"]=json!("Select {id,version} from job environments; use backend_id if the same version exists on multiple backends.");
        shell.input_schema["properties"]["timeout_ms"]["description"]=json!("Optional running-time limit, excluding admission wait and confirmed pauses; omitted means no fixed deadline.");
        shell.description.push_str(" A command waiting for resource capacity returns its queued execution_id; its final output arrives through the job inbox. Continue other work or control that same execution with job; do not resubmit it.");
        shell.input_schema["properties"]["max_output_bytes"]["description"]=json!("Optional retained bytes per stream; omit to keep complete output on disk.");
    }
    tools
}

/// New model catalogs use short names and omit caller-computed write hashes.
/// Existing explicit catalogs retain their schemas; both views reach the same
/// handlers and execution ledger.
pub(crate) fn default_tools() -> Vec<ToolSpec> {
    builtin_tools().into_iter().filter(|tool| tool.name != "remote_compute").map(|mut tool| {
        if matches!(tool.name.as_str(), "write_file" | "edit_file") {
            tool.input_schema["properties"].as_object_mut()
                .expect("builtin tool properties").remove("expected_sha256");
        }
        if tool.name == "files" {
            tool.input_schema["properties"].as_object_mut()
                .expect("builtin tool properties").remove("expected_sha256");
        }
        tool.name = match tool.name.as_str() {
            "read_file" => "read",
            "write_file" => "write",
            "edit_file" => "edit",
            "list_files" => "list",
            "read_image" => "image",
            name => name,
        }.into();
        tool
    }).collect()
}

pub(crate) fn model_tools(spec: &RunSpec) -> std::borrow::Cow<'_, [ToolSpec]> {
    let mut tools = std::borrow::Cow::Borrowed(spec.tools.as_slice());
    for (index, tool) in spec.tools.iter().enumerate() {
        if let Some(projected) = project_model_tool(&tool.name, &tool.description, &tool.input_schema, &spec.external_tools) {
            tools.to_mut()[index] = projected;
        }
    }
    tools
}

pub(crate) fn project_model_tool(name: &str, description: &str, input_schema: &Value, external_tools: &[String]) -> Option<ToolSpec> {
    static FILES: std::sync::OnceLock<ToolSpec> = std::sync::OnceLock::new();
    static REMOTE: std::sync::OnceLock<ToolSpec> = std::sync::OnceLock::new();
    if external_tools.iter().any(|tool| tool == name) { return None; }
    let (full, prepare): (&ToolSpec, fn(&[&str]) -> ToolSpec) = match name {
        "files" => (FILES.get_or_init(crate::file_ops::spec), crate::file_ops::spec_for_actions),
        "remote_compute" => (REMOTE.get_or_init(crate::remote_tool::spec), crate::remote_tool::spec_for_actions),
        _ => return None,
    };
    let actions = input_schema.pointer("/properties/action/enum").and_then(Value::as_array)?
        .iter().map(Value::as_str).collect::<Option<Vec<_>>>()?;
    let available = full.input_schema["properties"]["action"]["enum"].as_array().unwrap();
    if actions.iter().any(|action| !available.iter().any(|value| value.as_str() == Some(action)))
        || available.iter().all(|value| actions.contains(&value.as_str().unwrap()))
    { return None; }
    let selected = prepare(&actions);
    let full_properties = full.input_schema["properties"].as_object().unwrap();
    let selected_properties = selected.input_schema["properties"].as_object().unwrap();
    let removed = full_properties.keys().filter(|field| !selected_properties.contains_key(*field)).collect::<Vec<_>>();
    let mut projected = ToolSpec { name: name.into(), description: description.into(), input_schema: input_schema.clone() };
    let properties = projected.input_schema["properties"].as_object_mut().unwrap();
    properties.retain(|field, _| !removed.contains(&field));
    for (field, definition) in selected_properties {
        let Some(property) = properties.get_mut(field).and_then(Value::as_object_mut) else { continue; };
        if property.get("description") == full_properties[field].get("description") {
            match definition.get("description") {
                Some(description) => { property.insert("description".into(), description.clone()); }
                None => { property.remove("description"); }
            }
        }
    }
    if let Some(required) = projected.input_schema.get_mut("required").and_then(Value::as_array_mut) {
        required.retain(|field| !field.as_str().is_some_and(|field| removed.iter().any(|removed| removed.as_str() == field)));
    }
    if projected.description == full.description { projected.description = selected.description; }
    (projected.input_schema != *input_schema || projected.description != description).then_some(projected)
}

/// Resolve built-in aliases only at their consumer. Do not rewrite persisted
/// calls, external tool names, or provider-native replay fields.
pub(crate) fn builtin_name(name: &str) -> &str {
    match name {
        "read" => "read_file",
        "write" => "write_file",
        "edit" => "edit_file",
        "list" => "list_files",
        "image" => "read_image",
        name => name,
    }
}

pub(crate) fn execution_environment_schema()->Value {
    json!({"type":"object","properties":{"id":{"type":"string"},"version":{"type":"string"}},"required":["id","version"],"additionalProperties":false})
}

pub(crate) fn execution_limits_schema()->Value {
    serde_json::from_str::<Value>(SCHEMA_JSON).expect("bundled protocol schema")["$defs"]["ExecutionLimits"].clone()
}

pub(crate) enum ToolProgress {
    Finished(ToolResult),
    Waiting,
    Deferred,
    Suspended {
        reason: &'static str,
        error: Option<ErrorInfo>,
        evidence: Value,
    },
}

pub(crate) struct ToolContext {
    tools: Vec<ToolSpec>,
    allowed_tools: Option<Vec<String>>,
    external_tools: Vec<String>,
    pub(crate) working_directory: String,
    pub(crate) write_scope: Option<WorkspaceWriteScope>,
    pub(crate) execution_target: Option<SessionExecutionTarget>,
}

impl Harness {
    /// Tool dispatch needs its declared capabilities and file scope, not the
    /// complete model history. Missing legacy fields use RunSpec's defaults;
    /// explicit nulls, invalid JSON and wrong types remain read errors.
    pub(crate) fn tool_context(&self, id: &str) -> Result<ToolContext> {
        let row: Option<(Option<String>, Option<String>, Option<String>, Option<String>, Option<String>, Option<String>)> = {
            let connection = self.inner.store.connection.lock().map_err(|_| HarnessError::LockPoisoned)?;
            connection.query_row(
                crate::store::queries::TOOL_CONTEXT,
                [id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?)),
            ).optional()?
        };
        let (tools, external, directory, write_scope, allowed_tools, execution_target) = row.ok_or_else(|| HarnessError::NotFound(id.into()))?;
        let defaults = RunSpec::default();
        Ok(ToolContext {
            tools: tools.map(|value| serde_json::from_str(&value)).transpose()?.unwrap_or(defaults.tools),
            allowed_tools: allowed_tools.map(|value| serde_json::from_str(&value)).transpose()?.flatten(),
            external_tools: external.map(|value| serde_json::from_str(&value)).transpose()?.unwrap_or(defaults.external_tools),
            working_directory: directory.map(|value| serde_json::from_str(&value)).transpose()?.unwrap_or(defaults.working_directory),
            write_scope: write_scope.map(|value| serde_json::from_str(&value)).transpose()?.flatten(),
            execution_target: execution_target.map(|value| serde_json::from_str(&value)).transpose()?.flatten(),
        })
    }

    pub(crate) async fn process_pending_tools(&self, id: &str) -> Result<bool> {
        dispatch::process(self, id).await
    }

    async fn invoke_tool(&self, id: &str, call: &ToolCall) -> Result<ToolProgress> {
        let stopped = self.inner.store.tool_stop_signal(id)?;
        if self.blocking_run(id, Self::control_state).await?.0 != RunStatus::Running {
            let call_id = call.tool_call_id.clone();
            self.blocking_run(id, move |harness, id| harness.inner.store.mutate_state(id,|transaction,_| {
                transaction.execute(crate::store::queries::RETRY_TOOL_WITHOUT_EXECUTION,[&call_id])?;
                Ok(())
            })).await?;
            return Ok(ToolProgress::Waiting);
        }
        if call.arguments.get("_invalid_json_arguments").is_some() {
            return Err(HarnessError::InvalidRequest(
                "tool arguments were not valid JSON".into(),
            ));
        }
        let context = self.blocking_run(id, Self::tool_context).await?;
        if context.external_tools.contains(&call.name) {
            let call = call.clone();
            self.blocking_run(id, move |harness, id| harness.defer_tool(id, &call, false)).await?;
            return Ok(ToolProgress::Deferred);
        }
        let directory=crate::scope_paths::directory(&context.working_directory)?;
        let scoped_call=crate::scope_paths::call(&self.inner.executor,&directory,call)?;
        let call=&scoped_call;
        let mut progress=match builtin_name(&call.name) {
            "mcp" => self.mcp_tool(id,call,&context.tools).await,
            "ask" => {
                required_string(&call.arguments, "question")?;
                let call = call.clone();
                self.blocking_run(id, move |harness, id| harness.defer_tool(id, &call, true)).await?;
                Ok(ToolProgress::Deferred)
            }
            "shell" => self.shell_tool(id, call).await,
            "search" => Ok(ToolProgress::Finished(crate::file_tools::search(self, id, call, stopped).await?)),
            "job" => Ok(ToolProgress::Finished(crate::job_tools::invoke(self,id,call).await?)),
            "remote_compute" => Ok(ToolProgress::Finished(crate::remote_tool::invoke(self, id, call).await?)),
            "files" => {
                Ok(ToolProgress::Finished(crate::file_ops::invoke_async(self, id, call, stopped).await?))
            }
            "read_file" | "write_file" | "edit_file" | "list_files" | "read_image" | "git" => {
                let workspace = self.inner.executor.workspace().with_write_scope(context.write_scope.as_ref())
                    .map_err(|error| HarnessError::Execution(error.to_string()))?;
                let executor = self.inner.executor.clone();
                let original_call = call;
                let call = call.clone();
                let result = tokio::task::spawn_blocking(move || {
                    if call.name=="git" {crate::git_tools::invoke(&workspace,&call)} else {crate::file_tools::invoke(&executor, &workspace, &call)}
                })
                .await
                .map_err(|error| HarnessError::Execution(error.to_string()))
                .and_then(|result| result);
                if result.is_err() && matches!(builtin_name(&original_call.name), "write_file" | "edit_file")
                    && crate::file_tools::outcome_unknown(&self.inner.executor, original_call)? {
                    let uncertain = original_call.clone();
                    self.blocking_run(id, move |harness, id| harness.mark_tool_uncertain(id, &uncertain)).await?;
                    Ok(ToolProgress::Suspended {
                        reason: "uncertain_tool", error: result.err().map(|error| error.info()),
                        evidence: json!({"tool_call_id":original_call.tool_call_id}),
                    })
                } else {
                    Ok(ToolProgress::Finished(result?))
                }
            }
            name if name.starts_with("mcp_") => self.mcp_tool(id,call,&context.tools).await,
            _ => Err(HarnessError::InvalidRequest(format!(
                "no installed handler for tool {}",
                call.name
            ))),
        }?;
        if let ToolProgress::Finished(ref mut result)=progress {
            let remote = crate::scope_paths::remote_execution(&self.inner.executor, call)?;
            crate::scope_paths::result(self.inner.executor.workspace().root(),&directory,&call.name,result,remote);
        }
        Ok(progress)
    }

    pub(super) fn commit_tool_result(&self, id: &str, call: &ToolCall, result: &ToolResult) -> Result<()> {
        self.inner.store.append_messages(id, |transaction, snapshot| {
            commit_result(transaction, snapshot, call, result)
        })
    }
}

pub(crate) fn required_string<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| HarnessError::InvalidRequest(format!("{key} must be a string")))
}

pub(crate) fn optional_u64(value: &Value, key: &str, default: u64) -> Result<u64> {
    value
        .get(key)
        .map(|value| {
            value.as_u64().ok_or_else(|| {
                HarnessError::InvalidRequest(format!("{key} must be an unsigned integer"))
            })
        })
        .transpose()
        .map(|value| value.unwrap_or(default))
}

pub(crate) fn tool_value(call: &ToolCall, value: Value) -> ToolResult {
    ToolResult {
        tool_call_id: call.tool_call_id.clone(),
        content: vec![ContentBlock::Text {
            text: value.to_string(),
        }],
        ..Default::default()
    }
}

fn tool_error(call: &ToolCall, message: &str) -> ToolResult {
    let mut result = tool_value(call, json!({"error":message}));
    result.is_error = true;
    result
}

/// One commit path for builtin, human and research-worker results.
pub(crate) fn commit_result(
    transaction: &Transaction<'_>,
    snapshot: &mut RunSnapshot,
    call: &ToolCall,
    result: &ToolResult,
) -> Result<()> {
    commit_result_recorded(transaction, snapshot, call, result, None)
}

pub(crate) fn commit_result_recorded(
    transaction: &Transaction<'_>, snapshot: &mut RunSnapshot, call: &ToolCall,
    result: &ToolResult, reconciliation: Option<&str>,
) -> Result<()> {
    let changed=transaction.execute(crate::store::queries::COMPLETE_TOOL,params![call.tool_call_id,serde_json::to_string(result)?,crate::store::content_index::tool(call, Some(result))?])?;
    if changed == 0 {
        return Ok(());
    }
    let provider = if snapshot.model_index == 0 {
        &snapshot.spec.model.provider
    } else {
        &snapshot.spec.fallback_models[(snapshot.model_index - 1) as usize].provider
    };
    let message = Message {
        message_id: Uuid::new_v4().to_string(),
        role: MessageRole::Tool,
        content: result.content.clone(),
        tool_calls: Vec::new(),
        tool_call_id: Some(call.tool_call_id.clone()),
        provider_extensions: crate::model::tool_result_extensions(provider, result),
    };
    snapshot.messages.push(message.clone());
    emit(
        transaction,
        snapshot,
        RunEventKind::ToolCompleted,
        match reconciliation {
            Some(command_id) => json!({"result":result,"reconciliation":{"command_id":command_id}}),
            None => json!({"result":result}),
        },
    )?;
    emit(
        transaction,
        snapshot,
        RunEventKind::MessageAdded,
        json!({"message":message}),
    )?;
    Ok(())
}
