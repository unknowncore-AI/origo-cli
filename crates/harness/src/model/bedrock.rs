//! Native Amazon Bedrock Converse projection. Transport authentication and
//! request/attempt lifetimes stay in ModelClient and Harness.
use super::{failure, ModelReply};
use crate::{HarnessError, Result};
use aros_protocol::{ContentBlock, Message, MessageRole, ModelConfig, RunSpec, ToolCall, Usage};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

pub(super) const PROVIDER: &str = "bedrock_converse";
pub(super) fn endpoint(model: &ModelConfig, stream: bool) -> Result<reqwest::Url> {
    let mut url = reqwest::Url::parse(&model.base_url)
        .map_err(|_| HarnessError::Configuration("invalid Bedrock base_url".into()))?;
    let path = url.path().trim_end_matches('/');
    let root = if path.ends_with("/converse") || path.ends_with("/converse-stream") {
        path.rsplit_once("/model/")
            .map(|(root, _)| root)
            .ok_or_else(|| {
                HarnessError::Configuration("Bedrock action URL requires /model/<modelId>".into())
            })?
    } else {
        path
    };
    let root = root.to_owned();
    url.set_path(&root);
    if model.model.trim().is_empty() || model.model.chars().any(char::is_control) {
        return Err(HarnessError::Configuration(
            "Bedrock model ID or inference-profile ARN is required".into(),
        ));
    }
    url.path_segments_mut()
        .map_err(|_| {
            HarnessError::Configuration("Bedrock base_url cannot contain path segments".into())
        })?
        .pop_if_empty()
        .push("model")
        .push(&model.model)
        .push(if stream {
            "converse-stream"
        } else {
            "converse"
        });
    Ok(url)
}

fn unsupported(message: &str) -> HarnessError {
    HarnessError::UnsupportedContent(message.into())
}
fn asset(source: &aros_protocol::AssetRef, image: bool) -> Result<Value> {
    let format = match source.media_type.as_str() {
        "image/png" if image => "png",
        "image/jpeg" if image => "jpeg",
        "image/gif" if image => "gif",
        "image/webp" if image => "webp",
        "application/pdf" if !image => "pdf",
        "text/plain" if !image => "txt",
        "text/markdown" if !image => "md",
        "text/csv" if !image => "csv",
        "text/html" if !image => "html",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" if !image => "docx",
        _ => return Err(unsupported(
            "Bedrock asset media type needs a supported image/document format or a native content block",
        )),
    };
    let input = if source.uri.starts_with("s3://") {
        json!({"s3Location":{"uri":source.uri}})
    } else {
        let (prefix, bytes) = source.uri.split_once(',').ok_or_else(|| {
            unsupported("Bedrock images/documents require a base64 data URL or s3:// asset; read a bounded local asset first")
        })?;
        if prefix != format!("data:{};base64", source.media_type) {
            return Err(unsupported(
                "Bedrock asset must use a base64 data URL matching its media type",
            ));
        }
        json!({"bytes":bytes})
    };
    Ok(if image {
        json!({"image":{"format":format,"source":input}})
    } else {
        json!({"document":{"format":format,"name":"research-document","source":input}})
    })
}
fn content(block: &ContentBlock) -> Result<Value> {
    match block {
        ContentBlock::Text { text } => Ok(json!({"text":text})),
        ContentBlock::Image { source, .. } => asset(source, true),
        ContentBlock::File { source } => asset(source, false),
        ContentBlock::Native { provider, data } if provider == PROVIDER && data.is_object() => {
            Ok(data.clone())
        }
        ContentBlock::Native { .. } => Err(unsupported(
            "native content belongs to another provider; preserve it on its compatible route",
        )),
        ContentBlock::Audio { .. } => Err(unsupported(
            "use a Bedrock-native audio block for a model that supports that format",
        )),
    }
}

