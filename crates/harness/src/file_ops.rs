//! One compact entry for file lifecycle operations, backed by the same executor
//! receipts and paths that the product's file browser uses.
use crate::{file_tools::asset_view, tools::tool_value, HarnessError, Result};
use aros_execution::LocalExecutor;
use aros_protocol::{
    DirectoryCreateRequest, DirectoryEntry, EntryKind, FileDeleteRequest, FileMoveRequest,
    FileOperationReceipt, ToolCall, ToolResult, ToolSpec, SCHEMA_JSON,
};
use serde_json::{json, Value};

const ACTIONS: &[&str] = &["find", "mkdir", "move", "delete", "asset", "read_pdf", "read_document", "upload", "download"];

pub(crate) fn spec() -> ToolSpec {
    spec_for_actions(ACTIONS)
}

pub(crate) fn spec_for_actions(actions: &[&str]) -> ToolSpec {
    static SCHEMA: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    let schema = SCHEMA.get_or_init(|| serde_json::from_str(SCHEMA_JSON).expect("bundled protocol schema"));
    let selected: Vec<_> = ACTIONS.iter().copied().filter(|action| actions.contains(action)).collect();
    let mut fields = std::collections::BTreeSet::from(["action"]);
    let mut properties = json!({"action":{"type":"string","enum":selected}});
    for (name, owners) in [
        ("FileFindRequest", &["find"][..]),
        ("DirectoryCreateRequest", &["mkdir", "asset", "upload", "download"][..]),
        ("FileMoveRequest", &["move"][..]),
        ("FileDeleteRequest", &["delete"][..]),
        ("PdfReadRequest", &["read_pdf"][..]),
        ("DocumentReadRequest", &["read_document"][..]),
    ] {
        for (key, value) in schema["$defs"][name]["properties"]
            .as_object()
            .expect("file contract")
        {
            if key != "command_id" && key != "expected_sha256" {
                properties[key] = value.clone();
                if owners.iter().any(|action| selected.contains(action)) {
                    fields.insert(key.as_str());
                }
            }
        }
    }
    for (fields, actions) in [
        (&["query", "max_results", "case_sensitive", "include_hidden", "respect_ignore"][..], "find"),
        (&["source", "destination"][..], "move"),
        (&["recursive"][..], "delete"),
        (
            &["page_count", "dpi", "max_pixels", "max_edge", "max_text_chars",
                "max_png_bytes", "max_total_png_bytes"][..],
            "read_pdf",
        ),
        (
            &["offset", "limit", "max_source_bytes", "max_extract_chars", "max_extract_units"][..],
            "read_document",
        ),
        (&["timeout_ms"][..], "read_pdf/read_document"),
    ] {
        for &field in fields {
            let description = properties[field]["description"].as_str().unwrap_or("");
            properties[field]["description"] = json!(if description.is_empty() {
                format!("{actions} only.")
            } else {
                format!("{actions}: {description}")
            });
        }
    }
    properties["source"]["description"] = json!("move: existing file/directory path.");
    properties["path"] = json!({"type":"string","description":"find: subtree to search, default current directory. mkdir/delete/asset: required local path. read_pdf: exactly one of path or source_id. read_document: exactly one of path, source_id or cursor. upload/download: remote path relative to the server's workspace. Other actions use paths relative to the current research directory or absolute within the research root."});
    properties["query"]["description"] = json!("find: literal part of a file or directory name/path; does not search file contents.");
    properties["source_id"]["description"] = json!("read_pdf/read_document: retained source_id from an earlier read, instead of path or cursor.");
    properties["cursor"]["description"] = json!("read_document: returned next_cursor, instead of path or source_id; it retains the source and next reading position.");
    properties["start_page"]["description"] = json!("read_pdf: first page, starting at 1; use the returned next_page to continue.");
    properties["backend_id"] = json!({"type":"string","description":"upload/download: registered remote server. Omit when execution_id identifies the original job or only one server exists."});
    properties["execution_id"] = json!({"type":"string","description":"upload/download: use an existing job's original server and workspace."});
    properties["local_path"] = json!({"type":"string","description":"upload/download: local file relative to the research directory; path is the file in the remote workspace."});
    let mut spec = ToolSpec {
        name: "files".into(),
        description: "Manage workspace entries: find(query,path) locates names without reading file contents; narrow query/path if incomplete or truncated. mkdir(path), move(source,destination) without overwrite, permanent delete(path,recursive=false), asset(path) for original binary/text references, read_pdf(path,start_page,page_count) for selected page images and text, or read_document(path,offset,limit) for Word, slides, spreadsheets, EPUB, HTML and text with source locators. Continue PDF snapshots with source_id/next_page; document next_cursor pins both source and parser representation. upload/download transfer local_path to/from remote path using backend_id or an original execution_id. Other paths are relative to the current research directory.".into(),
        input_schema: json!({"type":"object","properties":properties,"required":["action"],"additionalProperties":false}),
    };
    if selected.as_slice() == ACTIONS {
        return spec;
    }
    let local = ["mkdir", "delete", "asset"].into_iter().filter(|action| selected.contains(action)).collect::<Vec<_>>().join("/");
    let reads = ["read_pdf", "read_document"].into_iter().filter(|action| selected.contains(action)).collect::<Vec<_>>().join("/");
    let transfers = ["upload", "download"].into_iter().filter(|action| selected.contains(action)).collect::<Vec<_>>().join("/");
    let mut paths = Vec::new();
    if selected.contains(&"find") {
        paths.push("find: subtree to search, default current directory.".into());
    }
    if !local.is_empty() {
        paths.push(format!("{local}: required local path."));
    }
    if selected.contains(&"read_pdf") {
        paths.push("read_pdf: exactly one of path or source_id.".into());
    }
    if selected.contains(&"read_document") {
        paths.push("read_document: exactly one of path, source_id or cursor.".into());
    }
    if !transfers.is_empty() {
        fields.extend(["backend_id", "execution_id", "local_path"]);
        paths.push(format!("{transfers}: remote path relative to the server's workspace."));
    }
    paths.push("Other actions use paths relative to the current research directory or absolute within the research root.".into());
    let properties = spec.input_schema["properties"].as_object_mut().unwrap();
    properties.get_mut("path").unwrap()["description"] = json!(paths.join(" "));
    let source_alternatives = if selected.contains(&"read_document") { "path or cursor" } else { "path" };
    properties.get_mut("source_id").unwrap()["description"] = json!(format!("{reads}: retained source_id from an earlier read, instead of {source_alternatives}."));
    let timeout_description = schema["$defs"]["PdfReadRequest"]["properties"]["timeout_ms"]["description"].as_str().unwrap_or("");
    properties.get_mut("timeout_ms").unwrap()["description"] = json!(if timeout_description.is_empty() {
        format!("{reads} only.")
    } else {
        format!("{reads}: {timeout_description}")
    });
    for (field, description) in [
        ("backend_id", "registered remote server. Omit when execution_id identifies the original job or only one server exists."),
        ("execution_id", "use an existing job's original server and workspace."),
        ("local_path", "local file relative to the research directory; path is the file in the remote workspace."),
    ] {
        properties.get_mut(field).unwrap()["description"] = json!(format!("{transfers}: {description}"));
    }
    properties.retain(|field, _| fields.contains(field.as_str()));
    let descriptions: Vec<_> = selected.iter().map(|action| match *action {
        "find" => "find(query,path) locates file and directory names without reading contents. Narrow query/path if incomplete or truncated.",
        "mkdir" => "mkdir(path) creates a directory.",
        "move" => "move(source,destination) moves without overwrite.",
        "delete" => "delete(path,recursive=false) permanently deletes an entry.",
        "asset" => "asset(path) returns an original binary/text reference.",
        "read_pdf" => "read_pdf(path,start_page,page_count) returns selected page images and text. Continue the same snapshot with source_id/next_page.",
        "read_document" => "read_document(path,offset,limit) reads Word, slides, spreadsheets, EPUB, HTML and text with source locators. Continue with next_cursor to retain the source and parser representation.",
        "upload" => "upload transfers local_path to remote path using backend_id or an original execution_id.",
        "download" => "download transfers remote path to local_path using backend_id or an original execution_id.",
        _ => unreachable!(),
    }).collect();
    spec.description = format!("Manage workspace entries. {} Local paths are relative to the current research directory or absolute within the research root.", descriptions.join(" "));
    spec
}

