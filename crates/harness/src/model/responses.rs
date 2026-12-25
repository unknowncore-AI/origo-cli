//! Responses API retains complete output items, including encrypted reasoning,
//! as the next request's input items. The Harness still owns every tool action.
use std::collections::{BTreeMap, BTreeSet};

use aros_protocol::{ContentBlock, Message, MessageRole, RunSpec, ToolCall, Usage};
use serde_json::{json, Map, Value};
use uuid::Uuid;

use super::{failure, ModelReply};
use crate::{HarnessError, Result};

pub(super) fn endpoint(base: &str) -> String {
    if base.ends_with("/responses") {
        base.into()
    } else {
        format!("{base}/responses")
    }
}

pub(super) fn request_body(spec: &RunSpec, messages: &[Message], tools: &[aros_protocol::ToolSpec]) -> Result<Value> {
    let mut body: Map<String, Value> = spec.model.extra_body.clone().into_iter().collect();
    for reserved in [
        "model",
        "input",
        "tools",
        "stream",
        "previous_response_id",
        "conversation",
    ] {
        if body.contains_key(reserved) {
            return Err(HarnessError::InvalidRequest(format!(
                "extra_body must not replace Harness-owned Responses context field {reserved}"
            )));
        }
    }
    if body.get("background").and_then(Value::as_bool) == Some(true) {
        return Err(HarnessError::UnsupportedContent("Responses background jobs need a separate resumable transport; this adapter runs one foreground request".into()));
    }
    let calls: BTreeMap<&str, &ToolCall> = messages
        .iter()
        .flat_map(|message| &message.tool_calls)
        .map(|call| (call.tool_call_id.as_str(), call))
        .collect();
    let mut input = Vec::new();
    for message in messages {
        if message.role == MessageRole::Tool {
            let id = message.tool_call_id.as_deref().ok_or_else(|| {
                HarnessError::InvalidRequest("Responses tool result is missing tool_call_id".into())
            })?;
            let call = calls.get(id).ok_or_else(|| {
                HarnessError::InvalidRequest(
                    "Responses tool result has no matching function call".into(),
                )
            })?;
            let output = if message
                .content
                .iter()
                .all(|block| matches!(block, ContentBlock::Text { .. }))
            {
                Value::String(
                    message
                        .content
                        .iter()
                        .filter_map(|block| {
                            if let ContentBlock::Text { text } = block {
                                Some(text.as_str())
                            } else {
                                None
                            }
                        })
                        .collect::<Vec<_>>()
                        .join("\n"),
                )
            } else {
                message
                    .content
                    .iter()
                    .map(|block| input_content(block, &message.role))
                    .collect::<Result<Vec<_>>>()?
                    .into()
            };
            input.push(json!({"type":"function_call_output","call_id":call.provider_call_id.as_deref().unwrap_or(id),"output":output}));
            continue;
        }
        if message.role == MessageRole::Assistant {
            if let Some(output) = message.provider_extensions.get("response_output") {
                let output = output.as_array().ok_or_else(|| {
                    HarnessError::UnsupportedContent(
                        "Responses response_output must be an array of native items".into(),
                    )
                })?;
                input.extend(output.clone());
                continue;
            }
        }
        let mut content = Vec::new();
        for block in &message.content {
            if let ContentBlock::Native { provider, data } = block {
                if provider != "openai_responses" {
                    return Err(HarnessError::UnsupportedContent(
                        "Responses cannot translate another provider's native content".into(),
                    ));
                }
                if !matches!(
                    data["type"].as_str(),
                    Some("input_text" | "input_image" | "input_file" | "output_text" | "refusal")
                ) {
                    if message.role != MessageRole::Assistant {
                        return Err(HarnessError::UnsupportedContent(
                            "native Responses output items must belong to an assistant message"
                                .into(),
                        ));
                    }
                    if !content.is_empty() {
                        input.push(json!({"role":message.role.as_str(),"content":std::mem::take(&mut content)}));
                    }
                    input.push(data.clone());
                    continue;
                }
            }
            content.push(input_content(block, &message.role)?);
        }
        if !content.is_empty() {
            input.push(json!({"role":message.role.as_str(),"content":content}));
        }
        for call in &message.tool_calls {
            let id = call
                .provider_call_id
                .as_deref()
                .unwrap_or(&call.tool_call_id);
            if !input
                .iter()
                .any(|item| item["type"] == "function_call" && item["call_id"] == id)
            {
                input.push(json!({"type":"function_call","call_id":id,"name":call.name,"arguments":serde_json::to_string(&call.arguments)?}));
            }
        }
    }
    body.insert("model".into(), json!(spec.model.model));
    body.insert("input".into(), input.into());
    body.insert("stream".into(), json!(false));
    // Local history is authoritative. Native store=true can still be explicit.
    body.entry("store").or_insert(json!(false));
    if let Some(value) = spec.model.temperature {
        body.entry("temperature").or_insert(json!(value));
    }
    if let Some(value) = spec.model.max_output_tokens {
        body.entry("max_output_tokens").or_insert(json!(value));
    }
    if !tools.is_empty() {
        // Retain the declared JSON Schema, including optional fields, rather
        // than letting the Responses default silently tighten it to strict.
        body.insert("tools".into(), tools.iter().map(|tool| json!({"type":"function","name":tool.name,"description":tool.description,"parameters":tool.input_schema,"strict":false})).collect());
    }
    Ok(body.into())
}

