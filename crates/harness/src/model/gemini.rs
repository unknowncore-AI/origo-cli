//! Native Gemini GenerateContent REST projection. No provider SDK or agent loop.
use std::collections::{BTreeMap, BTreeSet};

use aros_protocol::{
    AssetRef, ContentBlock, Message, MessageRole, ModelConfig, RunSpec, ToolCall, Usage,
};
use serde_json::{json, Map, Value};
use uuid::Uuid;

use super::{failure, ModelReply};
use crate::{HarnessError, Result};

pub(super) fn endpoint(model: &ModelConfig, stream: bool) -> Result<reqwest::Url> {
    if let Some(url) = super::cloud::endpoint(model, stream)? {
        return Ok(url);
    }
    let mut url = reqwest::Url::parse(&model.base_url)
        .map_err(|_| HarnessError::Configuration("invalid Gemini base_url".into()))?;
    let action = if stream {
        "streamGenerateContent"
    } else {
        "generateContent"
    };
    let base = url.path().trim_end_matches('/');
    let model_name = model.model.strip_prefix("models/").unwrap_or(&model.model);
    if model_name.is_empty() || model_name.contains(['/', '?', '#']) {
        return Err(HarnessError::Configuration(
            "Gemini model must be a model name or models/<name>".into(),
        ));
    }
    let path = if let Some((prefix, _)) = base.rsplit_once(':') {
        if base.ends_with(":generateContent") || base.ends_with(":streamGenerateContent") {
            // ModelConfig.model remains authoritative even with a full action URL.
            let root = prefix
                .rsplit_once("/models/")
                .map(|(root, _)| root)
                .ok_or_else(|| {
                    HarnessError::Configuration(
                        "Gemini action URL must contain /models/<name>".into(),
                    )
                })?;
            format!("{root}/models/{model_name}:{action}")
        } else {
            return Err(HarnessError::Configuration(
                "unrecognized Gemini action URL".into(),
            ));
        }
    } else {
        let root = if base.is_empty() { "/v1beta" } else { base };
        format!("{root}/models/{model_name}:{action}")
    };
    url.set_path(&path);
    let params: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(name, _)| name != "alt")
        .map(|(name, value)| (name.into_owned(), value.into_owned()))
        .collect();
    url.set_query(None);
    if !params.is_empty() || stream {
        let mut query = url.query_pairs_mut();
        query.extend_pairs(params);
        if stream {
            query.append_pair("alt", "sse");
        }
    }
    Ok(url)
}

