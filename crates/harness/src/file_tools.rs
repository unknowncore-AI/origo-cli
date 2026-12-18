//! File capabilities share the executor's workspace and run off the async model loop.
use crate::tools::{optional_u64, required_string, tool_value};
use crate::{HarnessError, Result};
use aros_execution::{FileWriteReceipt, LocalExecutor, Workspace};
use aros_protocol::{AssetRef, ContentBlock, ToolCall, ToolResult, ToolSpec};
use serde_json::{json, Value};

#[cfg(test)]
mod tests;

const DEFAULT_READ_BYTES: u64 = 8 * 1024;
const MAX_READ_BYTES: u64 = 32 * 1024;

pub(crate) fn read_spec() -> ToolSpec {
    ToolSpec {
        name: "read_file".into(),
        description: "Read a bounded UTF-8 text page. If truncated is true, continue the same path with offset=next_offset until complete. Paths are relative to the current directory or absolute within the research root.".into(),
        input_schema: json!({"type":"object","properties":{
            "path":{"type":"string"},
            "offset":{"type":"integer","minimum":0,"default":0},
            "max_bytes":{"type":"integer","minimum":1,"default":DEFAULT_READ_BYTES,"maximum":MAX_READ_BYTES,
                "description":"Text bytes per page; larger requests return a capped page with continuation. UTF-8 code points stay intact; budgets below four bytes are raised to four."}
        },"required":["path"],"additionalProperties":false}),
    }
}

pub(crate) fn invoke(executor: &LocalExecutor, workspace: &Workspace, call: &ToolCall) -> Result<ToolResult> {
    let args = &call.arguments;
    let result = match crate::tools::builtin_name(&call.name) {
        "read_file" => {
            let path = required_string(args, "path")?;
            let offset = optional_u64(args, "offset", 0)?;
            let limit = optional_u64(args, "max_bytes", DEFAULT_READ_BYTES)?.min(MAX_READ_BYTES) as usize;
            let chunk = workspace
                .read_text(path, offset, limit)
                .map_err(execution)?;
            tool_value(call, json!({
                "path":chunk.path,"text":chunk.text,"offset":chunk.offset,
                "next_offset":chunk.next_offset,"truncated":chunk.truncated
            }))
        }
        "read_image" => {
            let path = required_string(args, "path")?;
            let dimension = optional_u64(args, "max_dimension", 1600)?.min(4096) as u32;
            let bytes = optional_u64(args, "max_bytes", 2 * 1024 * 1024)?.min(8 * 1024 * 1024) as usize;
            let image = workspace.read_image(path, dimension, bytes).map_err(execution)?;
            let mut result = tool_value(call, json!({"path":image.path,"width":image.width,"height":image.height,"resized":image.resized,"original":asset_view(&image.original)}));
            result.content.push(ContentBlock::Image {source:image.image,detail:None});
            result.assets.push(image.original);
            result
        }
        "write_file" => {
            let path = required_string(args, "path")?;
            let content = required_string(args, "content")?;
            let receipt = executor
                .write_file_in_workspace(
                    workspace,
                    &command_id(call),
                    path,
                    content.as_bytes(),
                    optional_string(args, "expected_sha256")?,
                )
                .map_err(execution)?;
            written(call, receipt)
        }
        "edit_file" => {
            let receipt = executor
                .edit_file_in_workspace(
                    workspace,
                    &command_id(call),
                    required_string(args, "path")?,
                    required_string(args, "old")?,
                    optional_string(args, "new")?
                        .ok_or_else(|| HarnessError::InvalidRequest("new is required".into()))?,
                    optional_string(args, "expected_sha256")?,
                )
                .map_err(execution)?;
            written(call, receipt)
        }
        "list_files" => {
            let path = optional_string(args, "path")?.unwrap_or(".");
            let limit = optional_u64(args, "max_entries", 200)?.min(1_000) as usize;
            let page = match workspace.list_page(path, optional_string(args, "cursor")?, limit) {
                Ok(page) => page,
                Err(error) => return Ok(filesystem_failure(call, path, error)),
            };
            tool_value(call, serde_json::to_value(page)?)
        }
        _ => {
            return Err(HarnessError::InvalidRequest(format!(
                "unknown file capability {}",
                call.name
            )))
        }
    };
    Ok(result)
}

