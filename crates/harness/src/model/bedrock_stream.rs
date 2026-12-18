//! Bedrock uses binary AWS EventStream, not SSE. The official Smithy codec
//! verifies each frame's prelude/message CRC; only complete messages reach tools.
use std::collections::BTreeMap;

use aws_smithy_eventstream::frame::read_message_from;
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};

use super::{bedrock, delta_envelope, failure, ModelReply, Provider};
use crate::{HarnessError, Result};

const MAX_FRAME_BYTES: usize = 32 * 1024 * 1024;

#[derive(Default)]
struct Frames {
    bytes: Vec<u8>,
}
impl Frames {
    fn next(
        &mut self,
        bytes: &mut &[u8],
    ) -> Result<Option<aws_smithy_types::event_stream::Message>> {
        while !bytes.is_empty() {
            let needed = if self.bytes.len() < 4 {
                4
            } else {
                let size = u32::from_be_bytes(self.bytes[..4].try_into().unwrap()) as usize;
                if !(16..=MAX_FRAME_BYTES).contains(&size) {
                    return Err(failure::interrupted(
                        "Bedrock EventStream frame length is outside 16 bytes..32 MiB",
                    ));
                }
                size
            };
            let count = bytes.len().min(needed - self.bytes.len());
            self.bytes.extend_from_slice(&bytes[..count]);
            *bytes = &bytes[count..];
            if self.bytes.len() == needed && needed > 4 {
                let frame = read_message_from(self.bytes.as_slice()).map_err(|_| {
                    failure::interrupted(
                        "Bedrock EventStream frame checksum or encoding is invalid",
                    )
                })?;
                self.bytes.clear();
                // A corrupt tail cannot erase an earlier verified observation.
                return Ok(Some(frame));
            }
        }
        Ok(None)
    }
}

pub(super) async fn complete_stream(
    mut response: reqwest::Response,
    on_delta: super::DeltaObserver,
) -> Result<ModelReply> {
    let mut frames = Frames::default();
    let mut stream = Stream::default();
    let mut assembly_error = None;
    while let Some(bytes) = response
        .chunk()
        .await
        .map_err(|e| failure::transport(&e, true))?
    {
        let mut remaining = bytes.as_ref();
        while let Some(frame) = frames.next(&mut remaining)? {
            let header = |name| {
                frame
                    .headers()
                    .iter()
                    .find(|h| h.name().as_str() == name)
                    .and_then(|h| h.value().as_string().ok())
                    .map(|s| s.as_str())
            };
            if matches!(header(":message-type"), Some("exception" | "error")) {
                // Error payloads may echo credentials/input. Persist only the
                // common classification, just as ModelClient does for HTTP errors.
                return Err(exception(
                    header(":exception-type")
                        .or_else(|| header(":error-code"))
                        .unwrap_or("unknown"),
                ));
            }
            if header(":message-type") != Some("event") {
                return Err(failure::interrupted(
                    "Bedrock EventStream has no event message type",
                ));
            }
            let kind = header(":event-type")
                .ok_or_else(|| failure::interrupted("Bedrock EventStream has no event type"))?;
            let data: Value = serde_json::from_slice(frame.payload()).map_err(|_| {
                failure::interrupted("Bedrock EventStream payload is not valid JSON")
            })?;
            on_delta.publish(delta_envelope(
                Provider::Bedrock,
                bedrock::PROVIDER,
                kind,
                &data,
                true,
            )).await?;
            // Keep consuming after an unsupported/malformed content block so a
            // later terminal metadata event can still account for this attempt.
            if assembly_error.is_none() {
                if let Err(error) = stream.push(kind, &data) {
                    assembly_error = Some(error);
                }
            }
        }
    }
    if !frames.bytes.is_empty() {
        return Err(failure::interrupted(
            "Bedrock stream ended within an EventStream frame",
        ));
    }
    if let Some(error) = assembly_error {
        return Err(error);
    }
    if stream.stopped {
        on_delta.finish_receiving();
    }
    super::processing::offload(move || stream.finish()).await
}