pub(super) fn request_body(spec: &RunSpec, messages: &[Message], tools: &[aros_protocol::ToolSpec]) -> Result<Value> {
    endpoint(&spec.model, false)?;
    let mut body: Map<String, Value> = spec.model.extra_body.clone().into_iter().collect();
    for reserved in ["model", "contents", "systemInstruction", "tools", "stream"] {
        if body.contains_key(reserved) {
            return Err(HarnessError::InvalidRequest(format!(
                "extra_body must not replace harness-owned field {reserved}"
            )));
        }
    }
    let calls: BTreeMap<&str, &ToolCall> = messages
        .iter()
        .flat_map(|m| &m.tool_calls)
        .map(|call| (call.tool_call_id.as_str(), call))
        .collect();
    let mut system = Vec::new();
    let mut contents: Vec<Value> = Vec::new();
    for message in messages {
        if matches!(message.role, MessageRole::System | MessageRole::Developer) {
            if !contents.is_empty() {
                return Err(HarnessError::UnsupportedContent(
                    "mid-conversation instructions cannot be moved to Gemini systemInstruction"
                        .into(),
                ));
            }
            for block in &message.content {
                let part = part(block)?;
                if part.get("text").is_none() {
                    return Err(HarnessError::UnsupportedContent(
                        "Gemini systemInstruction accepts text".into(),
                    ));
                }
                system.push(part);
            }
            continue;
        }
        let role = if message.role == MessageRole::Assistant {
            "model"
        } else {
            "user"
        };
        let mut parts = if message.role == MessageRole::Tool {
            let id = message.tool_call_id.as_deref().ok_or_else(|| {
                HarnessError::InvalidRequest("tool result is missing tool_call_id".into())
            })?;
            let call = calls.get(id).ok_or_else(|| {
                HarnessError::InvalidRequest(
                    "tool result has no matching Gemini function call".into(),
                )
            })?;
            let mut texts = Vec::new();
            let mut media = Vec::new();
            let runtime = message.provider_extensions.get(crate::runtime_observation::USAGE_EXTENSION);
            let runtime_index = runtime.and_then(|value| value["content_index"].as_u64());
            for (index, block) in message.content.iter().enumerate() {
                if runtime_index == Some(index as u64) {
                    continue;
                }
                match block {
                    ContentBlock::Text { text } => texts.push(text.as_str()),
                    _ => {
                        let part = part(block)?;
                        if part.as_object().is_some_and(|part| part.len() == 1)
                            && part.get("inlineData").is_some_and(Value::is_object)
                        {
                            media.push(part);
                        } else {
                            return Err(HarnessError::UnsupportedContent("Gemini functionResponse media requires inlineData bytes; remote URLs need explicit upload or byte transport".into()));
                        }
                    }
                }
            }
            let text = texts.join("\n");
            let output = serde_json::from_str::<Value>(&text).unwrap_or(Value::String(text));
            let error = message
                .provider_extensions
                .get("is_error")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let mut response = json!({"name":call.name,"response":if error { json!({"error":output}) } else { json!({"result":output}) }});
            if let Some(runtime) = runtime {
                response["response"]["runtime_usage"] = runtime["facts"].clone();
            }
            if let Some(id) = &call.provider_call_id {
                response["id"] = json!(id);
            }
            if !media.is_empty() {
                response["parts"] = media.into();
            }
            vec![json!({"functionResponse":response})]
        } else {
            message
                .content
                .iter()
                .map(part)
                .collect::<Result<Vec<_>>>()?
        };
        if message.role == MessageRole::Assistant {
            let mut represented = BTreeSet::new();
            for call in &message.tool_calls {
                let existing = parts
                    .iter()
                    .enumerate()
                    .find(|(i, part)| {
                        !represented.contains(i)
                            && part["functionCall"]["name"] == call.name
                            && (part["functionCall"].get("args") == Some(&call.arguments)
                                || (part["functionCall"].get("args").is_none()
                                    && call
                                        .arguments
                                        .as_object()
                                        .is_some_and(|args| args.is_empty())))
                            && call
                                .provider_call_id
                                .as_ref()
                                .is_none_or(|id| part["functionCall"]["id"] == *id)
                    })
                    .map(|(i, _)| i);
                if let Some(i) = existing {
                    represented.insert(i);
                } else {
                    let mut function = json!({"name":call.name,"args":call.arguments});
                    if let Some(id) = &call.provider_call_id {
                        function["id"] = json!(id);
                    }
                    parts.push(json!({"functionCall":function}));
                    represented.insert(parts.len() - 1);
                }
            }
        }
        if let Some(previous) = contents.last_mut().filter(|v| v["role"] == role) {
            // Only join the outer content turn; signed parts are never merged.
            previous["parts"]
                .as_array_mut()
                .expect("parts array")
                .extend(parts);
        } else {
            contents.push(json!({"role":role,"parts":parts}));
        }
    }
    if contents.is_empty() {
        return Err(HarnessError::InvalidRequest(
            "Gemini requires conversational content".into(),
        ));
    }
    body.insert("contents".into(), contents.into());
    if !system.is_empty() {
        body.insert("systemInstruction".into(), json!({"parts":system}));
    }
    if !tools.is_empty() {
        let declarations: Vec<_> = tools.iter().map(|tool| json!({"name":tool.name,"description":tool.description,"parametersJsonSchema":tool.input_schema})).collect();
        body.insert(
            "tools".into(),
            json!([{"functionDeclarations":declarations}]),
        );
    }
    if spec.model.temperature.is_some() || spec.model.max_output_tokens.is_some() {
        let config = body
            .entry("generationConfig")
            .or_insert(json!({}))
            .as_object_mut()
            .ok_or_else(|| {
                HarnessError::InvalidRequest("Gemini generationConfig must be an object".into())
            })?;
        if let Some(value) = spec.model.temperature {
            config.entry("temperature").or_insert(json!(value));
        }
        if let Some(value) = spec.model.max_output_tokens {
            config.entry("maxOutputTokens").or_insert(json!(value));
        }
    }
    Ok(body.into())
}

