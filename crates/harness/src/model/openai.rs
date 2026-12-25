use std::collections::BTreeMap;

use aros_protocol::{ContentBlock, Message, MessageRole, RunSpec, ToolCall, Usage};
use serde_json::{json, Map, Value};
use uuid::Uuid;

use super::ModelReply;
use crate::{HarnessError, Result};

pub(super) fn normalize_reasoning_content(body: &mut Map<String, Value>) {
    if !body.get("tools").and_then(Value::as_array).is_some_and(|tools| !tools.is_empty()) {
        return;
    }
    let thinking = body.get("thinking").and_then(|value| value["type"].as_str());
    if thinking == Some("disabled") {
        return;
    }
    let enabled = thinking == Some("enabled");
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    if !enabled && !messages.iter().any(|message| {
        message["role"] == "assistant" && message.get("reasoning_content").is_some()
    }) {
        return;
    }
    for message in messages.iter_mut().filter(|message| message["role"] == "assistant") {
        if message.get("reasoning_content").is_none_or(Value::is_null) {
            message["reasoning_content"] = json!("");
        }
    }
}

pub(super) fn request_body(spec: &RunSpec, messages: &[Message], tools: &[aros_protocol::ToolSpec]) -> Result<Value> {
    if spec.model.base_url.trim().is_empty() || spec.model.model.trim().is_empty() {
        return Err(HarnessError::Configuration(
            "model base_url and model are required".into(),
        ));
    }
    let mut body: Map<String, Value> = spec.model.extra_body.clone().into_iter().collect();
    for reserved in ["messages", "model", "tools", "stream"] {
        if body.contains_key(reserved) {
            return Err(HarnessError::InvalidRequest(format!(
                "extra_body must not replace harness-owned field {reserved}"
            )));
        }
    }
    body.insert("model".into(), spec.model.model.clone().into());
    body.insert("stream".into(), false.into());
    let call_ids: BTreeMap<&str, &str> = messages
        .iter()
        .flat_map(|message| message.tool_calls.iter())
        .map(|call| {
            (
                call.tool_call_id.as_str(),
                call.provider_call_id
                    .as_deref()
                    .unwrap_or(&call.tool_call_id),
            )
        })
        .collect();
    body.insert(
        "messages".into(),
        messages_to_provider(messages, &call_ids, &spec.model.provider)?.into(),
    );
    if let Some(temperature) = spec.model.temperature {
        body.insert("temperature".into(), json!(temperature));
    }
    if let Some(limit) = spec.model.max_output_tokens {
        // Gateways vary between max_tokens and max_completion_tokens. An
        // explicitly supplied native key wins over the generic setting.
        if !body.contains_key("max_tokens") && !body.contains_key("max_completion_tokens") {
            body.insert("max_tokens".into(), json!(limit));
        }
    }
    if !tools.is_empty() {
        body.insert("tools".into(), Value::Array(tools.iter().map(|tool| json!({
            "type": "function",
            "function": {"name": tool.name, "description": tool.description,
                "parameters": super::tool_schema::chat_parameters(&tool.input_schema)}
        })).collect()));
    }
    Ok(Value::Object(body))
}

