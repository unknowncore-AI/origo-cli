//! Match declared route capabilities against the request, never model branding.
//! Missing declarations remain unknown. Native adapters still decide whether
//! their wire format can carry the complete conversation without loss.
use aros_protocol::{ContentBlock, Message, MessageRole, ModelConfig, ToolSpec};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::BTreeSet;

use crate::{HarnessError, Result};

#[derive(Default, Serialize)]
pub(crate) struct Assessment {
    pub incompatible: Vec<Value>,
    pub unknown: BTreeSet<String>,
    pub estimated_input_tokens: Option<u64>,
}

impl Assessment {
    fn reject(&mut self, field: &str, required: Value, available: Value) {
        self.incompatible
            .push(json!({"field":field,"required":required,"available":available}));
    }

    fn support(&mut self, field: &str, supported: Option<bool>) {
        match supported {
            Some(false) => self.reject(field, json!(true), json!(false)),
            None => {
                self.unknown.insert(field.into());
            }
            Some(true) => {}
        }
    }

    pub(crate) fn check(&self) -> Result<()> {
        if self.incompatible.is_empty() {
            return Ok(());
        }
        Err(HarnessError::Model {
            code: "model_capability_mismatch".into(),
            message: format!(
                "configured route cannot satisfy request: {}",
                json!(self.incompatible)
            ),
            retryable: false,
            retry_after_ms: None,
            details: Default::default(),
        })
    }
}

pub(crate) fn validate(model: &ModelConfig) -> Result<()> {
    if model.context_window == Some(0) {
        return Err(HarnessError::Configuration(
            "context_window must be positive when known".into(),
        ));
    }
    if let Some(capabilities) = &model.capabilities {
        if capabilities.max_output_tokens == Some(0) {
            return Err(HarnessError::Configuration(
                "capabilities.max_output_tokens must be positive when known".into(),
            ));
        }
        for (name, values) in [
            ("input_modalities", &capabilities.input_modalities),
            ("unsupported_input_modalities", &capabilities.unsupported_input_modalities),
            ("reasoning_efforts", &capabilities.reasoning_efforts),
        ] {
            if values
                .as_ref()
                .is_some_and(|values| values.iter().any(|v| v.trim().is_empty()))
            {
                return Err(HarnessError::Configuration(format!(
                    "capabilities.{name} cannot contain empty values"
                )));
            }
        }
    }
    Ok(())
}

/// The native value overrides the common output setting exactly as in each
/// existing adapter, including required provider defaults. None means the
/// request leaves output length unspecified; it does not declare model capacity.
pub(crate) fn output_limit(model: &ModelConfig) -> Option<u64> {
    let body = json!(model.extra_body);
    let paths: &[&str] = match model.provider.as_str() {
        "openai_responses" | "azure_responses" => &["/max_output_tokens"],
        "anthropic" | "cohere" => &["/max_tokens"],
        "gemini" | "vertex_gemini" => &["/generationConfig/maxOutputTokens"],
        "bedrock_converse" => &["/inferenceConfig/maxTokens"],
        "ollama" => &["/options/num_predict"],
        _ => &["/max_completion_tokens", "/max_tokens"],
    };
    for path in paths {
        if let Some(value) = body.pointer(path) {
            return value.as_u64().filter(|v| *v > 0);
        }
    }
    crate::model_defaults::output_limit(model)
}

#[derive(Default)]
struct Reasoning {
    enabled: Option<bool>,
    effort: Option<String>,
}

fn reasoning(model: &ModelConfig) -> Reasoning {
    let body = json!(model.extra_body);
    let mut result = Reasoning::default();
    // These are native parameter spellings, not a model capability catalog or
    // a cross-provider ranking of similarly named effort levels.
    for path in [
        "/reasoning_effort",
        "/reasoning/effort",
        "/output_config/effort",
        "/generationConfig/thinkingConfig/thinkingLevel",
        "/additionalModelRequestFields/reasoning_effort",
        "/additionalModelRequestFields/output_config/effort",
    ] {
        if let Some(effort) = body.pointer(path).and_then(Value::as_str) {
            result.effort = Some(effort.into());
            result.enabled = Some(!matches!(effort, "none" | "disabled"));
            break;
        }
    }
    for path in [
        "/thinking/type",
        "/additionalModelRequestFields/thinking/type",
        "/additionalModelRequestFields/reasoning_config/type",
    ] {
        match body.pointer(path).and_then(Value::as_str) {
            Some("enabled" | "adaptive") => result.enabled = Some(true),
            Some("disabled") => result.enabled = Some(false),
            _ => {}
        }
    }
    for path in ["/think", "/enable_thinking", "/thinking/enabled"] {
        if let Some(value) = body.pointer(path) {
            if let Some(enabled) = value.as_bool() {
                result.enabled = Some(enabled);
            } else if let Some(effort) = value.as_str() {
                result.enabled = Some(!matches!(effort, "none" | "disabled"));
                result.effort = Some(effort.into());
            }
        }
    }
    if let Some(budget) = body
        .pointer("/generationConfig/thinkingConfig/thinkingBudget")
        .and_then(Value::as_i64)
    {
        result.enabled = Some(budget != 0);
    }
    result
}