fn part(block: &ContentBlock) -> Result<Value> {
    match block {
        ContentBlock::Text { text } => Ok(json!({"text":text})),
        ContentBlock::Native { provider, data } if provider == "gemini" && data.is_object() => Ok(data.clone()),
        ContentBlock::Native { .. } => Err(HarnessError::UnsupportedContent("Gemini native parts require provider=gemini and an object; native context is not translated between providers".into())),
        ContentBlock::Image { source, detail } => {
            if detail.is_some() { return Err(HarnessError::UnsupportedContent("Gemini image detail needs its native mediaResolution configuration".into())); }
            asset(source)
        },
        ContentBlock::Audio { source, transcript } => {
            if transcript.is_some() { return Err(HarnessError::UnsupportedContent("supply a Gemini audio transcript as a separate text block".into())); }
            asset(source)
        },
        ContentBlock::File { source } => asset(source),
    }
}

fn asset(source: &AssetRef) -> Result<Value> {
    if let Some(data) = source.uri.strip_prefix("data:") {
        if let Some((mime, bytes)) = data.split_once(";base64,") {
            if !source.media_type.is_empty() && source.media_type != mime {
                return Err(HarnessError::UnsupportedContent(
                    "asset media type differs from its data URI".into(),
                ));
            }
            return Ok(json!({"inlineData":{"mimeType":mime,"data":bytes}}));
        }
    } else if (source.uri.starts_with("https://")
        || source.uri.starts_with("http://")
        || source.uri.starts_with("gs://"))
        && !source.media_type.is_empty()
    {
        return Ok(json!({"fileData":{"mimeType":source.media_type,"fileUri":source.uri}}));
    }
    Err(HarnessError::UnsupportedContent("Gemini assets require a base64 data URI or provider-accessible URI with media_type; local files need explicit upload".into()))
}

pub(super) fn parse_response(raw: Value) -> Result<ModelReply> {
    let candidate = raw
        .pointer("/candidates/0")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            failure::model(
                "invalid_response",
                "Gemini returned no candidate (see retained provider feedback)",
                false,
            )
        })?;
    let parts = candidate
        .get("content")
        .and_then(|v| v.get("parts"))
        .and_then(Value::as_array);
    let mut content = Vec::new();
    let mut tool_calls = Vec::new();
    let mut ids = BTreeSet::new();
    if let Some(parts) = parts {
        for part in parts {
            if let Some(call) = part.get("functionCall") {
                let name = call["name"]
                    .as_str()
                    .filter(|name| !name.is_empty())
                    .ok_or_else(|| {
                        failure::model(
                            "invalid_response",
                            "Gemini functionCall is missing name",
                            false,
                        )
                    })?;
                let arguments = match call.get("args") {
                    None => json!({}), // Optional protobuf Struct: absent means no arguments.
                    Some(args) if args.is_object() => args.clone(),
                    Some(_) => {
                        return Err(failure::model(
                            "invalid_response",
                            "Gemini functionCall arguments must be a complete JSON object",
                            false,
                        ))
                    }
                };
                let provider_call_id = call["id"].as_str().map(str::to_owned);
                if provider_call_id
                    .as_ref()
                    .is_some_and(|id| !ids.insert(id.clone()))
                {
                    return Err(failure::model(
                        "invalid_response",
                        "Gemini repeated a functionCall id",
                        false,
                    ));
                }
                tool_calls.push(ToolCall {
                    tool_call_id: Uuid::new_v4().to_string(),
                    name: name.into(),
                    arguments,
                    provider_call_id,
                });
            }
            if part.as_object().is_some_and(|part| part.len() == 1) && part["text"].is_string() {
                content.push(ContentBlock::Text {
                    text: part["text"].as_str().expect("text").into(),
                });
            } else {
                content.push(ContentBlock::Native {
                    provider: "gemini".into(),
                    data: part.clone(),
                });
            }
        }
    }
    let message = Message {
        message_id: Uuid::new_v4().to_string(),
        role: MessageRole::Assistant,
        content,
        tool_calls,
        tool_call_id: None,
        provider_extensions: [(
            "candidate".into(),
            Value::Object(
                candidate
                    .iter()
                    .filter(|(key, _)| key.as_str() != "content")
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect(),
            ),
        )]
        .into(),
    };
    Ok(ModelReply {
        usage: usage(&raw),
        finish_reason: finish_reason(&raw),
        raw,
        message,
    })
}

