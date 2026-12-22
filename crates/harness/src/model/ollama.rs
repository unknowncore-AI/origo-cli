//! Native Ollama chat projection and NDJSON assembly; no model/tool retry loop.
use std::collections::BTreeMap;

use aros_protocol::{ContentBlock, Message, MessageRole, RunSpec, ToolCall, Usage};
use serde_json::{json, Map, Value};
use uuid::Uuid;

use super::{delta_envelope, failure, ModelReply, Provider};
use crate::{HarnessError, Result};

pub(super) fn endpoint(path: &str, action: &str) -> String {
    let path = path.trim_end_matches('/');
    let prefix = path
        .strip_suffix("/api/chat")
        .or_else(|| path.strip_suffix("/api/tags"))
        .or_else(|| path.strip_suffix("/api"))
        .unwrap_or(path);
    format!("{prefix}/api/{action}")
}

pub(super) fn request_body(spec: &RunSpec, messages: &[Message], tools: &[aros_protocol::ToolSpec]) -> Result<Value> {
    let mut body: Map<String, Value> = spec.model.extra_body.clone().into_iter().collect();
    for reserved in ["model", "messages", "tools", "stream"] {
        if body.contains_key(reserved) {
            return Err(HarnessError::InvalidRequest(format!(
                "extra_body must not replace harness-owned field {reserved}"
            )));
        }
    }
    let calls: BTreeMap<&str, &ToolCall> = messages
        .iter()
        .flat_map(|message| &message.tool_calls)
        .map(|call| (call.tool_call_id.as_str(), call))
        .collect();
    let messages = messages
        .iter()
        .map(|message| message_to_provider(message, &calls))
        .collect::<Result<Vec<_>>>()?;
    body.insert("model".into(), json!(spec.model.model));
    body.insert("messages".into(), messages.into());
    body.insert("stream".into(), false.into());
    if !tools.is_empty() {
        body.insert("tools".into(), Value::Array(tools.iter().map(|tool| json!({
            "type":"function", "function":{
                "name":tool.name, "description":tool.description, "parameters":tool.input_schema
            }
        })).collect()));
    }
    if body.contains_key("options")
        || spec.model.temperature.is_some()
        || spec.model.max_output_tokens.is_some()
    {
        let options = body
            .entry("options")
            .or_insert(json!({}))
            .as_object_mut()
            .ok_or_else(|| {
                HarnessError::InvalidRequest("Ollama options must be an object".into())
            })?;
        // An explicitly supplied native option is more specific than the common setting.
        if let Some(temperature) = spec.model.temperature {
            options.entry("temperature").or_insert(json!(temperature));
        }
        if let Some(limit) = spec.model.max_output_tokens {
            options.entry("num_predict").or_insert(json!(limit));
        }
    }
    Ok(body.into())
}

fn message_to_provider(message: &Message, calls: &BTreeMap<&str, &ToolCall>) -> Result<Value> {
    let mut native: Map<String, Value> = message
        .provider_extensions
        .iter()
        .filter(|(key, _)| {
            key.as_str() != crate::runtime_observation::USAGE_EXTENSION
                && key.as_str() != crate::output_continuation::EXTENSION && !matches!(
                key.as_str(),
                "role" | "content" | "tool_calls" | "tool_name" | "tool_call_id" | "aros"
            )
        })
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let mut text = String::new();
    let mut images = Vec::new();
    for block in &message.content {
        match block {
            ContentBlock::Text { text: part } => text.push_str(part),
            ContentBlock::Image { source, .. } => images.push(image_data(&source.uri)?),
            ContentBlock::Native { provider, data } if provider == "ollama" => {
                let fields = data.as_object().ok_or_else(|| {
                    HarnessError::UnsupportedContent(
                        "Ollama native content must contain message fields as an object".into(),
                    )
                })?;
                for (key, value) in fields {
                    match key.as_str() {
                        "role" | "tool_calls" | "tool_name" | "tool_call_id" => {
                            return Err(HarnessError::UnsupportedContent(
                                "Ollama native content cannot replace message role or tool associations".into()
                            ));
                        }
                        "content" => text.push_str(value.as_str().ok_or_else(|| {
                            HarnessError::UnsupportedContent(
                                "Ollama native content must be text".into(),
                            )
                        })?),
                        "images" => images.extend(native_images(value)?.iter().cloned()),
                        "thinking" => {
                            let part = value.as_str().ok_or_else(|| {
                                HarnessError::UnsupportedContent(
                                    "Ollama thinking must be text".into(),
                                )
                            })?;
                            let existing = native.entry("thinking").or_insert(json!(""));
                            let mut combined = existing
                                .as_str()
                                .ok_or_else(|| {
                                    HarnessError::UnsupportedContent(
                                        "Ollama thinking must be text".into(),
                                    )
                                })?
                                .to_owned();
                            combined.push_str(part);
                            *existing = combined.into();
                        }
                        _ => {
                            native.insert(key.clone(), value.clone());
                        }
                    }
                }
            }
            _ => {
                return Err(HarnessError::UnsupportedContent(
                    "Ollama chat supports text, base64 images and native Ollama message fields"
                        .into(),
                ))
            }
        }
    }
    if let Some(existing) = native.remove("images") {
        let mut combined = native_images(&existing)?.clone();
        combined.extend(images);
        images = combined;
    }
    if !images.is_empty() {
        native.insert("images".into(), images.into());
    }
    native.insert("content".into(), text.into());
    native.insert(
        "role".into(),
        json!(match message.role {
            MessageRole::Developer | MessageRole::System => "system",
            MessageRole::User => "user",
            MessageRole::Assistant => "assistant",
            MessageRole::Tool => "tool",
        }),
    );
    if matches!(message.role, MessageRole::Tool) {
        let call = message
            .tool_call_id
            .as_deref()
            .and_then(|id| calls.get(id))
            .ok_or_else(|| {
                HarnessError::InvalidRequest(
                    "Ollama tool result requires its original tool call in history".into(),
                )
            })?;
        native.insert("tool_name".into(), json!(call.name));
        if let Some(id) = &call.provider_call_id {
            native.insert("tool_call_id".into(), json!(id));
        }
    }
    if !message.tool_calls.is_empty() {
        let original = message
            .provider_extensions
            .get("tool_calls")
            .and_then(Value::as_array);
        let mut tool_calls = Vec::new();
        for (index, call) in message.tool_calls.iter().enumerate() {
            if !call.arguments.is_object() {
                return Err(HarnessError::InvalidRequest(
                    "Ollama tool arguments must be JSON objects".into(),
                ));
            }
            let mut native_call = original.and_then(|items| items.get(index))
                .filter(|item| item["function"]["name"] == call.name
                    && item["function"]["arguments"] == call.arguments)
                .cloned()
                .unwrap_or_else(|| json!({"function":{"index":index,"name":call.name,"arguments":call.arguments}}));
            if let Some(id) = &call.provider_call_id {
                native_call["id"] = json!(id);
            } else if let Some(object) = native_call.as_object_mut() {
                object.remove("id");
            }
            tool_calls.push(native_call);
        }
        native.insert("tool_calls".into(), tool_calls.into());
    }
    Ok(native.into())
}