fn input_content(block: &ContentBlock, role: &MessageRole) -> Result<Value> {
    match block {
        ContentBlock::Text { text } => Ok(json!({
            "type": if *role == MessageRole::Assistant { "output_text" } else { "input_text" },
            "text": text,
        })),
        ContentBlock::Image { source, detail } => {
            let uri = &source.uri;
            if !uri.starts_with("data:")
                && !uri.starts_with("https://")
                && !uri.starts_with("http://")
            {
                return Err(HarnessError::UnsupportedContent(
                    "Responses images require HTTP(S) or data URIs; local assets need upload"
                        .into(),
                ));
            }
            Ok(
                json!({"type":"input_image","image_url":uri,"detail":detail.as_deref().unwrap_or("auto")}),
            )
        }
        ContentBlock::File { source }
            if source.uri.starts_with("https://") || source.uri.starts_with("http://") =>
        {
            Ok(json!({"type":"input_file","file_url":source.uri}))
        }
        ContentBlock::Native { provider, data }
            if provider == "openai_responses" && data.is_object() && data["type"].is_string() =>
        {
            Ok(data.clone())
        }
        _ => Err(HarnessError::UnsupportedContent(
            "content needs a native openai_responses input block or an explicit asset upload"
                .into(),
        )),
    }
}