fn modality(media_type: Option<&str>) -> &str {
    match media_type
        .and_then(|value| value.split_once('/'))
        .map(|(kind, _)| kind)
    {
        Some("image") => "image",
        Some("audio") => "audio",
        Some("video") => "video",
        _ => "document",
    }
}

fn native_modalities(value: &Value, modalities: &mut BTreeSet<String>) -> bool {
    if value.is_string() {
        modalities.insert("text".into());
        return true;
    }
    if let Some(values) = value.as_array() {
        return values
            .iter()
            .fold(true, |known, v| native_modalities(v, modalities) && known);
    }
    let mut known = false;
    if let Some(kind) = value.get("type").and_then(Value::as_str) {
        let name = match kind {
            "text" | "input_text" | "output_text" | "thinking" | "redacted_thinking"
            | "reasoning" => Some("text"),
            "image" | "image_url" | "input_image" => Some("image"),
            "audio" | "input_audio" => Some("audio"),
            "video" | "input_video" => Some("video"),
            "file" | "input_file" | "document" => Some("document"),
            _ => None,
        };
        if let Some(name) = name {
            modalities.insert(name.into());
            known = true;
        }
    }
    for name in ["image", "audio", "video", "document"] {
        if value.get(name).is_some_and(Value::is_object) {
            modalities.insert(name.into());
            known = true;
        }
    }
    if value.get("text").is_some_and(Value::is_string) {
        modalities.insert("text".into());
        known = true;
    }
    if value
        .get("images")
        .and_then(Value::as_array)
        .is_some_and(|images| !images.is_empty())
    {
        modalities.insert("image".into());
        known = true;
    }
    for field in ["inlineData", "fileData"] {
        if let Some(data) = value.get(field) {
            if let Some(mime) = data.get("mimeType").and_then(Value::as_str) {
                modalities.insert(modality(Some(mime)).into());
                known = true;
            }
        }
    }
    for field in ["content", "parts"] {
        if let Some(content) = value.get(field) {
            known = native_modalities(content, modalities);
        }
    }
    known
}