fn messages_to_provider(
    messages: &[Message],
    call_ids: &BTreeMap<&str, &str>,
    provider: &str,
) -> Result<Vec<Value>> {
    let mut conversation = Vec::new();
    let mut pending = BTreeMap::new();
    let mut images = Vec::new();
    for message in messages {
        if message.role != MessageRole::Tool && !images.is_empty() && !pending.is_empty() {
            return Err(HarnessError::InvalidRequest("Chat tool images cannot be sent until all calls in their assistant batch have results".into()));
        }
        let mut projected = message_to_provider(message, call_ids, provider)?;
        if message.role == MessageRole::Assistant {
            pending = message
                .tool_calls
                .iter()
                .enumerate()
                .map(|(index, call)| (call.tool_call_id.as_str(), index + 1))
                .collect();
        }
        if message.role == MessageRole::Tool {
            let id = message.tool_call_id.as_deref().ok_or_else(|| {
                HarnessError::InvalidRequest("Chat tool result is missing tool_call_id".into())
            })?;
            let position = pending.remove(id);
            if let Some(content) = projected["content"].as_array() {
                let mut text = Vec::new();
                let mut media = Vec::new();
                for part in content {
                    match part["type"].as_str() {
                        Some("text") => text.push(part.clone()),
                        Some("document") if provider == "cohere" => text.push(part.clone()),
                        Some("image_url") => media.push(part.clone()),
                        _ => return Err(HarnessError::UnsupportedContent("Chat tool results accept text; only images have an associated user-message transport".into())),
                    }
                }
                if !media.is_empty() {
                    let Some(position) = position else {
                        return Err(HarnessError::InvalidRequest(
                            "Chat tool image does not belong to the current assistant tool batch"
                                .into(),
                        ));
                    };
                    text.push(json!({"type":"text","text":format!("Images from tool result {position} follow this batch.")}));
                    images.push(json!({"type":"text","text":format!("Tool result {position} images:")}));
                    images.extend(media);
                    projected["content"] = text.into();
                }
            }
        }
        conversation.push(projected);
        if pending.is_empty() && !images.is_empty() {
            // Tool messages may contain only text. A user image message is legal
            // only after every parallel function call has been answered.
            conversation.push(json!({"role":"user","content":std::mem::take(&mut images)}));
        }
    }
    if !images.is_empty() {
        return Err(HarnessError::InvalidRequest(
            "Chat history has unresolved tool calls before image output".into(),
        ));
    }
    Ok(conversation)
}

fn message_to_provider(
    message: &Message,
    call_ids: &BTreeMap<&str, &str>,
    provider: &str,
) -> Result<Value> {
    let mut value: Map<String, Value> = message.provider_extensions.clone().into_iter().collect();
    // Harness provenance describes the local message, not a provider field.
    value.remove("aros");
    value.remove(crate::runtime_observation::USAGE_EXTENSION);
    value.remove(crate::output_continuation::EXTENSION);
    value.insert("role".into(), serde_json::to_value(&message.role)?);
    let mut content = Vec::new();
    for block in &message.content {
        let block = serde_json::to_value(block)?;
        match block["type"].as_str() {
            Some("text") => content.push(json!({"type":"text","text":block["text"]})),
            Some("native") => {
                if block["provider"] != provider {
                    return Err(HarnessError::UnsupportedContent("native content belongs to another provider; no lossless conversion is installed".into()));
                }
                content.push(block["data"].clone());
            }
            Some("image") => {
                let source = &block["source"];
                let uri = source["uri"].as_str().filter(|uri| uri.starts_with("https://") || uri.starts_with("http://") || uri.starts_with("data:"))
                    .ok_or_else(|| HarnessError::UnsupportedContent("image requires an HTTP(S) or data URI; local assets need an explicit transport adapter".into()))?;
                let mut image_url = json!({"url":uri});
                if let Some(detail) = block.get("detail").filter(|value| !value.is_null()) {
                    image_url["detail"] = detail.clone();
                }
                content.push(json!({"type":"image_url","image_url":image_url}));
            }
            Some(kind) => {
                return Err(HarnessError::UnsupportedContent(format!(
                    "{kind} has no Chat Completions projection; use a native provider block"
                )))
            }
            None => {
                return Err(HarnessError::UnsupportedContent(
                    "content type is missing".into(),
                ))
            }
        }
    }
    let content_value = if content.iter().all(|block| {
        block["type"] == "text" && block.as_object().is_some_and(|block| block.len() == 2)
    }) {
        Value::String(
            content
                .iter()
                .map(|block| block["text"].as_str().unwrap_or(""))
                .collect::<Vec<_>>()
                .join("\n"),
        )
    } else {
        Value::Array(content)
    };
    value.insert("content".into(), content_value);
    if !message.tool_calls.is_empty() {
        value.insert("tool_calls".into(), Value::Array(message.tool_calls.iter().map(|call| {
            let id=call.provider_call_id.as_ref().unwrap_or(&call.tool_call_id);
            if let Some(native)=message.provider_extensions.get("tool_calls").and_then(Value::as_array).and_then(|calls|calls.iter().find(|native|native["id"]==*id)) {
                native.clone()
            } else {json!({"id":id,"type":"function","function":{"name":call.name,"arguments":serde_json::to_string(&call.arguments).unwrap_or_default()}})}
        }).collect()));
    }
    if let Some(id) = &message.tool_call_id {
        value.insert(
            "tool_call_id".into(),
            call_ids.get(id.as_str()).copied().unwrap_or(id).into(),
        );
    }
    Ok(Value::Object(value))
}