fn parse_arguments<T: serde::de::DeserializeOwned>(action: &str, arguments: Value) -> Result<T> {
    serde_json::from_value(arguments).map_err(|error| {
        HarnessError::InvalidRequest(format!("invalid files {action} arguments: {error}"))
    })
}

fn invoke_in_workspace(executor: &LocalExecutor, workspace: &aros_execution::Workspace, call: &ToolCall) -> Result<ToolResult> {
    let mut arguments = call.arguments.clone();
    let object = arguments
        .as_object_mut()
        .ok_or_else(|| HarnessError::InvalidRequest("files requires an object".into()))?;
    let action = object
        .remove("action")
        .and_then(|v| v.as_str().map(str::to_owned))
        .ok_or_else(|| HarnessError::InvalidRequest("files.action is required".into()))?;
    match action.as_str() {
        "mkdir" => {
            let request: DirectoryCreateRequest = parse_arguments(&action, arguments)?;
            let path = workspace
                .ensure_directory(&request.path)
                .map_err(execution)?;
            let relative = path
                .strip_prefix(workspace.root())
                .expect("workspace directory")
                .to_string_lossy()
                .replace('\\', "/");
            let result = DirectoryEntry {
                path: if relative.is_empty() {
                    ".".into()
                } else {
                    relative
                },
                kind: EntryKind::Directory,
                size_bytes: std::fs::metadata(path)?.len(),
            };
            Ok(tool_value(call, serde_json::to_value(result)?))
        }
        "move" => {
            let mut request: FileMoveRequest = parse_arguments(&action, arguments)?;
            request.command_id = Some(format!("tool-{}", call.tool_call_id));
            Ok(tool_value(
                call,
                operation_view(&executor.move_file_in_workspace(workspace, &request).map_err(execution)?),
            ))
        }
        "delete" => {
            let mut request: FileDeleteRequest = parse_arguments(&action, arguments)?;
            request.command_id = Some(format!("tool-{}", call.tool_call_id));
            Ok(tool_value(
                call,
                operation_view(&executor.delete_file_in_workspace(workspace, &request).map_err(execution)?),
            ))
        }
        "asset" => {
            let request: DirectoryCreateRequest = parse_arguments(&action, arguments)?;
            let asset = workspace
                .file_asset(&request.path)
                .map_err(execution)?;
            let mut result = tool_value(call, json!({"path":request.path,"asset":asset_view(&asset)}));
            result.assets.push(asset);
            Ok(result)
        }
        _ => Err(HarnessError::InvalidRequest(
            format!("files.action must be one of: {}", ACTIONS.join(", ")),
        )),
    }
}

