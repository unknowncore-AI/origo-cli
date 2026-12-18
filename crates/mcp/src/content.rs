use crate::{McpError, McpReceipt, Result};
use aros_protocol::{AssetRef, ContentBlock, ToolResult};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

/// MCP's original result, annotations, structuredContent and extension fields
/// remain in its receipt. Common media blocks are projected without losing the
/// original bytes; no foreign provider-native blocks are injected into models.
pub fn tool_result(receipt: &McpReceipt, tool_call_id: &str) -> Result<ToolResult> {
    let mut result = ToolResult {
        tool_call_id: tool_call_id.into(),
        ..Default::default()
    };
    let Some(raw) = receipt.result.as_ref() else {
        result.is_error = receipt.error.is_some()
            || matches!(receipt.status.as_str(), "failed" | "cancelled" | "unknown" | "completed");
        result.content.push(ContentBlock::Text {
            text: observation(receipt).to_string(),
        });
        return Ok(result);
    };
    result.is_error = raw.get("isError").and_then(Value::as_bool).unwrap_or(false)
        || matches!(receipt.status.as_str(), "failed" | "cancelled" | "unknown");
    let projected = if let Some(content) = raw.get("content").and_then(Value::as_array) {
        for block in content {
            project(block, &mut result)?;
        }
        Some("content")
    } else if let Some(contents) = raw.get("contents").and_then(Value::as_array) {
        for resource in contents {
            project_resource(resource, &mut result)?;
        }
        Some("contents")
    } else {
        result.content.push(ContentBlock::Text {
            text: serde_json::to_string(raw)?,
        });
        None
    };
    if let Some(projected) = projected {
        if let Some(structured) = raw.get("structuredContent") {
            result.content.push(ContentBlock::Text { text: serde_json::to_string(structured)? });
        }
        // Only consume fields projected above. Service-authored metadata and
        // extension fields keep their exact keys and values, including hashes.
        let mut consumed = vec![projected, "structuredContent", "isError"];
        if raw["resultType"] == "complete" { consumed.push("resultType"); }
        project_fields(raw, &consumed, &mut result)?;
    }
    if result.content.is_empty() {
        result.content.push(ContentBlock::Text {
            text: serde_json::to_string(raw)?,
        });
    }
    if receipt.error.is_some() || receipt.status != "completed" {
        result.content.push(ContentBlock::Text { text: observation(receipt).to_string() });
    }
    Ok(result)
}

fn observation(receipt: &McpReceipt) -> Value {
    let mut value = json!({"invocation_id":receipt.invocation_id,"status":receipt.status});
    if let Some(task_id) = &receipt.task_id { value["task_id"] = json!(task_id); }
    if let Some(task) = &receipt.task { value["task"] = task.clone(); }
    if let Some(error) = &receipt.error { value["error"] = json!(error); }
    value
}