pub(super) fn parse_response(raw: Value) -> Result<ModelReply> {
    let invalid_response = |message: &str| {
        let mut message = message.to_owned();
        if raw["status"] == "incomplete" {
            if let Some(reason) = raw
                .pointer("/incomplete_details/reason")
                .and_then(Value::as_str)
            {
                message.push_str("; response incomplete: ");
                message.push_str(reason);
            }
        }
        failure::model("invalid_response", message, false)
    };
    let output = raw["output"]
        .as_array()
        .ok_or_else(|| invalid_response("Responses response has no output array"))?;
    let mut content = Vec::new();
    let mut tool_calls = Vec::new();
    let mut call_ids = BTreeSet::new();
    for item in output {
        match item["type"].as_str() {
            Some("message") => {
                let blocks = item["content"].as_array().ok_or_else(|| {
                    invalid_response("Responses message has no content array")
                })?;
                for block in blocks {
                    if block["type"] == "output_text" {
                        let text = block["text"].as_str().ok_or_else(|| {
                            invalid_response("Responses output_text has no text")
                        })?;
                        content.push(ContentBlock::Text { text: text.into() });
                    } else {
                        content.push(ContentBlock::Native {
                            provider: "openai_responses".into(),
                            data: block.clone(),
                        });
                    }
                }
            }
            Some("function_call") => {
                let id = item["call_id"]
                    .as_str()
                    .filter(|id| !id.is_empty())
                    .ok_or_else(|| {
                        invalid_response("Responses function call is missing call_id")
                    })?;
                if !call_ids.insert(id) {
                    return Err(invalid_response("Responses repeated a function call id"));
                }
                let name = item["name"]
                    .as_str()
                    .filter(|name| !name.is_empty())
                    .ok_or_else(|| {
                        invalid_response("Responses function call is missing name")
                    })?;
                let arguments: Value = serde_json::from_str(
                    item["arguments"].as_str().unwrap_or(""),
                )
                .map_err(|_| {
                    invalid_response("Responses tool arguments are not complete JSON")
                })?;
                if !arguments.is_object() {
                    return Err(invalid_response(
                        "Responses tool arguments must be a JSON object",
                    ));
                }
                tool_calls.push(ToolCall {
                    tool_call_id: Uuid::new_v4().to_string(),
                    name: name.into(),
                    arguments,
                    provider_call_id: Some(id.into()),
                });
                content.push(ContentBlock::Native {
                    provider: "openai_responses".into(),
                    data: item.clone(),
                });
            }
            Some(
                "custom_tool_call"
                | "computer_call"
                | "local_shell_call"
                | "shell_call"
                | "apply_patch_call"
                | "mcp_approval_request",
            ) => {
                return Err(HarnessError::UnsupportedContent("Responses requested a client action outside the registered function-tool protocol".into()));
            }
            Some(_) => content.push(ContentBlock::Native {
                provider: "openai_responses".into(),
                data: item.clone(),
            }),
            None => {
                return Err(invalid_response("Responses output item has no type"))
            }
        }
    }
    let extensions = [
        ("response_output".into(), output.clone().into()),
        ("response_id".into(), raw["id"].clone()),
    ]
    .into();
    let message = Message {
        message_id: Uuid::new_v4().to_string(),
        role: MessageRole::Assistant,
        content,
        tool_calls,
        tool_call_id: None,
        provider_extensions: extensions,
    };
    Ok(ModelReply {
        usage: usage(&raw),
        finish_reason: finish_reason(&raw),
        raw,
        message,
    })
}

pub(super) fn usage(raw: &Value) -> Usage {
    Usage {
        input_tokens: raw.pointer("/usage/input_tokens").and_then(Value::as_u64),
        output_tokens: raw.pointer("/usage/output_tokens").and_then(Value::as_u64),
        total_tokens: raw.pointer("/usage/total_tokens").and_then(Value::as_u64),
    }
}

pub(super) fn finish_reason(raw: &Value) -> String {
    match raw["status"].as_str() {
        Some("completed") => {
            let mut reason = "stop";
            for item in raw["output"].as_array().into_iter().flatten() {
                match item["type"].as_str() {
                    Some("function_call") => return "tool_calls".into(),
                    Some("message") if item["content"].as_array().is_some_and(|blocks| {
                        blocks.iter().any(|block| block["type"] == "refusal")
                    }) => reason = "refusal",
                    _ => {}
                }
            }
            reason.into()
        }
        Some("incomplete") if raw["incomplete_details"]["reason"] == "max_output_tokens" => {
            "output_limit".into()
        }
        Some(status) => format!("responses:{status}"),
        None => "responses:unknown".into(),
    }
}

#[derive(Default)]
pub(super) struct Stream {
    terminal: Option<Value>,
}

impl Stream {
    pub fn push(&mut self, event: &Value) -> Result<bool> {
        match event["type"].as_str() {
            Some("response.completed" | "response.incomplete") => {
                let response = event
                    .get("response")
                    .filter(|response| response.is_object())
                    .ok_or_else(|| {
                        failure::interrupted("Responses terminal event has no response")
                    })?;
                let expected = if event["type"] == "response.completed" {
                    "completed"
                } else {
                    "incomplete"
                };
                if response["status"] != expected {
                    return Err(failure::interrupted(
                        "Responses terminal event has an inconsistent status",
                    ));
                }
                // The documented terminal event carries the complete output.
                // Never execute an output_item or argument delta in isolation.
                self.terminal = Some(response.clone());
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    pub fn finish(self) -> Result<ModelReply> {
        parse_response(self.terminal.ok_or_else(|| {
            failure::interrupted("Responses stream ended before its terminal response event")
        })?)
    }
}