pub(super) fn request_body(spec: &RunSpec, messages: &[Message], tools: &[aros_protocol::ToolSpec]) -> Result<Value> {
    endpoint(&spec.model, false)?;
    // AWS supports status only on selected models. The caller selects that
    // capability explicitly; a model ID/ARN does not reliably identify it.
    let tool_result_status = spec
        .model
        .provider_options
        .get("tool_result_status")
        .map(|value| {
            value.as_bool().ok_or_else(|| {
                HarnessError::Configuration(
                    "provider_options.tool_result_status must be boolean".into(),
                )
            })
        })
        .transpose()?
        .unwrap_or(false);
    let mut body: Map<String, Value> = spec.model.extra_body.clone().into_iter().collect();
    for key in ["model", "modelId", "messages", "system", "stream"] {
        if body.contains_key(key) {
            return Err(HarnessError::InvalidRequest(format!(
                "extra_body must not replace harness-owned field {key}"
            )));
        }
    }
    let mut config = body.remove("inferenceConfig").unwrap_or(json!({}));
    let config_map = config
        .as_object_mut()
        .ok_or_else(|| HarnessError::InvalidRequest("inferenceConfig must be an object".into()))?;
    if let Some(limit) = spec.model.max_output_tokens {
        config_map.entry("maxTokens").or_insert(json!(limit));
    }
    if let Some(temperature) = spec.model.temperature {
        config_map
            .entry("temperature")
            .or_insert(json!(temperature));
    }
    if !config_map.is_empty() {
        body.insert("inferenceConfig".into(), config);
    }
    let mut tool_config = body.remove("toolConfig").unwrap_or(json!({}));
    let tool_map = tool_config
        .as_object_mut()
        .ok_or_else(|| HarnessError::InvalidRequest("toolConfig must be an object".into()))?;
    if tool_map.contains_key("tools") {
        return Err(HarnessError::InvalidRequest(
            "toolConfig.tools is owned by the Harness".into(),
        ));
    }
    if !tools.is_empty() {
        let tools: Vec<_> = tools.iter()
            .map(|tool| {
                json!({"toolSpec": {
                    "name": tool.name,
                    "description": tool.description,
                    "inputSchema": {"json": tool.input_schema}
                }})
            })
            .collect();
        tool_map.insert("tools".into(), tools.into());
    }
    if !tool_map.is_empty() {
        body.insert("toolConfig".into(), tool_config);
    }
    let ids: BTreeMap<_, _> = messages
        .iter()
        .flat_map(|m| &m.tool_calls)
        .map(|call| {
            (
                call.tool_call_id.as_str(),
                call.provider_call_id
                    .as_deref()
                    .unwrap_or(&call.tool_call_id),
            )
        })
        .collect();
    let mut system = Vec::new();
    let mut conversation: Vec<Value> = Vec::new();
    for message in messages {
        if matches!(message.role, MessageRole::System | MessageRole::Developer) {
            if !conversation.is_empty() {
                return Err(unsupported(
                    "mid-conversation instructions cannot be moved to the Bedrock system prompt",
                ));
            }
            for block in &message.content {
                let block = content(block)?;
                if !(block.get("text").is_some()
                    || block.get("cachePoint").is_some()
                    || block.get("guardContent").is_some())
                {
                    return Err(unsupported(
                        "Bedrock system content requires text, guardContent or cachePoint",
                    ));
                }
                system.push(block);
            }
            continue;
        }
        let (role, mut blocks) = if message.role == MessageRole::Tool {
            let id = message
                .tool_call_id
                .as_deref()
                .and_then(|id| ids.get(id))
                .ok_or_else(|| {
                    HarnessError::InvalidRequest(
                        "tool result must reference an assistant tool call".into(),
                    )
                })?;
            let mut blocks = message
                .content
                .iter()
                .map(content)
                .collect::<Result<Vec<_>>>()?;
            if blocks.is_empty() {
                blocks.push(json!({"text":""}));
            }
            let is_error = message.provider_extensions.get("is_error") == Some(&Value::Bool(true));
            if is_error && !tool_result_status {
                blocks.insert(0, json!({"text":"Tool execution reported an error."}));
            }
            let mut result = json!({"toolUseId":id,"content":blocks});
            if tool_result_status {
                result["status"] = json!(if is_error { "error" } else { "success" });
            }
            ("user", vec![json!({"toolResult":result})])
        } else {
            let mut blocks = message
                .content
                .iter()
                .map(content)
                .collect::<Result<Vec<_>>>()?;
            let native_ids: BTreeSet<String> = blocks
                .iter()
                .filter_map(|b| b["toolUse"]["toolUseId"].as_str().map(str::to_owned))
                .collect();
            for call in &message.tool_calls {
                let id = call
                    .provider_call_id
                    .as_deref()
                    .unwrap_or(&call.tool_call_id);
                if !native_ids.contains(id) {
                    blocks.push(
                        json!({"toolUse":{"toolUseId":id,"name":call.name,"input":call.arguments}}),
                    );
                }
            }
            (
                if message.role == MessageRole::Assistant {
                    "assistant"
                } else {
                    "user"
                },
                blocks,
            )
        };
        if conversation.last().is_some_and(|last| last["role"] == role) {
            conversation.last_mut().unwrap()["content"]
                .as_array_mut()
                .unwrap()
                .append(&mut blocks);
        } else {
            conversation.push(json!({"role":role,"content":blocks}));
        }
    }
    if !system.is_empty() {
        body.insert("system".into(), json!(system));
    }
    body.insert("messages".into(), json!(conversation));
    Ok(Value::Object(body))
}

