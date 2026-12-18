use std::collections::{BTreeMap, BTreeSet};

use aros_protocol::{
    AssetRef, ContentBlock, Message, MessageRole, ModelConfig, RunSpec, ToolCall, Usage,
};
use reqwest::header::{HeaderMap, HeaderValue};
use serde_json::{json, Map, Value};
use uuid::Uuid;

use super::ModelReply;
use crate::{HarnessError, Result};

// A pinned compatibility version, not a claim about the latest API version.
const DEFAULT_API_VERSION: &str = "2023-06-01";

pub(super) fn endpoint(base: &str) -> String {
    if base.ends_with("/messages") {
        base.into()
    } else if base.ends_with("/v1") {
        format!("{base}/messages")
    } else {
        format!("{base}/v1/messages")
    }
}

fn api_version(model: &ModelConfig) -> Result<&str> {
    let version = model
        .provider_options
        .get("api_version")
        .map(|value| {
            value.as_str().ok_or_else(|| {
                HarnessError::Configuration(
                    "provider_options.api_version must be a date string".into(),
                )
            })
        })
        .transpose()?
        .unwrap_or(DEFAULT_API_VERSION);
    chrono::NaiveDate::parse_from_str(version, "%Y-%m-%d").map_err(|_| {
        HarnessError::Configuration("provider_options.api_version must use YYYY-MM-DD".into())
    })?;
    Ok(version)
}

pub(super) fn headers(model: &ModelConfig) -> Result<HeaderMap> {
    for name in model.provider_options.keys() {
        if !matches!(
            name.as_str(),
            "api_version"
                | "beta_features"
                | "workspace_id"
                | "api_key_header"
                | "query"
                | "catalog_url"
        ) {
            return Err(HarnessError::Configuration(format!(
                "unsupported Anthropic provider option {name}"
            )));
        }
    }
    let mut headers = HeaderMap::new();
    headers.insert(
        "anthropic-version",
        header_value(api_version(model)?, "api_version")?,
    );
    if let Some(value) = model.provider_options.get("beta_features") {
        let features: Vec<String> = serde_json::from_value(value.clone()).map_err(|_| {
            HarnessError::Configuration(
                "provider_options.beta_features must be an array of strings".into(),
            )
        })?;
        if features
            .iter()
            .any(|feature| feature.is_empty() || feature.contains(','))
        {
            return Err(HarnessError::Configuration(
                "beta_features entries must be nonempty individual feature names".into(),
            ));
        }
        if !features.is_empty() {
            headers.insert(
                "anthropic-beta",
                header_value(&features.join(","), "beta_features")?,
            );
        }
    }
    if let Some(value) = model.provider_options.get("workspace_id") {
        let workspace = value
            .as_str()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                HarnessError::Configuration(
                    "provider_options.workspace_id must be a nonempty string".into(),
                )
            })?;
        headers.insert(
            "anthropic-workspace-id",
            header_value(workspace, "workspace_id")?,
        );
    }
    Ok(headers)
}

fn header_value(value: &str, name: &str) -> Result<HeaderValue> {
    HeaderValue::from_str(value).map_err(|_| {
        HarnessError::Configuration(format!(
            "provider_options.{name} is not a valid HTTP header value"
        ))
    })
}