fn image_data(uri: &str) -> Result<Value> {
    let (metadata, data) = uri.split_once(',').ok_or_else(|| HarnessError::UnsupportedContent(
        "Ollama REST images require a base64 data URI; local paths and remote URLs need an explicit asset read".into()
    ))?;
    if !metadata.starts_with("data:image/") || !metadata.ends_with(";base64") || data.is_empty() {
        return Err(HarnessError::UnsupportedContent(
            "Ollama image must be a nonempty base64 image data URI".into(),
        ));
    }
    Ok(json!(data))
}

fn native_images(value: &Value) -> Result<&Vec<Value>> {
    value
        .as_array()
        .filter(|items| items.iter().all(Value::is_string))
        .ok_or_else(|| {
            HarnessError::UnsupportedContent(
                "Ollama native images must be a base64 string array".into(),
            )
        })
}

pub(super) fn parse_response(raw: Value) -> Result<ModelReply> {
    if raw["done"] != true {
        return Err(failure::interrupted(
            "Ollama response ended without done:true",
        ));
    }
    let source = raw["message"]
        .as_object()
        .ok_or_else(|| invalid("Ollama response has no message"))?;
    if source.get("role").is_some_and(|role| role != "assistant") {
        return Err(invalid("Ollama response message is not from the assistant"));
    }
    let text = source
        .get("content")
        .map(|value| {
            value
                .as_str()
                .ok_or_else(|| invalid("Ollama message content is not text"))
        })
        .transpose()?
        .unwrap_or("");
    if source
        .get("thinking")
        .is_some_and(|value| !value.is_string())
    {
        return Err(invalid("Ollama thinking is not text"));
    }
    let mut calls = Vec::new();
    if let Some(items) = source.get("tool_calls").filter(|value| !value.is_null()) {
        for item in items
            .as_array()
            .ok_or_else(|| invalid("Ollama tool calls are not an array"))?
        {
            let name = item["function"]["name"]
                .as_str()
                .filter(|value| !value.is_empty())
                .ok_or_else(|| invalid("Ollama tool call has no function name"))?;
            let arguments = item["function"]["arguments"]
                .as_object()
                .ok_or_else(|| invalid("Ollama tool arguments are not a complete JSON object"))?;
            let provider_call_id = item
                .get("id")
                .filter(|value| !value.is_null())
                .map(|value| {
                    value
                        .as_str()
                        .filter(|value| !value.is_empty())
                        .map(str::to_owned)
                        .ok_or_else(|| invalid("Ollama tool id is not a nonempty string"))
                })
                .transpose()?;
            calls.push(ToolCall {
                tool_call_id: Uuid::new_v4().to_string(),
                name: name.into(),
                arguments: arguments.clone().into(),
                provider_call_id,
            });
        }
    }
    let message = Message {
        message_id: Uuid::new_v4().to_string(),
        role: MessageRole::Assistant,
        content: if text.is_empty() {
            vec![]
        } else {
            vec![ContentBlock::Text { text: text.into() }]
        },
        tool_calls: calls,
        tool_call_id: None,
        provider_extensions: source
            .iter()
            .filter(|(key, _)| !matches!(key.as_str(), "role" | "content"))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
    };
    Ok(ModelReply {
        usage: usage(&raw),
        finish_reason: finish_reason(&raw),
        raw,
        message,
    })
}

