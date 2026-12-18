//! Adapt a request view without changing saved messages or tool associations.
use std::borrow::Cow;

use aros_protocol::{ContentBlock, Message, MessageRole, ModelConfig};
use serde_json::{json, Value};

pub(crate) fn excludes_images(model: &ModelConfig) -> bool {
    model.capabilities.as_ref().is_some_and(|caps|
        caps.unsupported_input_modalities.as_ref()
            .is_some_and(|modalities| modalities.iter().any(|value| value == "image"))
        || caps.input_modalities.as_ref()
            .is_some_and(|modalities| !modalities.iter().any(|value| value == "image")))
}

fn native_image(value: &Value) -> bool {
    matches!(value.get("type").and_then(Value::as_str),
        Some("image" | "image_url" | "input_image"))
        || value.get("image").is_some_and(Value::is_object)
        || ["inlineData", "fileData"].iter().any(|field|
            value.get(field).and_then(|data| data.get("mimeType"))
                .and_then(Value::as_str).is_some_and(|mime| mime.starts_with("image/")))
}

fn contains_native_image(value: &Value) -> bool {
    if native_image(value) {
        return true;
    }
    if let Some(values) = value.as_array() {
        return values.iter().any(contains_native_image);
    }
    value.get("images").and_then(Value::as_array).is_some_and(|images| !images.is_empty())
        || ["content", "parts", "output"].iter().any(|field|
            value.get(field).is_some_and(contains_native_image))
}

pub(crate) fn contains_images(messages: &[Message]) -> bool {
    messages.iter().any(|message| message.content.iter().any(|block| match block {
        ContentBlock::Image { .. } => true,
        ContentBlock::File { source } => source.media_type.starts_with("image/"),
        ContentBlock::Native { data, .. } => contains_native_image(data),
        _ => false,
    }) || message.provider_extensions.get("images").and_then(Value::as_array)
        .is_some_and(|images| !images.is_empty())
        || message.provider_extensions.get("response_output").is_some_and(contains_native_image))
}

fn reference(position: &str, uri: Option<&str>) -> String {
    match uri.filter(|uri| !uri.is_empty() && !uri.starts_with("data:")) {
        Some(uri) => format!("[Image input unsupported; source: {uri}]"),
        None => format!("[Image input unsupported; original {position}]"),
    }
}

fn native_uri(value: &Value) -> Option<&str> {
    ["/image_url/url", "/image_url", "/source/url", "/source/uri",
        "/fileData/fileUri", "/image/source/s3Location/uri"].iter()
        .find_map(|path| value.pointer(path).and_then(Value::as_str))
}

fn native_text(provider: &str, role: &MessageRole, text: &str) -> Value {
    match provider {
        "gemini" | "vertex_gemini" | "bedrock_converse" => json!({"text":text}),
        "openai_responses" | "azure_responses" => json!({"type":
            if role == &MessageRole::Assistant { "output_text" } else { "input_text" }, "text":text}),
        _ => json!({"type":"text","text":text}),
    }
}

fn project_native(value: &mut Value, provider: &str, role: &MessageRole, text: &str) {
    if native_image(value) {
        *value = native_text(provider, role, text);
        return;
    }
    if let Some(values) = value.as_array_mut() {
        for value in values {
            project_native(value, provider, role, text);
        }
        return;
    }
    let Some(fields) = value.as_object_mut() else { return };
    let role = match fields.get("role").and_then(Value::as_str) {
        Some("assistant") => &MessageRole::Assistant,
        _ => role,
    };
    if fields.get("images").and_then(Value::as_array).is_some_and(|images| !images.is_empty()) {
        fields.remove("images");
        let content = fields.entry("content").or_insert(json!(""));
        if let Some(previous) = content.as_str() {
            *content = json!(format!("{previous}\n{text}"));
        } else if let Some(parts) = content.as_array_mut() {
            parts.push(native_text(provider, role, text));
        }
    }
    for field in ["content", "parts", "output"] {
        if let Some(value) = fields.get_mut(field) {
            project_native(value, provider, role, text);
        }
    }
}

pub(crate) fn project<'a>(model: &ModelConfig, messages: &'a [Message]) -> Cow<'a, [Message]> {
    if !excludes_images(model) || !contains_images(messages) {
        return Cow::Borrowed(messages);
    }
    let mut result = messages.to_vec();
    for (message_index, (message, original)) in result.iter_mut().zip(messages).enumerate() {
        for (index, block) in message.content.iter_mut().enumerate() {
            let position = format!("message {}, content block {}", message_index + 1, index + 1);
            match block {
                ContentBlock::Image { source, .. } => {
                    *block = ContentBlock::Text { text: reference(&position, Some(&source.uri)) };
                }
                ContentBlock::File { source } if source.media_type.starts_with("image/") => {
                    *block = ContentBlock::Text { text: reference(&position, Some(&source.uri)) };
                }
                ContentBlock::Native { provider, data } if contains_native_image(data) => {
                    let text = reference(&position, native_uri(data));
                    if native_image(data) {
                        *block = ContentBlock::Text { text };
                    } else {
                        project_native(data, provider, &original.role, &text);
                    }
                }
                _ => {}
            }
        }
        if message.provider_extensions.get("images").and_then(Value::as_array)
            .is_some_and(|images| !images.is_empty()) {
            message.provider_extensions.remove("images");
            message.content.push(ContentBlock::Text {
                text: reference(&format!("message {}, native images", message_index + 1), None),
            });
        }
        if let Some(value) = message.provider_extensions.get_mut("response_output") {
            project_native(value, &model.provider, &original.role,
                &reference(&format!("message {}, native response output", message_index + 1), None));
        }
    }
    Cow::Owned(result)
}
