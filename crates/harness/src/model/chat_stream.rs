use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

use super::{failure::interrupted, openai, ModelReply};
use crate::Result;

#[derive(Default)]
pub(super) struct ChatStream {
    raw: Map<String, Value>,
    choices: BTreeMap<u64, Choice>,
    pub done: bool,
}

#[derive(Default)]
struct Choice {
    meta: Map<String, Value>,
    message: Map<String, Value>,
    calls: BTreeMap<u64, Value>,
}

impl ChatStream {
    pub fn push(&mut self, event: &Value) -> Result<()> {
        let object = event
            .as_object()
            .ok_or_else(|| interrupted("Chat stream chunk must be an object"))?;
        for (key, value) in object {
            if key != "choices" && !value.is_null() {
                self.raw.insert(key.clone(), value.clone());
            }
        }
        let choices = event["choices"]
            .as_array()
            .ok_or_else(|| interrupted("Chat stream chunk is missing choices"))?;
        for item in choices {
            let index = item["index"]
                .as_u64()
                .ok_or_else(|| interrupted("Chat stream choice has no index"))?;
            let choice = self.choices.entry(index).or_default();
            for (key, value) in item
                .as_object()
                .ok_or_else(|| interrupted("invalid Chat choice"))?
            {
                if key != "delta" && !value.is_null() {
                    if key == "logprobs" {
                        merge_delta(choice.meta.entry(key.clone()).or_insert(Value::Null), value);
                    } else {
                        choice.meta.insert(key.clone(), value.clone());
                    }
                }
            }
            if let Some(delta) = item.get("delta").and_then(Value::as_object) {
                for (key, value) in delta {
                    if key == "tool_calls" {
                        let calls = value
                            .as_array()
                            .ok_or_else(|| interrupted("Chat tool delta is not an array"))?;
                        for call in calls {
                            let index = call["index"]
                                .as_u64()
                                .ok_or_else(|| interrupted("Chat tool delta is missing index"))?;
                            let target = choice.calls.entry(index).or_insert(json!({}));
                            let fields = call
                                .as_object()
                                .ok_or_else(|| interrupted("invalid Chat tool delta"))?;
                            for (field, delta) in fields {
                                if field != "index" && !delta.is_null() {
                                    if field == "type" {
                                        target[field] = delta.clone();
                                    } else {
                                        merge_delta(&mut target[field], delta);
                                    }
                                }
                            }
                        }
                    } else if key == "role" {
                        choice.message.insert(key.clone(), value.clone());
                    } else if !value.is_null() {
                        merge_delta(
                            choice.message.entry(key.clone()).or_insert(Value::Null),
                            value,
                        );
                    }
                }
            }
        }
        Ok(())
    }

    pub fn finish(mut self, provider: &str) -> Result<ModelReply> {
        if !self.done || self.choices.is_empty() || !self.choices.contains_key(&0) {
            return Err(interrupted(
                "Chat stream ended without its DONE marker and completed choice",
            ));
        }
        let mut choices: Vec<Value> = Vec::new();
        for (_, mut choice) in self.choices {
            if choice
                .meta
                .get("finish_reason")
                .and_then(Value::as_str)
                .is_none()
            {
                return Err(interrupted(
                    "Chat stream ended before a choice finish reason",
                ));
            }
            if !choice.calls.is_empty() {
                for call in choice.calls.values() {
                    call.pointer("/function/arguments")
                        .and_then(Value::as_str)
                        .ok_or_else(|| interrupted("Chat tool stream has no complete arguments"))?;
                }
                // DONE and finish_reason establish a complete model response.
                // Malformed argument text belongs to the tool error path in
                // parse_response, exactly as for a non-streamed reply.
                choice
                    .message
                    .insert("tool_calls".into(), choice.calls.into_values().collect());
            }
            choice.message.entry("role").or_insert(json!("assistant"));
            choice.meta.insert("message".into(), choice.message.into());
            choices.push(choice.meta.into());
        }
        self.raw.insert("object".into(), json!("chat.completion"));
        self.raw.insert("choices".into(), choices.into());
        openai::parse_response(self.raw.into(), provider)
    }
}

/// Native delta objects use concatenated strings and ordered array fragments.
/// Indexed tool calls are handled separately so parallel calls never interleave.
fn merge_delta(target: &mut Value, delta: &Value) {
    match (target, delta) {
        (Value::String(target), Value::String(delta)) => target.push_str(delta),
        (Value::Array(target), Value::Array(delta)) => target.extend(delta.iter().cloned()),
        (Value::Object(target), Value::Object(delta)) => {
            for (key, value) in delta {
                merge_delta(target.entry(key.clone()).or_insert(Value::Null), value);
            }
        }
        (target, delta) => *target = delta.clone(),
    }
}
