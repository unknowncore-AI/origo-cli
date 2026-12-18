//! Text pages and original source locators from the research-owned document
//! parser. Source/representation caching stays in that parser, not a new store.
use crate::{
    document_worker::ReadWorker, storage, ExecutionError, LocalExecutor, Result, Workspace,
};
use aros_protocol::{AssetRef, DocumentReadRequest, DocumentReadResult, ErrorInfo};
use serde_json::{json, Value};
use std::{collections::BTreeMap, path::Path};

impl LocalExecutor {
    pub fn read_document(&self, request: &DocumentReadRequest) -> Result<DocumentReadResult> {
        self.read_document_with_cancel(request, None, None, || false)
    }
    pub fn read_document_with_cancel(
        &self,
        request: &DocumentReadRequest,
        run_id: Option<&str>,
        tool_call_id: Option<&str>,
        cancelled: impl Fn() -> bool,
    ) -> Result<DocumentReadResult> {
        self.read_document_in_workspace_with_cancel(
            self.workspace(),
            request,
            run_id,
            tool_call_id,
            cancelled,
        )
    }
    pub fn read_document_in_workspace_with_cancel(
        &self,
        workspace: &Workspace,
        request: &DocumentReadRequest,
        run_id: Option<&str>,
        tool_call_id: Option<&str>,
        cancelled: impl Fn() -> bool,
    ) -> Result<DocumentReadResult> {
        validate(request)?;
        let output = self.document_output(workspace, "document-previews")?;
        let source = request
            .path
            .as_deref()
            .map(|path| workspace.resolve_existing(path))
            .transpose()?;
        if let Some(path) = &source {
            storage::open_regular(path)?;
        }
        let input = json!({"source_path":source,"source_id":request.source_id,"cursor":request.cursor,"output_dir":output,
            "offset":request.offset,"limit":request.limit,"max_source_bytes":request.max_source_bytes,
            "max_extract_chars":request.max_extract_chars,"max_extract_units":request.max_extract_units,"timeout":request.timeout_ms as f64/1000.0});
        let response = self.run_document_worker(
            ReadWorker {
                module: "document",
                input,
                output_directory: output.clone(),
                max_output: 8 * 1024 * 1024,
                timeout_ms: request.timeout_ms,
                run_id,
                tool_call_id,
            },
            cancelled,
        )?;
        let value = response.value;
        let mut result = DocumentReadResult {
            execution_id: response.execution_id,
            status: value["status"].as_str().unwrap_or("reader_failed").into(),
            source_id: value["source"]["id"].as_str().map(str::to_owned),
            source_reused: value["source_reused"].as_bool().unwrap_or(false),
            parse_reused: value["parse_reused"].as_bool().unwrap_or(false),
            parser: object(&value["parser"]),
            title: value["title"].as_str().map(str::to_owned),
            text: value["text"].as_str().unwrap_or("").into(),
            units: value["units"]
                .as_array()
                .into_iter()
                .flatten()
                .map(object)
                .collect(),
            offset: value["offset"].as_u64().unwrap_or(request.offset),
            next_offset: value["next_offset"].as_u64(),
            next_cursor: value["next_cursor"].as_str().map(str::to_owned),
            total_bytes: value["total_bytes"].as_u64(),
            representation: object(&value["representation"]),
            coverage: object(&value["coverage"]),
            error: value.get("error").filter(|e| !e.is_null()).map(error),
            ..Default::default()
        };
        result.representation.remove("path");
        if let Some(id) = &result.source_id {
            let expected = output.join(".document-sources").join(format!("{id}.bin"));
            if value["source"]["path"].as_str().map(Path::new) != Some(expected.as_path()) {
                result.source_id = None;
            }
        }
        if let Some(original) = value["source"]["original_path"].as_str() {
            let relative = Path::new(original)
                .strip_prefix(workspace.root())
                .map_err(|_| invalid("document source is outside this workspace"))?;
            let path = crate::filesystem::checked_relative(&relative.to_string_lossy())?
                .to_string_lossy()
                .replace('\\', "/");
            if let Some(digest) = value["source"]["sha256"].as_str() {
                result.original = Some(AssetRef {
                    asset_id: format!("workspace:{digest}"),
                    uri: crate::workspace_uri(&path),
                    media_type: value["source"]["media_type"]
                        .as_str()
                        .unwrap_or("application/octet-stream")
                        .into(),
                    sha256: Some(digest.into()),
                    size_bytes: value["source"]["size_bytes"].as_u64(),
                });
            }
            result.path = Some(path);
        }
        Ok(result)
    }
}

fn validate(request: &DocumentReadRequest) -> Result<()> {
    if [
        request.path.is_some(),
        request.source_id.is_some(),
        request.cursor.is_some(),
    ]
    .into_iter()
    .filter(|yes| *yes)
    .count()
        != 1
    {
        return Err(invalid("provide exactly one of path, source_id or cursor"));
    }
    if request.source_id.as_ref().is_some_and(|id| {
        uuid::Uuid::parse_str(id)
            .map(|value| value.to_string() != *id)
            .unwrap_or(true)
    }) {
        return Err(invalid("invalid document source_id"));
    }
    for (name, value, lo, hi) in [
        ("offset", request.offset, 0, 2147483647),
        ("limit", request.limit, 4, 1048576),
        ("max_source_bytes", request.max_source_bytes, 1, 1073741824),
        ("max_extract_chars", request.max_extract_chars, 1, 64000000),
        ("max_extract_units", request.max_extract_units, 1, 100000),
        ("timeout_ms", request.timeout_ms, 1, 300000),
    ] {
        if !(lo..=hi).contains(&value) {
            return Err(invalid(&format!("{name} must be between {lo} and {hi}")));
        }
    }
    Ok(())
}
fn invalid(message: &str) -> ExecutionError {
    std::io::Error::new(std::io::ErrorKind::InvalidInput, message).into()
}
fn object(value: &Value) -> BTreeMap<String, Value> {
    value
        .as_object()
        .map(|v| v.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default()
}
fn error(value: &Value) -> ErrorInfo {
    let code = value["code"].as_str().unwrap_or("document_read_failed");
    ErrorInfo {
        code: code.into(),
        message: value["message"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| code.replace('_', " ")),
        details: object(value),
        ..Default::default()
    }
}