pub(super) fn parse_response(raw: Value) -> Result<ModelReply> {
    let native = &raw["output"]["message"];
    if native["role"] != "assistant" {
        return Err(failure::model(
            "invalid_response",
            "Bedrock response has no assistant message",
            false,
        ));
    }
    let blocks = native["content"].as_array().ok_or_else(|| {
        failure::model(
            "invalid_response",
            "Bedrock message has no content array",
            false,
        )
    })?;
    let mut content = Vec::new();
    let mut calls = Vec::new();
    let mut ids = BTreeSet::new();
    for block in blocks {
        if let Some(tool) = block.get("toolUse") {
            let id = tool["toolUseId"]
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    failure::model("invalid_response", "Bedrock tool use has no ID", false)
                })?;
            let name = tool["name"]
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    failure::model("invalid_response", "Bedrock tool use has no name", false)
                })?;
            if !ids.insert(id.to_owned()) {
                return Err(failure::model(
                    "invalid_response",
                    "Bedrock tool use IDs must be unique",
                    false,
                ));
            }
            let arguments = if tool["input"].is_object() {
                tool["input"].clone()
            } else {
                json!({"_invalid_json_arguments":tool["input"].to_string()})
            };
            calls.push(ToolCall {
                tool_call_id: Uuid::new_v4().to_string(),
                provider_call_id: Some(id.into()),
                name: name.into(),
                arguments,
            });
        }
        if block.as_object().is_some_and(|b| b.len() == 1) && block["text"].is_string() {
            content.push(ContentBlock::Text {
                text: block["text"].as_str().unwrap().into(),
            });
        } else if block.is_object() {
            content.push(ContentBlock::Native {
                provider: PROVIDER.into(),
                data: block.clone(),
            });
        } else {
            return Err(failure::model(
                "invalid_response",
                "Bedrock content block is not an object",
                false,
            ));
        }
    }
    let finish_reason = finish_reason(&raw);
    if finish_reason == "tool_calls" && calls.is_empty() {
        return Err(failure::model(
            "invalid_response",
            "Bedrock tool_use stop has no tool request",
            false,
        ));
    }
    Ok(ModelReply {
        usage: usage(&raw),
        raw,
        finish_reason,
        message: Message {
            message_id: Uuid::new_v4().to_string(),
            role: MessageRole::Assistant,
            content,
            tool_calls: calls,
            ..Default::default()
        },
    })
}
pub(super) fn usage(raw: &Value) -> Usage {
    let value=&raw["usage"];
    let cache=|field|value.get(field).map(Value::as_u64).unwrap_or(Some(0));
    let input_tokens=value["inputTokens"].as_u64()
        .zip(cache("cacheReadInputTokens")).and_then(|(a,b)|a.checked_add(b))
        .zip(cache("cacheWriteInputTokens")).and_then(|(a,b)|a.checked_add(b));
    let output_tokens=value["outputTokens"].as_u64();
    // Converse inputTokens excludes cached reads/writes. Preserve its native
    // total in raw; common budget usage includes all consumed input tokens.
    Usage {input_tokens,output_tokens,total_tokens:input_tokens.zip(output_tokens).and_then(|(a,b)|a.checked_add(b))}
}
pub(super) fn finish_reason(raw: &Value) -> String {
    match raw["stopReason"].as_str() {
        Some("end_turn" | "stop_sequence") => "stop".into(),
        Some("tool_use") => "tool_calls".into(),
        Some("max_tokens") => "output_limit".into(),
        Some("model_context_window_exceeded") => "context_limit".into(),
        Some(reason) => format!("bedrock:{reason}"),
        None => "bedrock:unknown".into(),
    }
}