pub(crate) fn operation_view(receipt: &FileOperationReceipt) -> Value {
    let mut value = json!({"operation":receipt.operation,"path":receipt.path,"kind":receipt.kind});
    if let Some(source) = &receipt.source_path { value["source_path"] = json!(source); }
    value
}

fn execution(error: aros_execution::ExecutionError) -> HarnessError {
    HarnessError::Execution(error.to_string())
}

struct CancelRead(std::sync::Arc<std::sync::atomic::AtomicBool>);
impl Drop for CancelRead {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::Release);
    }
}

pub(crate) async fn invoke_async(
    harness: &crate::Harness,
    id: &str,
    call: &ToolCall,
    signal: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> Result<ToolResult> {
    if matches!(call.arguments["action"].as_str(), Some("upload" | "download")) {
        return crate::remote_tool::transfer(harness, id, call).await;
    }
    use std::sync::atomic::Ordering;
    let executor = harness.inner.executor.clone();
    if !matches!(
        call.arguments["action"].as_str(),
        Some("find" | "read_pdf" | "read_document")
    ) {
        let context = harness.blocking_run(id, crate::Harness::tool_context).await?;
        let workspace = executor.workspace().with_write_scope(context.write_scope.as_ref()).map_err(execution)?;
        let call = call.clone();
        return tokio::task::spawn_blocking(move || invoke_in_workspace(&executor, &workspace, &call))
            .await
            .map_err(|e| HarnessError::Execution(e.to_string()))?;
    }
    let mut arguments = call.arguments.clone();
    arguments.as_object_mut().unwrap().remove("action");
    let action = call.arguments["action"].as_str().unwrap().to_owned();
    let _guard = CancelRead(signal.clone());
    let cancelled = signal.clone();
    let run_id = id.to_owned();
    let call_owned = call.clone();
    let mut task = tokio::task::spawn_blocking(move || -> Result<ToolResult> {
        if action == "find" {
            let request: aros_protocol::FileFindRequest = parse_arguments(&action, arguments)?;
            let value = match executor.workspace().find_with_cancel(&request, || cancelled.load(Ordering::Acquire)) {
                Ok(value) => value,
                Err(error) => return Ok(crate::file_tools::filesystem_failure(&call_owned, &request.path, error)),
            };
            Ok(tool_value(&call_owned, serde_json::to_value(value)?))
        } else if action == "read_pdf" {
            let request: aros_protocol::PdfReadRequest = parse_arguments(&action, arguments)?;
            let value = executor
                .read_pdf_with_cancel(
                    &request,
                    Some(&run_id),
                    Some(&call_owned.tool_call_id),
                    || cancelled.load(Ordering::Acquire),
                )
                .map_err(execution)?;
            pdf_result(&call_owned, value)
        } else {
            let request: aros_protocol::DocumentReadRequest = parse_arguments(&action, arguments)?;
            let value = executor
                .read_document_with_cancel(
                    &request,
                    Some(&run_id),
                    Some(&call_owned.tool_call_id),
                    || cancelled.load(Ordering::Acquire),
                )
                .map_err(execution)?;
            document_result(&call_owned, value)
        }
    });
    let result = tokio::select! {
        result = &mut task => result,
        stopped = harness.wait_for_tool_stop(id) => {
            stopped?;
            signal.store(true, Ordering::Release);
            task.await
        }
    };
    result.map_err(|error| HarnessError::Execution(error.to_string()))?
}

fn document_result(call: &ToolCall, value: aros_protocol::DocumentReadResult) -> Result<ToolResult> {
    let mut metadata = serde_json::to_value(&value)?;
    if let Some(original) = &value.original {
        metadata["original"] = asset_view(original);
    }
    if let Some(parser) = metadata["parser"].as_object_mut() {
        for key in ["fingerprint", "profile_fingerprint", "source_sha256", "implementation",
            "package_version", "html_package_version", "source_ranges"] {
            parser.remove(key);
        }
    }
    if let Some(representation) = metadata["representation"].as_object_mut() {
        for key in ["id", "sha256", "path"] { representation.remove(key); }
    }
    if let Some(error) = metadata.get_mut("error") {
        error_view(error);
    }
    let mut result = tool_value(call, metadata);
    result.is_error = !matches!(value.status.as_str(), "ready" | "partial" | "empty");
    if let Some(original) = value.original {
        result.assets.push(original);
    }
    Ok(result)
}

fn pdf_result(call: &ToolCall, value: aros_protocol::PdfReadResult) -> Result<ToolResult> {
    let mut metadata = serde_json::to_value(&value)?;
    if let Some(original) = &value.original {
        metadata["original"] = asset_view(original);
    }
    if let Some(reader) = metadata["reader"].as_object_mut() {
        reader.remove("implementation");
        reader.remove("packages");
    }
    if let Some(error) = metadata.get_mut("error") {
        error_view(error);
    }
    for page in metadata["pages"].as_array_mut().unwrap() {
        if let Some(image) = page["image"].as_object_mut() {
            image.retain(|key, _| matches!(key.as_str(), "media_type" | "size_bytes"));
        }
        for error in page["errors"].as_array_mut().unwrap() {
            error_view(error);
        }
    }
    let mut result = tool_value(call, metadata);
    result.is_error = value
        .pages
        .iter()
        .all(|page| page.image.is_none() && page.text.is_empty());
    if let Some(original) = value.original {
        result.assets.push(original);
    }
    for page in value.pages {
        if let Some(image) = page.image {
            result.content.push(aros_protocol::ContentBlock::Image {
                source: image,
                detail: None,
            });
        }
    }
    Ok(result)
}

fn error_view(value: &mut Value) {
    let Some(error) = value.as_object_mut() else { return };
    let code = error.get("code").cloned();
    let message = error.get("message").cloned();
    if let Some(details) = error.get_mut("details").and_then(Value::as_object_mut) {
        if details.get("code") == code.as_ref() { details.remove("code"); }
        if details.get("message") == message.as_ref() { details.remove("message"); }
        if details.is_empty() { error.remove("details"); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aros_protocol::{AssetRef, ContentBlock, DocumentReadResult, ErrorInfo, PdfPage, PdfReadResult};

    #[test]
    fn restricted_file_actions_expose_only_their_parameters_and_instructions() {
        let projected = spec_for_actions(&["asset", "read_document", "download"]);
        let properties = &projected.input_schema["properties"];
        assert_eq!(properties["action"]["enum"], json!(["asset", "read_document", "download"]));
        for field in ["source", "destination", "recursive", "start_page", "page_count", "dpi", "max_png_bytes", "query", "max_results"] {
            assert!(properties.get(field).is_none(), "{field}");
        }
        for field in ["path", "source_id", "cursor", "offset", "limit", "max_extract_chars", "backend_id", "execution_id", "local_path"] {
            assert!(properties.get(field).is_some(), "{field}");
        }
        let text = serde_json::to_string(&projected).unwrap();
        for unavailable in ["upload", "read_pdf", "mkdir", "delete", "move", "find"] {
            assert!(!text.contains(unavailable), "{unavailable}");
        }
        assert!(properties["local_path"]["description"].as_str().unwrap().starts_with("download:"));
        assert!(properties["source_id"]["description"].as_str().unwrap().starts_with("read_document:"));

        let moving = spec_for_actions(&["move"]);
        let properties = moving.input_schema["properties"].as_object().unwrap();
        assert_eq!(properties.keys().map(String::as_str).collect::<Vec<_>>(), ["action", "destination", "source"]);
        assert!(moving.description.contains("without overwrite"));
        let pdf = spec_for_actions(&["read_pdf"]);
        assert!(pdf.input_schema["properties"].get("cursor").is_none());
        assert!(pdf.input_schema["properties"].get("limit").is_none());
        assert!(!serde_json::to_string(&pdf).unwrap().contains("read_document"));
        let find = spec_for_actions(&["find"]);
        assert_eq!(find.input_schema["properties"].as_object().unwrap().keys()
            .map(String::as_str).collect::<Vec<_>>(),
            ["action", "case_sensitive", "include_hidden", "max_results", "path", "query", "respect_ignore"]);
        assert!(!find.description.contains("read_document"));

        let temporary = tempfile::tempdir().unwrap();
        let executor = LocalExecutor::open(temporary.path().join("workspace"), temporary.path().join("execution")).unwrap();
        let call = ToolCall { tool_call_id: "unknown-file-action".into(), name: "files".into(),
            arguments: json!({"action":"read-pdf"}), ..Default::default() };
        let error = invoke_in_workspace(&executor, executor.workspace(), &call).unwrap_err().to_string();
        for action in spec().input_schema["properties"]["action"]["enum"].as_array().unwrap() {
            assert!(error.contains(action.as_str().unwrap()), "{action}");
        }
    }

    #[test]
    fn file_read_errors_remove_only_identical_detail_fields() {
        let call = ToolCall { tool_call_id: "failed-read".into(), name: "files".into(), ..Default::default() };
        let failure = ErrorInfo {
            code: "dependency_missing".into(), message: "Reader unavailable".into(),
            details: serde_json::from_value(json!({"code":"dependency_missing", "message":"Reader unavailable",
                "dependency":"pypdfium2", "page_number":7})).unwrap(), ..Default::default()
        };
        let results = [
            document_result(&call, DocumentReadResult { execution_id: "document-execution".into(),
                status:"parse_failed".into(), error:Some(failure.clone()), ..Default::default() }).unwrap(),
            pdf_result(&call, PdfReadResult { execution_id: "pdf-execution".into(),
                status:"dependency_missing".into(), error:Some(failure),
                missing_dependencies: vec!["pypdfium2".into()],
                reader: serde_json::from_value(json!({"implementation":"1", "packages":{"pypdfium2":"5.15.2"},
                    "backend":"pypdfium2"})).unwrap(),
                pages: vec![PdfPage { page_number:7, errors:vec![ErrorInfo {
                    code:"page_render_failed".into(), message:"Page render failed".into(),
                    details:serde_json::from_value(json!({"code":"backend_failure", "message":"Native failure context",
                        "page_number":7, "representation_id":"original-representation"})).unwrap(), ..Default::default()
                }], ..Default::default() }], ..Default::default() }).unwrap(),
        ];
        for result in results {
            assert!(result.is_error);
            assert_eq!(result.tool_call_id, "failed-read");
            let ContentBlock::Text { text } = &result.content[0] else { panic!("error metadata") };
            let metadata: Value = serde_json::from_str(text).unwrap();
            assert_eq!(metadata["error"]["code"], "dependency_missing");
            assert_eq!(metadata["error"]["message"], "Reader unavailable");
            assert_eq!(metadata["error"]["details"], json!({"dependency":"pypdfium2", "page_number":7}));
            if metadata["execution_id"] == "pdf-execution" {
                assert_eq!(metadata["reader"], json!({"backend":"pypdfium2"}));
                assert_eq!(metadata["missing_dependencies"], json!(["pypdfium2"]));
                assert_eq!(metadata["pages"][0]["page_number"], 7);
                assert_eq!(metadata["pages"][0]["errors"][0]["details"], json!({"code":"backend_failure",
                    "message":"Native failure context", "page_number":7, "representation_id":"original-representation"}));
            } else {
                assert_eq!(metadata["execution_id"], "document-execution");
            }
        }
        let mut error = json!({"code":"pdf_open_failed", "message":"PDF open failed",
            "details":{"code":"pdf_open_failed", "message":"PDF open failed"}});
        error_view(&mut error);
        assert_eq!(error, json!({"code":"pdf_open_failed", "message":"PDF open failed"}));
    }

    #[test]
    fn file_operations_keep_legacy_conditions_out_of_new_model_requests() {
        assert!(spec().input_schema["properties"].get("expected_sha256").is_none());
        let temporary = tempfile::tempdir().unwrap();
        let executor = LocalExecutor::open(
            temporary.path().join("workspace"), temporary.path().join("execution")).unwrap();
        let workspace = executor.workspace();
        let first = workspace.write("original.txt", b"original", None).unwrap();
        workspace.write("original.txt", b"updated", None).unwrap();
        for (action, arguments) in [
            ("move", json!({"source":"original.txt", "destination":"moved.txt", "expected_sha256":first.sha256})),
            ("delete", json!({"path":"original.txt", "expected_sha256":first.sha256})),
        ] {
            let mut arguments = arguments;
            arguments["action"] = action.into();
            let call = ToolCall { tool_call_id: action.into(), name:"files".into(), arguments, ..Default::default() };
            assert!(invoke_in_workspace(&executor, workspace, &call).is_err());
            assert_eq!(workspace.read_text("original.txt", 0, 100).unwrap().text, "updated");
        }
        let call = ToolCall { tool_call_id:"new-move".into(), name:"files".into(),
            arguments:json!({"action":"move", "source":"original.txt", "destination":"moved.txt"}),
            ..Default::default() };
        assert!(!invoke_in_workspace(&executor, workspace, &call).unwrap().is_error);
        assert_eq!(workspace.read_text("moved.txt", 0, 100).unwrap().text, "updated");
    }

    #[test]
    fn document_and_pdf_text_keep_paging_while_assets_keep_complete_identity() {
        let original = AssetRef {
            asset_id: "original-asset".into(), uri: "workspace:///paper.pdf".into(),
            media_type: "application/pdf".into(), sha256: Some("a".repeat(64)), size_bytes: Some(8192),
        };
        let page_image = AssetRef {
            asset_id: "page-asset".into(), uri: "data:image/png;base64,cGFnZQ==".into(),
            media_type: "image/png".into(), sha256: Some("b".repeat(64)), size_bytes: Some(4),
        };
        let call = ToolCall { tool_call_id: "read-source".into(), name: "files".into(), ..Default::default() };
        let pdf = pdf_result(&call, PdfReadResult {
            execution_id: "pdf-execution".into(), status: "partial".into(), path: Some("paper.pdf".into()), source_id: Some("fixed-source".into()),
            original: Some(original.clone()), total_pages: Some(4), next_page: Some(3),
            pages: vec![PdfPage { page_number: 2, text: "Page text".into(), image: Some(page_image.clone()),
                width: Some(600), height: Some(800), ..Default::default() }],
            coverage: serde_json::from_value(json!({"selected_pages":[2]})).unwrap(),
            reader: serde_json::from_value(json!({"backend":"pypdfium2", "implementation":"1",
                "packages":{"pypdfium2":"5.15.2","Pillow":"13.0.0"}})).unwrap(),
            ..Default::default()
        }).unwrap();
        let ContentBlock::Text { text } = &pdf.content[0] else { panic!("PDF metadata") };
        let metadata: Value = serde_json::from_str(text).unwrap();
        assert_eq!(metadata["execution_id"], "pdf-execution");
        assert_eq!(metadata["path"], "paper.pdf");
        assert_eq!(metadata["reader"], json!({"backend":"pypdfium2"}));
        assert_eq!(metadata["source_id"], "fixed-source");
        assert_eq!(metadata["next_page"], 3);
        assert_eq!(metadata["total_pages"], 4);
        assert_eq!(metadata["pages"][0]["text"], "Page text");
        assert_eq!(metadata["pages"][0]["width"], 600);
        assert_eq!(metadata["coverage"]["selected_pages"], json!([2]));
        assert_eq!(metadata["original"]["path"], "paper.pdf");
        assert_eq!(metadata["pages"][0]["image"], json!({"media_type":"image/png","size_bytes":4}));
        assert!(!text.contains("asset_id") && !text.contains("sha256"));
        assert_eq!(pdf.assets, vec![original.clone()]);
        assert!(matches!(&pdf.content[1], ContentBlock::Image { source, .. } if source == &page_image));
        assert!(!pdf.is_error);

        let document = document_result(&call, DocumentReadResult {
            execution_id: "document-execution".into(), status: "partial".into(), path:Some("paper.pdf".into()),
            source_id: Some("fixed-document".into()), original: Some(original.clone()),
            text: "User text with sha256 and asset_id".into(), offset: 10, next_offset: Some(30),
            next_cursor: Some("fixed-parser-cursor".into()),
            units: vec![serde_json::from_value(json!({"sha256":"user annotation","asset_id":"user label",
                "source_ranges":[2,3], "representation_id":"author representation"})).unwrap()],
            parser: serde_json::from_value(json!({"format":"pdf","fingerprint":"parser-version",
                "profile_fingerprint":"profile","source_sha256":"source-digest","implementation":"3",
                "source_ranges":1})).unwrap(),
            representation: serde_json::from_value(json!({"id":"parsed-version","sha256":"representation-version",
                "media_type":"text/plain; charset=utf-8","size_bytes":130})).unwrap(),
            coverage: serde_json::from_value(json!({"selected_pages":[2],"sha256":"author coverage label"})).unwrap(),
            ..Default::default()
        }).unwrap();
        let ContentBlock::Text { text } = &document.content[0] else { panic!("document metadata") };
        let metadata: Value = serde_json::from_str(text).unwrap();
        assert_eq!(metadata["execution_id"], "document-execution");
        assert_eq!(metadata["path"], "paper.pdf");
        assert_eq!(metadata["text"], "User text with sha256 and asset_id");
        assert_eq!(metadata["units"][0], json!({"sha256":"user annotation","asset_id":"user label",
            "source_ranges":[2,3], "representation_id":"author representation"}));
        assert_eq!(metadata["parser"], json!({"format":"pdf"}));
        assert_eq!(metadata["representation"], json!({"media_type":"text/plain; charset=utf-8","size_bytes":130}));
        assert_eq!(metadata["coverage"]["sha256"], "author coverage label");
        assert_eq!(metadata["next_offset"], 30);
        assert_eq!(metadata["next_cursor"], "fixed-parser-cursor");
        assert_eq!(metadata["source_id"], "fixed-document");
        assert!(metadata["original"].get("sha256").is_none());
        assert!(metadata["original"].get("asset_id").is_none());
        assert_eq!(document.assets, vec![original]);
        assert!(!document.is_error);
    }

    #[test]
    fn file_lifecycle_defaults_hide_recovery_fields_and_legacy_checks_still_apply() {
        let defaults = crate::tools::default_tools().into_iter().find(|tool| tool.name == "files").unwrap();
        assert!(defaults.input_schema["properties"].get("expected_sha256").is_none());
        assert!(spec().input_schema["properties"].get("expected_sha256").is_none());
        let temporary = tempfile::tempdir().unwrap();
        let executor = LocalExecutor::open(temporary.path().join("workspace"), temporary.path().join("state")).unwrap();
        let receipt = executor.workspace().write("source.bin", b"science", None).unwrap();
        let call = ToolCall { tool_call_id: "move-science".into(), name: "files".into(),
            arguments: json!({"action":"move","source":"source.bin","destination":"result.bin","expected_sha256":receipt.sha256}),
            ..Default::default() };
        let result = invoke_in_workspace(&executor, executor.workspace(), &call).unwrap();
        let ContentBlock::Text { text } = &result.content[0] else { panic!("operation result") };
        assert_eq!(serde_json::from_str::<Value>(text).unwrap(),
            json!({"operation":"move","path":"result.bin","source_path":"source.bin","kind":"file"}));
        let full = executor.move_file(&FileMoveRequest { command_id:Some("tool-move-science".into()),
            source:"source.bin".into(), destination:"result.bin".into(), expected_sha256:Some(receipt.sha256.clone()) }).unwrap();
        assert_eq!(full.sha256.as_deref(), Some(receipt.sha256.as_str()));
        assert_eq!(full.command_id.as_deref(), Some("tool-move-science"));
        assert_eq!(std::fs::read(executor.workspace().root().join("result.bin")).unwrap(), b"science");
    }
}