pub(super) fn parse_response(raw: Value, provider: &str) -> Result<ModelReply> {
    let source = raw
        .pointer("/choices/0/message")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            HarnessError::Provider("response does not contain choices[0].message".into())
        })?;
    let mut content = Vec::<ContentBlock>::new();
    match source.get("content") {
        Some(Value::String(text)) => {
            content.push(serde_json::from_value(json!({"type":"text","text":text}))?)
        }
        Some(Value::Array(blocks)) => {
            for block in blocks {
                content.push(serde_json::from_value(
                    if block["type"] == "text"
                        && block.as_object().is_some_and(|block| block.len() == 2)
                    {
                        block.clone()
                    } else {
                        json!({"type":"native","provider":provider,"data":block})
                    },
                )?);
            }
        }
        None | Some(Value::Null) => {}
        _ => {
            return Err(HarnessError::Provider(
                "assistant content has an unsupported shape".into(),
            ))
        }
    }
    let mut calls = Vec::new();
    if let Some(raw_calls) = source.get("tool_calls").filter(|value| !value.is_null()) {
        let raw_calls = raw_calls
            .as_array()
            .ok_or_else(|| HarnessError::Provider("tool_calls is not an array".into()))?;
        for call in raw_calls {
            let provider_call_id = call["id"]
                .as_str()
                .ok_or_else(|| HarnessError::Provider("tool call is missing id".into()))?;
            let name = call
                .pointer("/function/name")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    HarnessError::Provider("tool call is missing function name".into())
                })?;
            let argument_text = call
                .pointer("/function/arguments")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    HarnessError::Provider("tool arguments must be a JSON string".into())
                })?;
            // Invalid model arguments are retained as a value and returned to the
            // model as a tool error, without losing a successful HTTP response.
            let arguments = serde_json::from_str::<Value>(argument_text)
                .ok()
                .filter(Value::is_object)
                .unwrap_or_else(|| json!({"_invalid_json_arguments":argument_text}));
            calls.push(ToolCall {
                tool_call_id: Uuid::new_v4().to_string(),
                name: name.into(),
                arguments,
                provider_call_id: Some(provider_call_id.into()),
            });
        }
    }
    let extensions: BTreeMap<String, Value> = source
        .iter()
        .filter(|(key, _)| !matches!(key.as_str(), "role" | "content"))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let message = Message {
        message_id: Uuid::new_v4().to_string(),
        role: serde_json::from_value(json!("assistant"))?,
        content,
        tool_calls: calls,
        tool_call_id: None,
        provider_extensions: extensions,
    };
    let usage = usage(&raw);
    let finish_reason = finish_reason(&raw);
    Ok(ModelReply {
        raw,
        message,
        usage,
        finish_reason,
    })
}

pub(super) fn usage(raw: &Value) -> Usage {
    Usage {
        input_tokens: raw.pointer("/usage/prompt_tokens").and_then(Value::as_u64),
        output_tokens: raw
            .pointer("/usage/completion_tokens")
            .and_then(Value::as_u64),
        total_tokens: raw.pointer("/usage/total_tokens").and_then(Value::as_u64),
    }
}

pub(super) fn finish_reason(raw: &Value) -> String {
    match raw
        .pointer("/choices/0/finish_reason")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
    {
        "length" => "output_limit".into(),
        "stop" if raw.pointer("/choices/0/message/refusal")
            .and_then(Value::as_str)
            .is_some_and(|reason| !reason.trim().is_empty()) => "refusal".into(),
        reason => reason.into(),
    }
}