pub(crate) fn assess(
    model: &ModelConfig,
    required_model: &ModelConfig,
    messages: &[Message],
    tools: &[ToolSpec],
    input_estimate: Option<u64>,
) -> Assessment {
    let messages = super::input::project(model, messages);
    let messages = messages.as_ref();
    let mut result = Assessment {
        estimated_input_tokens: input_estimate,
        ..Default::default()
    };
    let caps = model.capabilities.as_ref();
    let mut modalities = BTreeSet::<String>::new();
    let needs_tools = !tools.is_empty()
        || messages
            .iter()
            .any(|m| !m.tool_calls.is_empty() || m.role == MessageRole::Tool);
    if needs_tools {
        result.support("tool_use", caps.and_then(|c| c.tool_use));
    }
    for message in messages {
        for content in &message.content {
            let name = match content {
                ContentBlock::Text { .. } => "text",
                ContentBlock::Image { .. } => "image",
                ContentBlock::Audio { .. } => "audio",
                ContentBlock::File { source } => modality(Some(source.media_type.as_str())),
                ContentBlock::Native { data, .. } => {
                    if !native_modalities(data, &mut modalities) {
                        result.unknown.insert("native_input_modalities".into());
                    }
                    continue;
                }
            };
            modalities.insert(name.into());
        }
        // These native fields are sent by the existing adapters independently
        // of canonical content. A known text-only declaration must not be
        // bypassed by storing the same image in an extension instead.
        for field in ["response_output", "images", "audio"] {
            if let Some(value) = message.provider_extensions.get(field) {
                let known = match field {
                    "images" if value.as_array().is_some_and(|images| !images.is_empty()) => {
                        modalities.insert("image".into());
                        true
                    }
                    "audio" if value.is_object() => {
                        modalities.insert("audio".into());
                        true
                    }
                    "response_output" => native_modalities(value, &mut modalities),
                    _ => false,
                };
                if !known {
                    result.unknown.insert("native_input_modalities".into());
                }
            }
        }
    }
    let unsupported = caps.and_then(|caps| caps.unsupported_input_modalities.as_ref());
    for required in &modalities {
        if unsupported.is_some_and(|values| values.contains(required)) {
            result.reject("input_modalities", json!(required), json!({"unsupported":required}));
        }
    }
    if let Some(supported) = caps.and_then(|c| c.input_modalities.as_ref()) {
        for required in &modalities {
            if !supported.contains(required) {
                result.reject("input_modalities", json!(required), json!(supported));
            }
        }
    } else if !modalities.is_empty() {
        result.unknown.insert("input_modalities".into());
    }

    let output = output_limit(model);
    let required_output = output_limit(required_model);
    if let (Some(required), Some(selected)) = (required_output, output) {
        if selected < required {
            result.reject("requested_output_tokens", json!(required), json!(selected));
        }
    } else if required_output.is_some() {
        result.unknown.insert("requested_output_tokens".into());
    }
    let floor = output.into_iter().chain(required_output).max();
    if let Some(required) = floor {
        if let Some(available) = caps.and_then(|c| c.max_output_tokens) {
            if available < required {
                result.reject("max_output_tokens", json!(required), json!(available));
            }
        } else {
            result.unknown.insert("max_output_tokens".into());
        }
    }
    if let Some(window) = model.context_window {
        let minimum = input_estimate
            .unwrap_or(0)
            .saturating_add(floor.unwrap_or(0));
        if minimum > window {
            result.reject(
                "context_window",
                json!({"tokens":minimum,"input_estimated":input_estimate.is_some()}),
                json!(window),
            );
        }
        if input_estimate.is_none() {
            result.unknown.insert("input_token_requirement".into());
        }
    } else {
        result.unknown.insert("context_window".into());
    }

    let requested = reasoning(required_model);
    let mut candidate = reasoning(model);
    if candidate.enabled.is_none() && caps.and_then(|c| c.reasoning) == Some(false) {
        candidate.enabled = Some(false);
    }
    if let (Some(required), Some(selected)) = (requested.enabled, candidate.enabled) {
        if required != selected {
            result.reject("reasoning_mode", json!(required), json!(selected));
        }
    } else if requested.enabled.is_some() && candidate.enabled.is_none() {
        result.unknown.insert("configured_reasoning_mode".into());
    }
    if candidate.enabled == Some(true) || requested.enabled == Some(true) {
        result.support("reasoning", caps.and_then(|c| c.reasoning));
    }
    if candidate.enabled == Some(false) || requested.enabled == Some(false) {
        let supported = caps.and_then(|c| {
            if c.reasoning == Some(false) {
                Some(true)
            } else {
                c.reasoning_disable
            }
        });
        result.support("reasoning_disable", supported);
    }
    if let Some(effort) = candidate.effort {
        if let Some(supported) = caps.and_then(|c| c.reasoning_efforts.as_ref()) {
            if !supported.contains(&effort) {
                result.reject("reasoning_effort", json!(effort), json!(supported));
            }
        } else {
            result.unknown.insert("reasoning_efforts".into());
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use aros_protocol::ModelCapabilities;

    #[test]
    fn native_output_override_is_checked_against_both_capacity_limits() {
        let mut model = ModelConfig {
            max_output_tokens: Some(64),
            context_window: Some(2048),
            capabilities: Some(ModelCapabilities {
                max_output_tokens: Some(1024),
                ..Default::default()
            }),
            ..Default::default()
        };
        model
            .extra_body
            .insert("max_completion_tokens".into(), json!(4096));
        let assessment = assess(&model, &model, &[], &[], None);
        assert_eq!(output_limit(&model), Some(4096));
        assert!(assessment
            .incompatible
            .iter()
            .any(|v| v["field"] == "max_output_tokens"));
        assert!(assessment
            .incompatible
            .iter()
            .any(|v| v["field"] == "context_window"));
        model
            .extra_body
            .insert("max_completion_tokens".into(), json!(512));
        assert!(assess(&model, &model, &[], &[], None).check().is_ok());
    }

    #[test]
    fn explicit_disabled_reasoning_distinguishes_unsupported_unknown_and_non_reasoning() {
        let mut required = ModelConfig {
            provider: "ollama".into(),
            ..Default::default()
        };
        required.extra_body.insert("think".into(), json!(false));
        let mut candidate = ModelConfig::default();
        let unknown = assess(&candidate, &required, &[], &[], None);
        assert!(unknown.check().is_ok());
        assert!(unknown.unknown.contains("reasoning_disable"));
        candidate.capabilities = Some(ModelCapabilities {
            reasoning_disable: Some(false),
            ..Default::default()
        });
        assert!(assess(&candidate, &required, &[], &[], None)
            .check()
            .is_err());
        candidate.capabilities.as_mut().unwrap().reasoning = Some(false);
        let non_reasoning = assess(&candidate, &required, &[], &[], None);
        assert!(non_reasoning.check().is_ok());
        assert!(!non_reasoning.unknown.contains("reasoning_disable"));
        candidate
            .extra_body
            .insert("reasoning_effort".into(), json!("high"));
        assert!(assess(&candidate, &required, &[], &[], None)
            .check()
            .is_err());
    }

    #[test]
    fn native_extension_media_cannot_bypass_a_declared_text_only_route() {
        let model = ModelConfig {
            capabilities: Some(ModelCapabilities {
                input_modalities: Some(vec!["text".into()]),
                ..Default::default()
            }),
            ..Default::default()
        };
        for (field, value) in [
            (
                "response_output",
                json!([{"type":"message","role":"assistant","content":[{"type":"input_image","image_url":"data:image/png;base64,AAAA"}]}]),
            ),
            ("images", json!(["AAAA"])),
            ("audio", json!({"id":"audio-reference"})),
        ] {
            let message = Message {
                provider_extensions: [(field.into(), value)].into(),
                ..Default::default()
            };
            let result = assess(&model, &model, &[message], &[], None);
            assert_eq!(
                result
                    .incompatible
                    .iter()
                    .any(|v| v["field"] == "input_modalities"),
                field == "audio",
                "{field}"
            );
        }
    }
}
