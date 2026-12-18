use serde_json::{json, Value};
use std::collections::BTreeMap;

use super::{anthropic, failure::interrupted, ModelReply};
use crate::{HarnessError, Result};

#[derive(Default)]
pub(super) struct AnthropicStream {
    raw: Option<Value>,
    blocks: BTreeMap<u64, Block>,
    pub done: bool,
}

struct Block {
    raw: Value,
    json: Option<String>,
    stopped: bool,
}

impl AnthropicStream {
    pub fn push(&mut self, event: &Value) -> Result<()> {
        match event["type"].as_str() {
            Some("message_start") => {
                if self.raw.is_some() {
                    return Err(interrupted("Anthropic stream repeated message_start"));
                }
                let raw = event
                    .get("message")
                    .filter(|v| v.is_object())
                    .ok_or_else(|| interrupted("Anthropic message_start is missing its message"))?;
                self.raw = Some(raw.clone());
            }
            Some("content_block_start") => {
                let index = index(event)?;
                let block = event
                    .get("content_block")
                    .filter(|v| v.is_object())
                    .ok_or_else(|| interrupted("Anthropic block start has no content block"))?;
                if self.raw.is_none() || self.blocks.contains_key(&index) {
                    return Err(interrupted(
                        "Anthropic stream has an out-of-order block start",
                    ));
                }
                self.blocks.insert(
                    index,
                    Block {
                        raw: block.clone(),
                        json: None,
                        stopped: false,
                    },
                );
            }
            Some("content_block_delta") => {
                let block = self
                    .blocks
                    .get_mut(&index(event)?)
                    .filter(|block| !block.stopped)
                    .ok_or_else(|| interrupted("Anthropic delta references an unopened block"))?;
                let delta = &event["delta"];
                match delta["type"].as_str() {
                    Some("input_json_delta") => {
                        let text = delta["partial_json"].as_str().ok_or_else(|| {
                            interrupted("Anthropic tool delta is not a JSON string fragment")
                        })?;
                        block.json.get_or_insert_with(String::new).push_str(text);
                    }
                    Some("text_delta") => append(&mut block.raw, "text", &delta["text"])?,
                    Some("thinking_delta") => {
                        append(&mut block.raw, "thinking", &delta["thinking"])?
                    }
                    Some("signature_delta") => {
                        append(&mut block.raw, "signature", &delta["signature"])?
                    }
                    Some("citations_delta") => {
                        let citations = block
                            .raw
                            .as_object_mut()
                            .expect("object block")
                            .entry("citations")
                            .or_insert(json!([]));
                        citations
                            .as_array_mut()
                            .ok_or_else(|| interrupted("invalid Anthropic citations"))?
                            .push(
                                delta
                                    .get("citation")
                                    .ok_or_else(|| interrupted("citation delta missing citation"))?
                                    .clone(),
                            );
                    }
                    _ => return Err(HarnessError::UnsupportedContent(
                        "Anthropic content delta is not supported; its native event was retained"
                            .into(),
                    )),
                }
            }
            Some("content_block_stop") => {
                let block = self
                    .blocks
                    .get_mut(&index(event)?)
                    .filter(|block| !block.stopped)
                    .ok_or_else(|| {
                        interrupted("Anthropic block stop references an unopened block")
                    })?;
                if let Some(text) = &block.json {
                    let input: Value = serde_json::from_str(text).map_err(|_| {
                        interrupted(
                            "Anthropic tool stream ended with incomplete or invalid JSON arguments",
                        )
                    })?;
                    if !input.is_object() {
                        return Err(interrupted(
                            "Anthropic tool arguments must be a JSON object",
                        ));
                    }
                    block.raw["input"] = input;
                }
                block.stopped = true;
            }
            Some("message_delta") => {
                let raw = self
                    .raw
                    .as_mut()
                    .ok_or_else(|| interrupted("Anthropic message delta precedes message start"))?;
                if let Some(delta) = event["delta"].as_object() {
                    raw.as_object_mut()
                        .expect("object message")
                        .extend(delta.clone());
                }
                if let Some(usage) = event["usage"].as_object() {
                    if !raw["usage"].is_object() {
                        raw["usage"] = json!({});
                    }
                    // These counters are cumulative; never sum stream snapshots.
                    raw["usage"]
                        .as_object_mut()
                        .expect("object usage")
                        .extend(usage.clone());
                }
            }
            Some("message_stop") => self.done = true,
            _ => {} // ping and newly introduced non-content events remain in deltas
        }
        Ok(())
    }

    pub fn finish(self) -> Result<ModelReply> {
        if !self.done || self.blocks.values().any(|block| !block.stopped) {
            return Err(interrupted(
                "Anthropic stream ended before message_stop and closed content blocks",
            ));
        }
        let mut raw = self
            .raw
            .ok_or_else(|| interrupted("Anthropic stream has no message"))?;
        if raw["stop_reason"].as_str().is_none() {
            return Err(interrupted("Anthropic stream has no final stop reason"));
        }
        raw["content"] = self.blocks.into_values().map(|block| block.raw).collect();
        anthropic::parse_response(raw)
    }
}

fn index(event: &Value) -> Result<u64> {
    event["index"]
        .as_u64()
        .ok_or_else(|| interrupted("Anthropic content event is missing index"))
}

fn append(block: &mut Value, key: &str, delta: &Value) -> Result<()> {
    let text = delta
        .as_str()
        .ok_or_else(|| interrupted("Anthropic content delta is not text"))?;
    let value = block
        .as_object_mut()
        .expect("object block")
        .entry(key)
        .or_insert(json!(""));
    if let Value::String(target) = value {
        target.push_str(text);
    } else {
        return Err(interrupted(
            "Anthropic content block has an incompatible field",
        ));
    }
    Ok(())
}