fn invalid(message: &str) -> HarnessError {
    failure::model("invalid_response", message, false)
}

pub(super) fn usage(raw: &Value) -> Usage {
    let input_tokens = raw["prompt_eval_count"].as_u64();
    let output_tokens = raw["eval_count"].as_u64();
    Usage {
        input_tokens,
        output_tokens,
        total_tokens: input_tokens
            .zip(output_tokens)
            .and_then(|(input, output)| input.checked_add(output)),
    }
}

pub(super) fn finish_reason(raw: &Value) -> String {
    if raw["done"] != true {
        return "ollama:incomplete".into();
    }
    // done_reason is optional in Ollama's native response contract.
    let reason = raw["done_reason"].as_str().unwrap_or("stop");
    if reason == "stop" || reason.is_empty() {
        if raw
            .pointer("/message/tool_calls")
            .and_then(Value::as_array)
            .is_some_and(|calls| !calls.is_empty())
        {
            "tool_calls".into()
        } else {
            "stop".into()
        }
    } else {
        format!("ollama:{reason}")
    }
}

pub(super) async fn complete_stream(
    mut response: reqwest::Response,
    on_delta: super::DeltaObserver,
) -> Result<ModelReply> {
    let mut line = Vec::new();
    let mut stream = Stream::default();
    while let Some(bytes) = response
        .chunk()
        .await
        .map_err(|error| failure::transport(&error, true))?
    {
        for byte in bytes {
            if byte != b'\n' {
                line.push(byte);
                if line.len() > 16 * 1024 * 1024 {
                    return Err(failure::interrupted("Ollama NDJSON frame exceeds 16 MiB"));
                }
                continue;
            }
            if line.iter().all(u8::is_ascii_whitespace) {
                line.clear();
                continue;
            }
            let data: Value = serde_json::from_slice(&line)
                .map_err(|_| failure::interrupted("Ollama NDJSON frame is not valid JSON"))?;
            line.clear();
            // A streaming error has no HTTP status/code. Do not persist arbitrary
            // error prose or treat the preceding partial tool output as complete.
            if data.get("error").is_some_and(|value| !value.is_null()) {
                return Err(failure::interrupted(
                    "Ollama reported an error during generation",
                ));
            }
            let done = stream.push(&data)?;
            if done {
                on_delta.finish_receiving();
            }
            on_delta.publish(delta_envelope(
                Provider::Ollama,
                "ollama",
                if done { "done" } else { "chat" },
                &data,
                true,
            )).await?;
            if done {
                return super::processing::offload(move || stream.finish()).await;
            }
        }
    }
    Err(failure::interrupted(if line.is_empty() {
        "Ollama stream ended before done:true"
    } else {
        "Ollama stream ended within an NDJSON frame"
    }))
}

#[derive(Default)]
struct Stream {
    raw: Map<String, Value>,
    message: Map<String, Value>,
}

impl Stream {
    fn push(&mut self, data: &Value) -> Result<bool> {
        let data = data
            .as_object()
            .ok_or_else(|| failure::interrupted("Ollama stream frame is not an object"))?;
        for (key, value) in data {
            if key == "message" {
                let message = value.as_object().ok_or_else(|| {
                    failure::interrupted("Ollama stream message is not an object")
                })?;
                for (key, value) in message {
                    match key.as_str() {
                        "content" | "thinking" => {
                            let part = value.as_str().ok_or_else(|| {
                                failure::interrupted("Ollama streamed text is not a string")
                            })?;
                            if let Value::String(text) =
                                self.message.entry(key).or_insert(json!(""))
                            {
                                text.push_str(part);
                            }
                        }
                        "tool_calls" | "images" => {
                            if value.is_null() {
                                continue;
                            }
                            let items = value.as_array().ok_or_else(|| {
                                failure::interrupted(
                                    "Ollama streamed calls/images are not an array",
                                )
                            })?;
                            self.message
                                .entry(key)
                                .or_insert(json!([]))
                                .as_array_mut()
                                .unwrap()
                                .extend(items.iter().cloned());
                        }
                        _ => {
                            self.message.insert(key.clone(), value.clone());
                        }
                    }
                }
            } else if key == "logprobs" {
                let items = value
                    .as_array()
                    .ok_or_else(|| failure::interrupted("Ollama logprobs are not an array"))?;
                self.raw
                    .entry(key)
                    .or_insert(json!([]))
                    .as_array_mut()
                    .unwrap()
                    .extend(items.iter().cloned());
            } else {
                self.raw.insert(key.clone(), value.clone());
            }
        }
        Ok(data.get("done") == Some(&Value::Bool(true)))
    }

    fn finish(mut self) -> Result<ModelReply> {
        self.raw.insert("message".into(), self.message.into());
        parse_response(self.raw.into())
    }
}