fn command_id(call: &ToolCall) -> String {
    format!("tool-{}", call.tool_call_id)
}

impl crate::Harness {
    /// Recovery reattaches a recorded filesystem outcome; older writes without
    /// a journal and interrupted mutations still require reconciliation.
    pub(crate) fn file_tool_has_result(&self, call: &ToolCall) -> Result<bool> {
        self.inner.executor.file_command_has_result(&command_id(call)).map_err(execution)
    }

    pub(crate) fn collect_file_tool_results(&self, id: &str) -> Result<()> {
        let calls = {
            let connection = self.inner.store.reader()?;
            connection.prepare(crate::store::queries::DISPATCH_TOOLS)?
                .query_map([id], |row| row.get::<_, String>(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?
        };
        for call in calls {
            let call: ToolCall = serde_json::from_str(&call)?;
            if let Some(result) = self.recorded_file_tool_result(id, &call)? {
                self.commit_tool_result(id, &call, &result)?;
            }
        }
        Ok(())
    }

    fn recorded_file_tool_result(&self, id: &str, call: &ToolCall) -> Result<Option<ToolResult>> {
        let name = crate::tools::builtin_name(&call.name);
        let action = call.arguments["action"].as_str();
        if !matches!(name, "write_file" | "edit_file")
            && !(name == "files" && matches!(action, Some("move" | "delete" | "download")))
            && !(name == "remote_compute" && action == Some("download"))
        {
            return Ok(None);
        }
        let Some(outcome) = self.inner.executor.file_command_outcome(&command_id(call)).map_err(execution)? else {
            return Ok(None);
        };
        let mut result = match outcome.result {
            Err(error) => {
                let mut result = tool_value(call, json!({"error":error}));
                result.is_error = true;
                result
            }
            Ok(receipt) if matches!(name, "write_file" | "edit_file") => {
                written(call, serde_json::from_value(receipt)?)
            }
            Ok(receipt) if matches!(action, Some("move" | "delete")) => {
                tool_value(call, crate::file_ops::operation_view(&serde_json::from_value(receipt)?))
            }
            Ok(receipt) => {
                let receipt: FileWriteReceipt = serde_json::from_value(receipt)?;
                let identity = if name == "files" { "backend_id" } else { "target_id" };
                tool_value(call, json!({identity:outcome.request["download"]["backend_id"], "result":{
                    "path":outcome.request["download"]["path"],
                    "local_path":call.arguments["local_path"],
                    "size_bytes":receipt.size_bytes
                }}))
            }
        };
        let directory = self.tool_context(id)?.working_directory;
        crate::scope_paths::result(self.inner.executor.workspace().root(), &directory, &call.name, &mut result, false);
        Ok(Some(result))
    }
}

pub(crate) fn outcome_unknown(executor: &LocalExecutor, call: &ToolCall) -> Result<bool> {
    executor.file_command_pending(&command_id(call)).map_err(execution)
}

fn written(call: &ToolCall, receipt: FileWriteReceipt) -> ToolResult {
    let mut result = tool_value(
        call,
        json!({"path":receipt.path,"size_bytes":receipt.size_bytes}),
    );
    result.assets.push(AssetRef {
        asset_id: format!("file-{}", call.tool_call_id),
        uri: aros_execution::workspace_uri(&receipt.path),
        media_type: "text/plain; charset=utf-8".into(),
        sha256: Some(receipt.sha256),
        size_bytes: Some(receipt.size_bytes),
    });
    result
}

/// File-tool prose needs a usable location; the complete reference stays in
/// ToolResult.assets or the native image block for storage and transport.
pub(crate) fn asset_view(asset: &AssetRef) -> Value {
    let mut view = json!({"media_type":asset.media_type,"size_bytes":asset.size_bytes});
    if let Some(path) = asset.uri.strip_prefix("workspace:///") {
        view["path"] = json!(percent_encoding::percent_decode_str(path).decode_utf8_lossy());
    } else {
        view["uri"] = json!(asset.uri);
    }
    view
}

fn execution(error: aros_execution::ExecutionError) -> HarnessError {
    HarnessError::Execution(error.to_string())
}

pub(crate) fn filesystem_failure(call: &ToolCall, path: &str, error: aros_execution::ExecutionError) -> ToolResult {
    use aros_execution::ExecutionError;
    use std::io::ErrorKind;

    let (code, next_action) = match &error {
        ExecutionError::Io(error) => match error.kind() {
            ErrorKind::NotFound => ("path_not_found", Some("List the parent directory and retry an existing path.")),
            ErrorKind::NotADirectory => ("not_a_directory", Some("Check which path components must be directories.")),
            ErrorKind::PermissionDenied => ("permission_denied", Some("Check filesystem access for this path.")),
            ErrorKind::InvalidInput => ("invalid_input", Some("Correct the supplied tool arguments.")),
            _ => ("filesystem_error", None),
        },
        ExecutionError::InvalidPath(_) => ("invalid_path", Some("Use the intended path in the research workspace.")),
        _ => ("filesystem_error", None),
    };
    let mut value = json!({"error":execution(error).to_string(), "code":code,
        "operation":call.name, "path":path});
    if let Some(next_action) = next_action { value["next_action"] = json!(next_action); }
    let mut result = tool_value(call, value);
    result.is_error = true;
    result
}

fn optional_string<'a>(value: &'a Value, key: &str) -> Result<Option<&'a str>> {
    value
        .get(key)
        .map(|v| {
            v.as_str()
                .ok_or_else(|| HarnessError::InvalidRequest(format!("{key} must be a string")))
        })
        .transpose()
}