fn exception(kind: &str) -> HarnessError {
    let (code, retryable) = match kind {
        "throttlingException" | "ThrottlingException" => ("rate_limited", true),
        "internalServerException" | "serviceUnavailableException" | "modelStreamErrorException" => {
            ("service_unavailable", true)
        }
        "modelTimeoutException" => ("timeout", true),
        "accessDeniedException" => ("authentication", false),
        "validationException" => ("invalid_request", false),
        _ => ("invalid_response", false),
    };
    failure::model(code, "Bedrock returned an EventStream exception", retryable)
}

fn invalid(message: &str) -> HarnessError {
    failure::model("invalid_response", message, false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_smithy_eventstream::frame::write_message_to;
    use aws_smithy_types::event_stream::Message;

    #[test]
    fn verified_frames_survive_corrupt_tail_in_the_same_network_chunk() {
        let mut good = Vec::new();
        write_message_to(&Message::new(b"reported usage".to_vec()), &mut good).unwrap();
        let mut bad = good.clone();
        let last = bad.len() - 1;
        bad[last] ^= 1;
        let mut chunk = good;
        chunk.extend(bad);
        let mut frames = Frames::default();
        let mut remaining = chunk.as_slice();
        let observed = frames.next(&mut remaining).unwrap().unwrap();
        assert_eq!(observed.payload().as_ref(), b"reported usage");
        assert!(frames.next(&mut remaining).is_err());
        let mut too_large = u32::MAX.to_be_bytes().to_vec();
        too_large.push(0);
        assert!(Frames::default()
            .next(&mut too_large.as_slice())
            .is_err());
    }
}

#[derive(Default)]
struct Stream {
    started: bool,
    stopped: bool,
    blocks: BTreeMap<u64, Block>,
    raw: Value,
}
#[derive(Default)]
struct Block {
    closed: bool,
    content: Content,
}
#[derive(Default)]
enum Content {
    #[default]
    Empty,
    Text(String),
    Tool {
        id: String,
        name: String,
        input: String,
    },
    Reasoning {
        text: String,
        signature: String,
        redacted: Vec<u8>,
    },
}

impl Stream {
    fn push(&mut self, kind: &str, data: &Value) -> Result<()> {
        if kind == "messageStart" {
            if self.started || data["role"] != "assistant" {
                return Err(invalid("Bedrock stream has an invalid message start"));
            }
            self.started = true;
            self.raw = json!({});
            return Ok(());
        }
        if !self.started {
            return Err(invalid("Bedrock stream event precedes messageStart"));
        }
        if kind == "metadata" {
            if !self.stopped {
                return Err(invalid("Bedrock metadata precedes messageStop"));
            }
            for field in [
                "usage",
                "metrics",
                "trace",
                "performanceConfig",
                "serviceTier",
            ] {
                if let Some(value) = data.get(field) {
                    self.raw[field] = value.clone();
                }
            }
            return Ok(());
        }
        if self.stopped {
            return Err(invalid("Bedrock content follows messageStop"));
        }
        if kind == "messageStop" {
            if self.blocks.values().any(|b| !b.closed)
                || data["stopReason"].as_str().is_none_or(str::is_empty)
            {
                return Err(invalid(
                    "Bedrock messageStop has unfinished content or no stop reason",
                ));
            }
            self.stopped = true;
            self.raw["stopReason"] = data["stopReason"].clone();
            if let Some(value) = data.get("additionalModelResponseFields") {
                self.raw["additionalModelResponseFields"] = value.clone();
            }
            return Ok(());
        }
        let index = data["contentBlockIndex"]
            .as_u64()
            .ok_or_else(|| invalid("Bedrock content event has no block index"))?;
        if kind == "contentBlockStart" {
            if self.blocks.contains_key(&index) {
                return Err(invalid("Bedrock content block started twice"));
            }
            let tool = &data["start"]["toolUse"];
            let id = tool["toolUseId"].as_str().filter(|s| !s.is_empty());
            let name = tool["name"].as_str().filter(|s| !s.is_empty());
            let (Some(id), Some(name)) = (id, name) else {
                return Err(HarnessError::UnsupportedContent(
                    "Bedrock contentBlockStart requires a supported toolUse block".into(),
                ));
            };
            self.blocks.insert(
                index,
                Block {
                    closed: false,
                    content: Content::Tool {
                        id: id.into(),
                        name: name.into(),
                        input: String::new(),
                    },
                },
            );
            return Ok(());
        }
        if kind == "contentBlockStop" {
            let block = self
                .blocks
                .get_mut(&index)
                .filter(|b| !b.closed)
                .ok_or_else(|| invalid("Bedrock content block stopped without an open block"))?;
            block.closed = true;
            return Ok(());
        }
        if kind != "contentBlockDelta" {
            return Err(invalid("Bedrock stream has an unsupported event type"));
        }
        let block = self.blocks.entry(index).or_default();
        if block.closed {
            return Err(invalid("Bedrock delta follows contentBlockStop"));
        }
        let delta = &data["delta"];
        if let Some(text) = delta["text"].as_str() {
            if matches!(block.content, Content::Empty) {
                block.content = Content::Text(String::new());
            }
            let Content::Text(value) = &mut block.content else {
                return Err(invalid("Bedrock block changed content type"));
            };
            value.push_str(text);
        } else if let Some(input) = delta["toolUse"]["input"].as_str() {
            let Content::Tool { input: value, .. } = &mut block.content else {
                return Err(invalid("Bedrock tool input has no toolUse start"));
            };
            value.push_str(input);
        } else if let Some(reasoning) = delta.get("reasoningContent") {
            if matches!(block.content, Content::Empty) {
                block.content = Content::Reasoning {
                    text: String::new(),
                    signature: String::new(),
                    redacted: Vec::new(),
                };
            }
            let Content::Reasoning {
                text,
                signature,
                redacted,
            } = &mut block.content
            else {
                return Err(invalid("Bedrock block changed content type"));
            };
            if let Some(part) = reasoning["text"].as_str() {
                text.push_str(part);
            }
            if let Some(part) = reasoning["signature"].as_str() {
                signature.push_str(part);
            }
            if let Some(part) = reasoning["redactedContent"].as_str() {
                redacted.extend(
                    STANDARD
                        .decode(part)
                        .map_err(|_| invalid("Bedrock redacted reasoning is not valid base64"))?,
                );
            }
            if !redacted.is_empty() && (!text.is_empty() || !signature.is_empty()) {
                return Err(invalid(
                    "Bedrock reasoning block mixes redacted and visible content",
                ));
            }
        } else {
            return Err(HarnessError::UnsupportedContent("Bedrock stream contains an unsupported content delta; native events remain in the attempt history".into()));
        }
        Ok(())
    }
    fn finish(mut self) -> Result<ModelReply> {
        if !self.stopped {
            return Err(failure::interrupted(
                "Bedrock stream ended before messageStop",
            ));
        }
        let mut content = Vec::new();
        for block in self.blocks.into_values() {
            content.push(match block.content {
                Content::Text(text) => json!({"text":text}),
                Content::Tool { id, name, input } => {
                    let input: Value = serde_json::from_str(&input)
                        .map_err(|_| invalid("Bedrock tool input is not valid JSON"))?;
                    json!({"toolUse":{"toolUseId":id,"name":name,"input":input}})
                }
                Content::Reasoning {
                    text,
                    signature,
                    redacted,
                } if redacted.is_empty() => {
                    let mut reasoning = json!({"text":text});
                    if !signature.is_empty() {
                        reasoning["signature"] = json!(signature);
                    }
                    json!({"reasoningContent":{"reasoningText":reasoning}})
                }
                Content::Reasoning { redacted, .. } => {
                    json!({"reasoningContent":{"redactedContent":STANDARD.encode(redacted)}})
                }
                Content::Empty => return Err(invalid("Bedrock content block is empty")),
            });
        }
        self.raw["output"] = json!({"message":{"role":"assistant","content":content}});
        bedrock::parse_response(self.raw)
    }
}