pub(super) fn usage(raw: &Value) -> Usage {
    let value = &raw["usageMetadata"];
    let optional = |key: &str| match value.get(key) {
        None => Some(0),
        Some(v) => v.as_u64(),
    };
    let input_tokens = value["promptTokenCount"]
        .as_u64()
        .zip(optional("toolUsePromptTokenCount"))
        .and_then(|(a, b)| a.checked_add(b));
    let output_tokens = value["candidatesTokenCount"]
        .as_u64()
        .zip(optional("thoughtsTokenCount"))
        .and_then(|(a, b)| a.checked_add(b));
    Usage {
        input_tokens,
        output_tokens,
        total_tokens: value["totalTokenCount"].as_u64(),
    }
}

pub(super) fn finish_reason(raw: &Value) -> String {
    match raw
        .pointer("/candidates/0/finishReason")
        .and_then(Value::as_str)
    {
        Some("STOP")
            if raw
                .pointer("/candidates/0/content/parts")
                .and_then(Value::as_array)
                .is_some_and(|parts| {
                    parts.iter().any(|part| part.get("functionCall").is_some())
                }) =>
        {
            "tool_calls".into()
        }
        Some("STOP") => "stop".into(),
        Some("MAX_TOKENS") => "output_limit".into(),
        Some(reason) => format!("gemini:{reason}"),
        None => "gemini:unknown".into(),
    }
}

#[derive(Default)]
pub(super) struct Stream {
    raw: Map<String, Value>,
    candidates: BTreeMap<u64, Value>,
}

impl Stream {
    pub fn push(&mut self, event: &Value) -> Result<()> {
        for (key, value) in event
            .as_object()
            .ok_or_else(|| failure::interrupted("Gemini stream chunk is not an object"))?
        {
            if key != "candidates" {
                self.raw.insert(key.clone(), value.clone());
            }
        }
        if let Some(candidates) = event["candidates"].as_array() {
            for candidate in candidates {
                let index = candidate["index"].as_u64().unwrap_or(0);
                let target = self
                    .candidates
                    .entry(index)
                    .or_insert(json!({"index":index,"content":{"role":"model","parts":[]}}));
                for (key, value) in candidate
                    .as_object()
                    .ok_or_else(|| failure::interrupted("Gemini candidate is not an object"))?
                {
                    if key == "content" {
                        if let Some(parts) = value["parts"].as_array() {
                            // Empty text plus thoughtSignature is significant.
                            target["content"]["parts"]
                                .as_array_mut()
                                .expect("parts array")
                                .extend(parts.clone());
                        }
                        for (key, field) in value.as_object().ok_or_else(|| {
                            failure::interrupted("Gemini content is not an object")
                        })? {
                            if key != "parts" {
                                target["content"][key] = field.clone();
                            }
                        }
                    } else {
                        target[key] = value.clone();
                    }
                }
            }
        }
        Ok(())
    }

    pub fn finish(mut self) -> Result<ModelReply> {
        if self.candidates.is_empty()
            || self
                .candidates
                .values()
                .any(|value| value["finishReason"].as_str().is_none())
        {
            return Err(failure::interrupted(
                "Gemini stream ended without candidate finishReason",
            ));
        }
        self.raw
            .insert("candidates".into(), self.candidates.into_values().collect());
        parse_response(self.raw.into())
    }
}