pub(crate) fn search_spec() -> aros_protocol::ToolSpec {
    aros_protocol::ToolSpec {
        name: "search".into(),
        description: "Search file contents by literal or regex, returning line numbers and byte offsets. path is relative to the current directory or absolute within the research root; glob selects files before content search. Narrow pattern/path/glob if results are incomplete or truncated.".into(),
        input_schema: json!({"type":"object","properties":{
            "pattern":{"type":"string"},"path":{"type":"string","default":"."},
            "regex":{"type":"boolean","default":false},"case_sensitive":{"type":"boolean","default":true},
            "glob":{"type":"string","description":"File glob relative to the user workspace root; basename patterns such as *.py match at any depth."},"respect_ignore":{"type":"boolean","default":true},
            "include_hidden":{"type":"boolean","default":false},
            "max_results":{"type":"integer","minimum":1,"default":200},
            "max_line_bytes":{"type":"integer","minimum":1,"default":4096}
        },"required":["pattern"],"additionalProperties":false}),
    }
}

struct CancelSearch(std::sync::Arc<std::sync::atomic::AtomicBool>);
impl Drop for CancelSearch {
    fn drop(&mut self) { self.0.store(true, std::sync::atomic::Ordering::Release); }
}

pub(crate) async fn search(
    harness: &crate::Harness, id: &str, call: &ToolCall,
    cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> Result<ToolResult> {
    use std::sync::atomic::Ordering;
    let request: aros_protocol::WorkspaceSearchRequest = serde_json::from_value(call.arguments.clone())
        .map_err(|e| HarnessError::InvalidRequest(e.to_string()))?;
    let path = request.path.clone();
    let workspace=harness.inner.executor.workspace().clone();
    let _cancel=CancelSearch(cancelled.clone());
    let signal=cancelled.clone();
    let mut task=tokio::task::spawn_blocking(move || workspace.search_with_cancel(&request, || signal.load(Ordering::Acquire)));
    let result = tokio::select! {
        result = &mut task => result,
        stopped = harness.wait_for_tool_stop(id) => {
            stopped?;
            cancelled.store(true, Ordering::Release);
            task.await
        }
    };
    let value = match result.map_err(|e| HarnessError::Execution(e.to_string()))? {
        Ok(value) => value,
        Err(error) => return Ok(filesystem_failure(call, &path, error)),
    };
    Ok(tool_value(call, serde_json::to_value(value)?))
}