fn project_fields(value: &Value, consumed: &[&str], result: &mut ToolResult) -> Result<()> {
    if let Some(object) = value.as_object() {
        let fields: serde_json::Map<String, Value> = object.iter()
            .filter(|(key, _)| !consumed.contains(&key.as_str()))
            .map(|(key, value)| (key.clone(), value.clone())).collect();
        if !fields.is_empty() {
            result.content.push(ContentBlock::Text { text: serde_json::to_string(&fields)? });
        }
    }
    Ok(())
}
fn project(block: &Value, result: &mut ToolResult) -> Result<()> {
    match block.get("type").and_then(Value::as_str) {
        Some("text") => result.content.push(ContentBlock::Text {
            text: block
                .get("text")
                .and_then(Value::as_str)
                .ok_or_else(|| McpError::Protocol("MCP text content is missing text".into()))?
                .into(),
        }),
        Some("image" | "audio") => {
            let source = inline_asset(
                block
                    .get("data")
                    .and_then(Value::as_str)
                    .ok_or_else(|| McpError::Protocol("media content omitted data".into()))?,
                block
                    .get("mimeType")
                    .and_then(Value::as_str)
                    .unwrap_or("application/octet-stream"),
            )?;
            result.assets.push(source.clone());
            result.content.push(if block["type"] == "image" {
                ContentBlock::Image {
                    source,
                    detail: None,
                }
            } else {
                ContentBlock::Audio {
                    source,
                    transcript: None,
                }
            });
        }
        Some("resource") => project_resource(&block["resource"], result)?,
        Some("resource_link") => result.content.push(ContentBlock::Text {
            text: serde_json::to_string(block)?,
        }),
        _ => result.content.push(ContentBlock::Text {
            text: serde_json::to_string(block)?,
        }),
    }
    match block["type"].as_str() {
        Some("text") => project_fields(block, &["type", "text"], result)?,
        Some("image" | "audio") => project_fields(block, &["type", "data", "mimeType"], result)?,
        Some("resource") => project_fields(block, &["type", "resource"], result)?,
        _ => {},
    }
    Ok(())
}
fn project_resource(resource: &Value, result: &mut ToolResult) -> Result<()> {
    if let Some(text) = resource.get("text").and_then(Value::as_str) {
        result.content.push(ContentBlock::Text {
            text: format!("{}\n{}", resource["uri"].as_str().unwrap_or(""), text),
        });
    } else if let Some(blob) = resource.get("blob").and_then(Value::as_str) {
        let source = inline_asset(
            blob,
            resource["mimeType"]
                .as_str()
                .unwrap_or("application/octet-stream"),
        )?;
        result.assets.push(source.clone());
        result
            .content
            .push(if source.media_type.starts_with("image/") {
                ContentBlock::Image {
                    source,
                    detail: None,
                }
            } else if source.media_type.starts_with("audio/") {
                ContentBlock::Audio {
                    source,
                    transcript: None,
                }
            } else {
                ContentBlock::File { source }
            });
    } else {
        result.content.push(ContentBlock::Text {
            text: serde_json::to_string(resource)?,
        });
    }
    if resource.get("text").and_then(Value::as_str).is_some() {
        project_fields(resource, &["uri", "mimeType", "text"], result)?;
    } else if resource.get("blob").and_then(Value::as_str).is_some() {
        // The native media block addresses inline bytes. Retain the service's
        // original resource URI as a separate source locator.
        project_fields(resource, &["mimeType", "blob"], result)?;
    }
    Ok(())
}
fn inline_asset(data: &str, media_type: &str) -> Result<AssetRef> {
    use base64::Engine;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|_| McpError::Protocol("invalid MCP media base64".into()))?;
    if media_type.contains([',', ';', '\r', '\n']) {
        return Err(McpError::Protocol("invalid MCP media type".into()));
    }
    let digest = format!("{:x}", Sha256::digest(&bytes));
    Ok(AssetRef {
        asset_id: format!("mcp:{digest}"),
        uri: format!("data:{media_type};base64,{data}"),
        media_type: media_type.into(),
        sha256: Some(digest),
        size_bytes: Some(bytes.len() as u64),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(result: &ToolResult) -> Vec<&str> {
        result.content.iter().filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()), _ => None,
        }).collect()
    }

    #[test]
    fn ordinary_success_has_no_runtime_footer_and_author_fields_survive() {
        let mut receipt = McpReceipt { invocation_id:"internal-invocation".into(), run_id:Some("internal-run".into()),
            tool_call_id:Some("internal-call".into()), status:"completed".into(),
            result:Some(json!({"content":[{"type":"text","text":"Scientific result"}]})), ..Default::default() };
        let result = tool_result(&receipt, "call").unwrap();
        assert_eq!(texts(&result), vec!["Scientific result"]);
        receipt.result = Some(json!({"content":[{"type":"text","text":"Scientific sha256",
            "annotations":{"priority":0.7},"sha256":"author block hash"}],
            "structuredContent":{"run_id":"author run","sha256":"scientific digest"},
            "_meta":{"source":"author source"},"asset_id":"author label"}));
        let original = receipt.clone();
        let result = tool_result(&receipt, "call").unwrap();
        let text = texts(&result).join("\n");
        for author in ["Scientific sha256", "author block hash", "scientific digest", "author source", "author label", "author run"] {
            assert!(text.contains(author), "missing {author}: {text}");
        }
        for internal in ["internal-invocation", "internal-run", "internal-call", "mcp_receipt"] {
            assert!(!text.contains(internal), "unexpected bookkeeping {internal}");
        }
        assert_eq!(receipt, original);
    }

    #[test]
    fn failed_and_pending_results_keep_their_original_errors_and_handles() {
        let receipt = McpReceipt { invocation_id:"existing-task".into(), status:"task".into(),
            task_id:Some("remote-task".into()), task:Some(json!({"status":"working"})), ..Default::default() };
        let result = tool_result(&receipt, "call").unwrap();
        assert!(!result.is_error);
        let value: Value = serde_json::from_str(texts(&result)[0]).unwrap();
        assert_eq!(value["invocation_id"], "existing-task");
        assert_eq!(value["task_id"], "remote-task");
        let failure = McpReceipt { status:"failed".into(), result:Some(json!({"content":[{"type":"text","text":"Service result before failure"}]})),
            error:Some(aros_protocol::ErrorInfo { code:"parse_failed".into(), message:"Original service error".into(),
                ..Default::default() }), ..receipt };
        let result = tool_result(&failure, "call").unwrap();
        assert!(result.is_error);
        let text = texts(&result).join("\n");
        assert!(text.contains("Original service error") && text.contains("existing-task") && text.contains("Service result before failure"));
    }

    #[test]
    fn embedded_binary_resource_keeps_its_author_source_locator() {
        let receipt = McpReceipt { status:"completed".into(), result:Some(json!({"contents":[{
            "uri":"science://original-measurement","mimeType":"application/octet-stream",
            "blob":"c2NpZW5jZQ==","sha256":"author supplied evidence"}]})), ..Default::default() };
        let result = tool_result(&receipt, "call").unwrap();
        assert!(matches!(&result.content[0], ContentBlock::File { source } if source.uri == "data:application/octet-stream;base64,c2NpZW5jZQ=="));
        let fields: Value = serde_json::from_str(texts(&result)[0]).unwrap();
        assert_eq!(fields["uri"], "science://original-measurement");
        assert_eq!(fields["sha256"], "author supplied evidence");
        assert_eq!(receipt.result.as_ref().unwrap()["contents"][0]["uri"], fields["uri"]);
    }
}