pub(super) fn request_body(spec: &RunSpec, messages: &[Message], tools: &[aros_protocol::ToolSpec]) -> Result<Value> {
    headers(&spec.model)?;
    let mut body: Map<String, Value> = spec.model.extra_body.clone().into_iter().collect();
    for name in ["model", "messages", "system", "tools", "stream"] {
        if body.contains_key(name) {
            return Err(HarnessError::InvalidRequest(format!(
                "extra_body must not replace harness-owned field {name}"
            )));
        }
    }
    if let Some(temperature) = spec.model.temperature {
        body.insert("temperature".into(), json!(temperature));
    }
    if api_version(&spec.model)? >= "2026-10-21"
        && ["temperature", "top_p", "top_k"]
            .iter()
            .any(|key| body.contains_key(*key))
    {
        return Err(HarnessError::Configuration("Anthropic API version 2026-10-21 and later rejects temperature, top_p and top_k; remove the configured sampling parameters or select a compatible API version".into()));
    }
    if !body.contains_key("max_tokens") {
        let limit = super::capabilities::output_limit(&spec.model);
        body.insert("max_tokens".into(), json!(limit));
    }
    if !body
        .get("max_tokens")
        .and_then(Value::as_u64)
        .is_some_and(|limit| limit > 0)
    {
        return Err(HarnessError::Configuration("Anthropic research requests require a positive max_output_tokens or extra_body.max_tokens".into()));
    }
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
    let mut system = Vec::new();
    let mut conversation: Vec<Value> = Vec::new();
    for message in messages {
        if matches!(message.role, MessageRole::System | MessageRole::Developer) {
            if !conversation.is_empty() {
                return Err(HarnessError::UnsupportedContent("mid-conversation system/developer instructions cannot be moved into Anthropic's initial system prompt".into()));
            }
            for block in &message.content {
                let block = content_block(block)?;
                if block["type"] != "text" {
                    return Err(HarnessError::UnsupportedContent(
                        "Anthropic system content must contain text blocks".into(),
                    ));
                }
                system.push(block);
            }
            continue;
        }
        let (role, mut content) = if message.role == MessageRole::Tool {
            let id = message.tool_call_id.as_deref().ok_or_else(|| {
                HarnessError::InvalidRequest("tool result is missing tool_call_id".into())
            })?;
            let provider_id = call_ids.get(id).ok_or_else(|| {
                HarnessError::InvalidRequest(
                    "tool result does not reference an assistant tool call".into(),
                )
            })?;
            (
                "user",
                vec![
                    json!({"type":"tool_result","tool_use_id":provider_id,"content":message.content.iter().map(content_block).collect::<Result<Vec<_>>>()?,"is_error":message.provider_extensions.get("is_error").and_then(Value::as_bool).unwrap_or(false)}),
                ],
            )
        } else {
            let role = if message.role == MessageRole::Assistant {
                "assistant"
            } else {
                "user"
            };
            (
                role,
                message
                    .content
                    .iter()
                    .map(content_block)
                    .collect::<Result<Vec<_>>>()?,
            )
        };
        if message.role == MessageRole::Assistant {
            let native_ids: BTreeSet<String> = content
                .iter()
                .filter(|block| block["type"] == "tool_use")
                .filter_map(|block| block["id"].as_str().map(str::to_owned))
                .collect();
            for call in &message.tool_calls {
                let id = call
                    .provider_call_id
                    .as_deref()
                    .unwrap_or(&call.tool_call_id);
                if !native_ids.contains(id) {
                    content.push(
                        json!({"type":"tool_use","id":id,"name":call.name,"input":call.arguments}),
                    );
                }
            }
        }
        // Parallel tool results belong to a single user turn. Subsequent human
        // text is appended after those blocks, preserving their required order.
        if let Some(previous) = conversation
            .last_mut()
            .filter(|previous| previous["role"] == role)
        {
            previous["content"]
                .as_array_mut()
                .expect("constructed content array")
                .extend(content);
        } else {
            conversation.push(json!({"role":role,"content":content}));
        }
    }
    if conversation.is_empty() {
        return Err(HarnessError::InvalidRequest(
            "Anthropic requires at least one conversational message".into(),
        ));
    }
    body.insert("model".into(), spec.model.model.clone().into());
    body.insert("stream".into(), false.into());
    body.insert("messages".into(), conversation.into());
    if !system.is_empty() {
        body.insert("system".into(), system.into());
    }
    if !tools.is_empty() {
        body.insert("tools".into(),tools.iter().map(|tool|json!({"name":tool.name,"description":tool.description,"input_schema":tool.input_schema})).collect::<Vec<_>>().into());
    }
    cache_defaults(&mut body);
    Ok(body.into())
}

fn cache_defaults(body: &mut Map<String, Value>) {
    let marked = |blocks: &Value| blocks.as_array().is_some_and(|items|
        items.iter().any(|item| item.get("cache_control").is_some()));
    if body.contains_key("cache_control")
        || body.get("system").is_some_and(marked)
        || body.get("tools").is_some_and(marked)
        || body.get("messages").and_then(Value::as_array).is_some_and(|messages|
            messages.iter().any(|message| marked(&message["content"])))
    {
        return;
    }
    body.insert("cache_control".into(), json!({"type":"ephemeral"}));
    for name in ["tools", "system"] {
        if let Some(last) = body.get_mut(name).and_then(Value::as_array_mut).and_then(|items| {
            items.iter_mut().rev().find(|item| {
                name == "tools" || item.get("text").and_then(Value::as_str).is_some_and(|text| !text.is_empty())
            })
        }) {
            last["cache_control"] = json!({"type":"ephemeral"});
        }
    }
}

fn content_block(block: &ContentBlock) -> Result<Value> {
    match block {
        ContentBlock::Text{text}=>Ok(json!({"type":"text","text":text})),
        ContentBlock::Image{source,detail}=>{
            if detail.is_some(){return Err(HarnessError::UnsupportedContent("Anthropic does not accept the generic image detail setting; use an explicit native image block".into()));}
            Ok(json!({"type":"image","source":asset_source(source)?}))
        },
        ContentBlock::File{source} if source.media_type=="application/pdf"=>Ok(json!({"type":"document","source":asset_source(source)?})),
        ContentBlock::Native{provider,data}=>{
            if provider!="anthropic"{return Err(HarnessError::UnsupportedContent("native content belongs to another provider; no lossless Anthropic conversion is installed".into()));}
            if !data.is_object()||data.get("type").and_then(Value::as_str).is_none(){return Err(HarnessError::UnsupportedContent("Anthropic native content must be an object with a type".into()));}
            Ok(data.clone())
        },
        ContentBlock::Audio{..}=>Err(HarnessError::UnsupportedContent("audio has no Anthropic Messages projection in this adapter".into())),
        ContentBlock::File{..}=>Err(HarnessError::UnsupportedContent("only PDF file references have an Anthropic projection; other file types need an explicit native document block".into())),
    }
}

