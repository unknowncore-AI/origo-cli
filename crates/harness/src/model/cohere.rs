//! Cohere v2 chat and native SSE. Run/Turn and tool execution remain shared.
use super::{failure, openai, ModelReply};
use crate::{HarnessError, Result};
use aros_protocol::{Message, RunSpec, Usage};
use serde_json::{json, Value};
use std::collections::BTreeMap;

pub(super) fn endpoint(path: &str) -> String {
    if path.ends_with("/v2/chat") {
        path.into()
    } else if path.ends_with("/v2") {
        format!("{path}/chat")
    } else {
        format!("{path}/v2/chat")
    }
}
pub(super) fn catalog(path: &str) -> String {
    let root = path
        .strip_suffix("/v2/chat")
        .or_else(|| path.strip_suffix("/v2"))
        .unwrap_or(path);
    if root.ends_with("/v1/models") {
        root.into()
    } else if root.ends_with("/v1") {
        format!("{root}/models")
    } else {
        format!("{root}/v1/models")
    }
}
pub(super) fn request_body(spec: &RunSpec, messages: &[Message], tools: &[aros_protocol::ToolSpec]) -> Result<Value> {
    // These protocols share function schemas, call IDs and image blocks. Keep
    // their common message conversion; native endpoint, stream and usage differ.
    let mut body = openai::request_body(spec, messages, tools)?;
    for message in body["messages"].as_array_mut().unwrap() {
        if message["role"] == "developer" {
            message["role"] = json!("system");
        }
    }
    Ok(body)
}
pub(super) fn usage(raw: &Value) -> Usage {
    let input = raw
        .pointer("/usage/tokens/input_tokens")
        .and_then(token_count);
    let output = raw
        .pointer("/usage/tokens/output_tokens")
        .and_then(token_count);
    Usage {
        input_tokens: input,
        output_tokens: output,
        total_tokens: input.zip(output).and_then(|(a, b)| a.checked_add(b)),
    }
}
fn token_count(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| {
        let value = value.as_f64()?;
        (value.is_finite() && value >= 0.0 && value < u64::MAX as f64 && value.fract() == 0.0)
            .then_some(value as u64)
    })
}
pub(super) fn finish_reason(raw: &Value) -> String {
    match raw["finish_reason"].as_str().unwrap_or("unknown") {
        "COMPLETE" | "STOP_SEQUENCE"
            if raw["message"]["tool_calls"]
                .as_array()
                .is_some_and(|v| !v.is_empty()) =>
        {
            "tool_calls".into()
        }
        "COMPLETE" | "STOP_SEQUENCE" => "stop".into(),
        "TOOL_CALL" => "tool_calls".into(),
        "MAX_TOKENS" => "output_limit".into(),
        other => other.into(),
    }
}
pub(super) fn parse_response(raw: Value) -> Result<ModelReply> {
    if !raw["message"].is_object() {
        return Err(HarnessError::Provider(
            "Cohere response has no message".into(),
        ));
    }
    let mut reply = openai::parse_response(
        json!({"choices":[{"message":raw["message"],"finish_reason":finish_reason(&raw)}]}),
        "cohere",
    )?;
    reply.usage = usage(&raw);
    reply.raw = raw;
    Ok(reply)
}

#[derive(Default)]
pub(super) struct Stream {
    raw: Value,
    content: BTreeMap<u64, Value>,
    tools: BTreeMap<u64, Value>,
    citations: BTreeMap<u64, Value>,
    done: bool,
}
impl Stream {
    pub fn push(&mut self, event: &Value) -> Result<bool> {
        let kind = event["type"]
            .as_str()
            .ok_or_else(|| failure::interrupted("Cohere event has no type"))?;
        if kind == "message-start" {
            if !self.raw.is_null() {
                return Err(failure::interrupted("Cohere stream repeated message-start"));
            }
            self.raw = json!({"id":event["id"],"message":event["delta"]["message"]});
            if !self.raw["message"].is_object() {
                return Err(failure::interrupted("Cohere message-start has no message"));
            }
            return Ok(false);
        }
        if self.raw.is_null() {
            return Err(failure::interrupted(
                "Cohere stream event precedes message-start",
            ));
        }
        match kind {
            "content-start" | "content-delta" | "content-end" => {
                block(&mut self.content, event, "content")?
            }
            "tool-call-start" | "tool-call-delta" | "tool-call-end" => {
                block(&mut self.tools, event, "tool_calls")?
            }
            "citation-start" | "citation-delta" | "citation-end" => {
                block(&mut self.citations, event, "citations")?
            }
            "tool-plan-delta" => merge(
                &mut self.raw["message"]["tool_plan"],
                &event["delta"]["message"]["tool_plan"],
            ),
            "message-end" => {
                self.raw["finish_reason"] = event["delta"]["finish_reason"].clone();
                self.raw["usage"] = event["delta"]["usage"].clone();
                self.done = true;
            }
            _ => {
                let extensions = self
                    .raw
                    .as_object_mut()
                    .unwrap()
                    .entry("stream_extensions")
                    .or_insert(json!([]));
                extensions.as_array_mut().unwrap().push(event.clone());
            }
        }
        Ok(self.done)
    }
    pub fn finish(mut self) -> Result<ModelReply> {
        if !self.done {
            return Err(failure::interrupted(
                "Cohere stream ended before message-end",
            ));
        }
        self.raw["message"]["content"] = json!(self.content.into_values().collect::<Vec<_>>());
        self.raw["message"]["tool_calls"] = json!(self.tools.into_values().collect::<Vec<_>>());
        self.raw["message"]["citations"] = json!(self.citations.into_values().collect::<Vec<_>>());
        parse_response(self.raw)
    }
}
fn block(blocks: &mut BTreeMap<u64, Value>, event: &Value, field: &str) -> Result<()> {
    let index = event["index"]
        .as_u64()
        .ok_or_else(|| failure::interrupted("Cohere block event has no index"))?;
    let kind = event["type"].as_str().unwrap();
    if kind.ends_with("-start") {
        if blocks
            .insert(index, event["delta"]["message"][field].clone())
            .is_some()
        {
            return Err(failure::interrupted("Cohere repeated a block start"));
        }
    } else if kind.ends_with("-delta") {
        let value = blocks
            .get_mut(&index)
            .ok_or_else(|| failure::interrupted("Cohere delta has no block start"))?;
        merge(value, &event["delta"]["message"][field]);
    } else if !blocks.contains_key(&index) {
        return Err(failure::interrupted("Cohere end has no block start"));
    }
    Ok(())
}
fn merge(target: &mut Value, delta: &Value) {
    match (target, delta) {
        (Value::String(text), Value::String(part)) => text.push_str(part),
        (Value::Object(object), Value::Object(fields)) => {
            for (name, value) in fields {
                merge(object.entry(name).or_insert(Value::Null), value);
            }
        }
        (target, delta) if !delta.is_null() => *target = delta.clone(),
        _ => (),
    }
}