fn asset_source(asset: &AssetRef) -> Result<Value> {
    if asset.uri.starts_with("https://") || asset.uri.starts_with("http://") {
        return Ok(json!({"type":"url","url":asset.uri}));
    }
    if let Some(data) = asset.uri.strip_prefix("data:") {
        let (metadata, body) = data.split_once(',').ok_or_else(|| {
            HarnessError::UnsupportedContent("asset data URI has no payload separator".into())
        })?;
        let media_type = metadata
            .strip_suffix(";base64")
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                HarnessError::UnsupportedContent(
                    "Anthropic embedded assets require a base64 data URI".into(),
                )
            })?;
        if media_type != asset.media_type {
            return Err(HarnessError::UnsupportedContent(
                "asset media_type differs from its data URI".into(),
            ));
        }
        return Ok(json!({"type":"base64","media_type":media_type,"data":body}));
    }
    Err(HarnessError::UnsupportedContent("local asset references need an explicit upload or byte transport; the adapter does not invent public URLs".into()))
}

pub(super) fn parse_response(raw: Value) -> Result<ModelReply> {
    if raw["role"] != "assistant" {
        return Err(HarnessError::Provider(
            "Anthropic response is not an assistant message".into(),
        ));
    }
    let blocks = raw["content"].as_array().ok_or_else(|| {
        HarnessError::Provider("Anthropic response content is not an array".into())
    })?;
    let mut content = Vec::new();
    let mut calls = Vec::new();
    let mut call_ids = BTreeSet::new();
    for block in blocks {
        let kind = block["type"].as_str().ok_or_else(|| {
            HarnessError::Provider("Anthropic response content block is missing type".into())
        })?;
        if kind == "tool_use" {
            let id = block["id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .ok_or_else(|| HarnessError::Provider("Anthropic tool_use is missing id".into()))?;
            if !call_ids.insert(id) {
                return Err(HarnessError::Provider(
                    "Anthropic response reused a tool_use id".into(),
                ));
            }
            let name = block["name"].as_str().ok_or_else(|| {
                HarnessError::Provider("Anthropic tool_use is missing name".into())
            })?;
            let arguments = block
                .get("input")
                .filter(|input| input.is_object())
                .ok_or_else(|| {
                    HarnessError::Provider("Anthropic tool_use input must be an object".into())
                })?;
            calls.push(ToolCall {
                tool_call_id: Uuid::new_v4().to_string(),
                name: name.into(),
                arguments: arguments.clone(),
                provider_call_id: Some(id.into()),
            });
        }
        // Plain text stays convenient for shared clients. Enriched text and
        // all signed/native blocks retain their exact fields and original order.
        if kind == "text" && block.as_object().is_some_and(|block| block.len() == 2) {
            let text = block["text"].as_str().ok_or_else(|| {
                HarnessError::Provider("Anthropic text block is missing text".into())
            })?;
            content.push(ContentBlock::Text { text: text.into() });
        } else {
            content.push(ContentBlock::Native {
                provider: "anthropic".into(),
                data: block.clone(),
            });
        }
    }
    let extensions = raw
        .as_object()
        .expect("validated object")
        .iter()
        .filter(|(key, _)| !matches!(key.as_str(), "role" | "content"))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let message = Message {
        message_id: Uuid::new_v4().to_string(),
        role: MessageRole::Assistant,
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

pub(super) fn finish_reason(raw: &Value) -> String {
    match raw["stop_reason"].as_str() {
        Some("end_turn" | "stop_sequence") => "stop".into(),
        Some("tool_use") => "tool_calls".into(),
        Some("max_tokens") => "output_limit".into(),
        Some("model_context_window_exceeded") => "context_limit".into(),
        Some(reason) => format!("anthropic:{reason}"),
        None => "anthropic:unknown".into(),
    }
}

pub(super) fn usage(raw: &Value) -> Usage {
    let usage = &raw["usage"];
    let cache = |key: &str| match usage.get(key) {
        None => Some(0),
        Some(value) => value.as_u64(),
    };
    let input_tokens = usage["input_tokens"]
        .as_u64()
        .zip(cache("cache_creation_input_tokens"))
        .and_then(|(a, b)| a.checked_add(b))
        .zip(cache("cache_read_input_tokens"))
        .and_then(|(a, b)| a.checked_add(b));
    let output_tokens = usage["output_tokens"].as_u64();
    let total_tokens = input_tokens
        .zip(output_tokens)
        .and_then(|(a, b)| a.checked_add(b));
    Usage {
        input_tokens,
        output_tokens,
        total_tokens,
    }
}
