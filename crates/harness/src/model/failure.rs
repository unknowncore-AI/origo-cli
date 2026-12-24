//! Provider failures are classified here; retry scheduling belongs to Harness.
use reqwest::header::HeaderMap;
use serde_json::Value;

use aros_protocol::ErrorInfo;
use crate::HarnessError;

/// Request-local context for provider errors. The buffered body is shared with the
/// request and inspected only after failure; it is never persisted in an error.
pub(super) struct HttpErrorContext {
    secrets: Vec<String>,
    body: Option<reqwest::Body>,
}

impl HttpErrorContext {
    pub(super) fn new(request: &reqwest::Request) -> Self {
        let mut secrets = Vec::new();
        for (name, value) in request.headers() {
            if value.is_sensitive()
                || matches!(
                    name.as_str(),
                    "authorization" | "proxy-authorization" | "cookie"
                )
            {
                if let Ok(value) = value.to_str() {
                    secrets.push(value.to_owned());
                    if let Some(token) = value
                        .strip_prefix("Bearer ")
                        .or_else(|| value.strip_prefix("Basic "))
                    {
                        secrets.push(token.to_owned());
                    }
                    // SigV4 errors can echo the access ID or signature alone.
                    for key in ["Credential=", "Signature="] {
                        if let Some((_, value)) = value.split_once(key) {
                            secrets.push(
                                value
                                    .split([',', '/', ' '])
                                    .next()
                                    .unwrap_or_default()
                                    .into(),
                            );
                        }
                    }
                }
            }
        }
        for (name, value) in request.url().query_pairs() {
            if matches!(
                name.to_ascii_lowercase().as_str(),
                "key" | "api_key" | "apikey" | "api-key" | "token" | "access_token"
            ) {
                secrets.push(value.into_owned());
            }
        }
        secrets.retain(|value| !value.is_empty());
        let encoded: Vec<_> = secrets
            .iter()
            .map(|value| {
                percent_encoding::utf8_percent_encode(value, percent_encoding::NON_ALPHANUMERIC)
                    .to_string()
            })
            .collect();
        secrets.extend(encoded);
        secrets.sort_by_key(|value| std::cmp::Reverse(value.len()));
        secrets.dedup();
        Self {
            secrets,
            body: request
                .try_clone()
                .and_then(|mut request| request.body_mut().take()),
        }
    }

    pub(super) fn http(
        self,
        status: u16,
        bytes: &[u8],
        retry_after: Option<u64>,
    ) -> HarnessError {
        let body = serde_json::from_slice::<Value>(bytes)
            .ok()
            .or_else(|| xml_error(bytes))
            .unwrap_or(Value::Null);
        let mut error = self.provider(Some(status), &body, retry_after);
        if let HarnessError::Model { details, .. } = &mut error {
            if matches!(status, 401 | 402 | 403 | 429) {
                details.insert("generation_rejected".into(), true.into());
            }
        }
        error
    }

    pub(super) fn provider(
        &self,
        status: Option<u16>,
        body: &Value,
        retry_after: Option<u64>,
    ) -> HarnessError {
        let error = body.get("error").unwrap_or(body);
        let request: Option<Value> = self
            .body
            .as_ref()
            .and_then(reqwest::Body::as_bytes)
            .and_then(|bytes| serde_json::from_slice(bytes).ok());
        let mut result = provider(status, body, retry_after, request.as_ref());
        let mut contents = Vec::new();
        if let Some(request) = &request {
            for key in [
                "messages",
                "contents",
                "input",
                "system",
                "systemInstruction",
                "prompt",
            ] {
                if let Some(value) = request.get(key) {
                    request_strings(value, &mut contents);
                }
            }
        }
        let mut details = Vec::new();
        let mut fields = serde_json::Map::new();
        for name in ["code", "type", "status", "param", "message"] {
            let value = error
                .get(name)
                .or_else(|| (name == "code").then(|| error.get("__type")).flatten())
                .or_else(|| (name == "message" && error.is_string()).then_some(error));
            let text = match value {
                Some(Value::String(value)) => value.clone(),
                Some(Value::Number(value)) => value.to_string(),
                _ => continue,
            };
            let text = redact(&text, &self.secrets, &contents);
            if !text.is_empty() {
                details.push(format!("{name}={text}"));
                fields.insert(name.into(), Value::String(text));
            }
        }
        if let HarnessError::Model { message, details: saved, .. } = &mut result {
            if !details.is_empty() {
                message.push_str("; provider ");
                message.push_str(&details.join("; "));
                saved.insert("provider_error".into(), Value::Object(fields));
            }
        }
        result
    }
}

fn request_strings<'a>(value: &'a Value, contents: &mut Vec<&'a str>) {
    match value {
        Value::String(text) if text.len() >= 16 => contents.push(text),
        Value::Array(values) => values
            .iter()
            .for_each(|value| request_strings(value, contents)),
        Value::Object(values) => values
            .values()
            .for_each(|value| request_strings(value, contents)),
        _ => {}
    }
}

fn redact(text: &str, secrets: &[String], contents: &[&str]) -> String {
    let mut text = text.to_owned();
    for value in contents {
        text = text.replace(value, "[request content omitted]");
    }
    for quote in ['\'', '"', '`'] {
        let echoed: Vec<_> = text
            .split(quote)
            .enumerate()
            .filter(|(index, value)| {
                index % 2 == 1
                    && value.len() >= 16
                    && contents.iter().any(|source| source.contains(value))
            })
            .map(|(_, value)| value.to_owned())
            .collect();
        for value in echoed {
            text = text.replace(&value, "[request content omitted]");
        }
    }
    for value in secrets {
        text = text.replace(value, "[redacted]");
    }
    // Provider details are an explanation, not a second transcript. Keep the
    // bounded explanation explicit if a server returned an oversized message.
    let mut chars = text.chars();
    let mut text: String = chars.by_ref().take(4096).collect();
    if chars.next().is_some() {
        text.push_str("… [provider detail shortened]");
    }
    text
}

fn xml_error(bytes: &[u8]) -> Option<Value> {
    use quick_xml::{events::Event, Reader};
    let text = std::str::from_utf8(bytes).ok()?;
    let mut reader = Reader::from_str(text);
    let mut error = serde_json::Map::new();
    let mut in_error = false;
    let mut field: Option<String> = None;
    let mut value = String::new();
    loop {
        match reader.read_event().ok()? {
            Event::Start(element) => {
                let name = element.local_name().as_ref().to_ascii_lowercase();
                if name == "error" {
                    in_error = true;
                } else if in_error
                    && matches!(
                        name.as_str(),
                        "code" | "type" | "status" | "param" | "message"
                    )
                {
                    field = Some(name);
                    value.clear();
                }
            }
            Event::Text(text) if field.is_some() => value.push_str(&text.xml10_content()),
            Event::CData(text) if field.is_some() => value.push_str(&text.xml10_content()),
            Event::GeneralRef(reference) if field.is_some() => {
                value.push_str(
                    &quick_xml::escape::unescape(&format!("&{};", reference.xml10_content()))
                        .ok()?,
                );
            }
            Event::End(element) => {
                let name = element.local_name().as_ref().to_ascii_lowercase();
                if field.as_deref() == Some(&name) {
                    error.insert(field.take()?, Value::String(std::mem::take(&mut value)));
                }
                if name == "error" {
                    break;
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    (!error.is_empty()).then(|| serde_json::json!({"error":error}))
}

pub(super) fn model(code: &str, message: impl Into<String>, retryable: bool) -> HarnessError {
    HarnessError::Model {
        code: code.into(),
        message: message.into(),
        retryable,
        retry_after_ms: None,
        details: Default::default(),
    }
}

pub(super) fn interrupted(message: &str) -> HarnessError {
    model("stream_interrupted", message, true)
}

pub(super) fn transport(error: &reqwest::Error, streaming: bool) -> HarnessError {
    if error.is_timeout() {
        model("timeout", "model request timed out", true)
    } else if streaming {
        interrupted("model stream ended before its response was complete")
    } else {
        // reqwest's Display may include credentials or a private endpoint URL.
        model("network", "model transport failed", true)
    }
}

pub(super) fn retry_after(headers: &HeaderMap) -> Option<u64> {
    let text = headers.get("retry-after")?.to_str().ok()?;
    if let Ok(seconds) = text.trim().parse::<u64>() {
        return seconds.checked_mul(1000);
    }
    chrono::DateTime::parse_from_rfc2822(text).ok().map(|date| {
        (date.with_timezone(&chrono::Utc) - chrono::Utc::now())
            .num_milliseconds()
            .max(0) as u64
    })
}

fn has_input(value: &Value) -> bool {
    match value {
        Value::String(text) => !text.trim().is_empty(),
        Value::Array(values) => values.iter().any(has_input),
        Value::Object(values) => ["messages", "content", "contents", "parts", "text", "input",
            "prompt", "system", "systemInstruction"]
            .iter().any(|key| values.get(*key).is_some_and(has_input)),
        _ => false,
    }
}

fn input_length_range(message: &str, request: Option<&Value>) -> bool {
    if ["empty", "too short", "at least"].iter().any(|text| message.contains(text)) {
        return false;
    }
    let Some((_, range)) = message.split_once("range of input length should be [") else { return false; };
    let Some((bounds, _)) = range.split_once(']') else { return false; };
    let Some((lower, upper)) = bounds.split_once(',') else { return false; };
    let (Ok(lower), Ok(upper)) = (lower.trim().parse::<u64>(), upper.trim().parse::<u64>()) else { return false; };
    lower <= 1 && upper > lower && request.is_some_and(has_input)
}

fn context_rejection(status: Option<u16>, error: &Value, request: Option<&Value>) -> bool {
    if status.is_some_and(|status| !matches!(status, 400 | 413 | 422)) { return false; }
    let Some(message) = error.get("message").and_then(Value::as_str) else { return false; };
    let message = message.trim().to_ascii_lowercase();
    message.starts_with("prompt is too long")
        || message.starts_with("input is too long for requested model")
        || ((message.contains("maximum context length") || message.contains("context window"))
            && (message.contains("exceed") || message.contains("you requested")))
        || (message.contains("input token count") && message.contains("exceed")
            && message.contains("maximum"))
        || (message.contains("request exceeded model token limit")
            && message.contains("requested:"))
        || input_length_range(&message, request)
}

// An aggregate image/document limit is another context boundary: reducing old
// history can resolve it. A single oversized image, unsupported format or a
// bare 413 does not establish that and keeps its original request error.
fn media_context_rejection(status: Option<u16>, error: &Value) -> bool {
    if status.is_some_and(|status| !matches!(status, 400 | 413 | 422)) { return false; }
    let Some(message) = error.get("message").and_then(Value::as_str) else { return false; };
    let message = message.trim().to_ascii_lowercase();
    message.starts_with("too many images")
        || message.starts_with("the request contains too many images")
        || message.starts_with("exceeds maximum image/document limit")
}

fn image_input_rejection(status: Option<u16>, error: &Value) -> bool {
    if status.is_some_and(|status| !matches!(status, 400 | 415 | 422)) {
        return false;
    }
    let Some(message) = error.get("message").and_then(Value::as_str) else { return false };
    let message = message.to_ascii_lowercase();
    if ["image format", "image input format", "image type", "mime type", "images in ",
        "image size", "image dimensions", "images larger than", "images smaller than"]
        .iter().any(|phrase| message.contains(phrase)) {
        return false;
    }
    [
        "does not support image input", "doesn't support image input",
        "does not support images", "doesn't support images",
        "image input is not supported", "image inputs are not supported",
        "images are not supported by this model", "image_url is not supported by this model",
        "model does not support vision", "model does not support the image modality",
    ].iter().any(|phrase| message.contains(phrase))
}

pub(crate) fn rejected_image_input(error: &ErrorInfo) -> bool {
    error.code == "unsupported_image_input" || error.code == "invalid_request"
        && image_input_rejection(None, &serde_json::json!({"message":error.message}))
}

pub(crate) fn retained_context_error(error: &ErrorInfo, request: &Value) -> Option<ErrorInfo> {
    if !matches!(error.code.as_str(), "invalid_request" | "context_limit") { return None; }
    let legacy;
    let source = if let Some(source) = error.details.get("provider_error") {
        source
    } else {
        let (prefix, message) = error.message.split_once("; message=")?;
        if !has_input(request) || ![400, 413, 422].iter().any(|status|
            prefix.starts_with(&format!("model provider rejected the request (HTTP {status})"))) {
            return None;
        }
        legacy = serde_json::json!({"message":message});
        &legacy
    };
    if provider(None, source, None, Some(request)).info().code != "context_limit" { return None; }
    let mut corrected = error.clone();
    corrected.code = "context_limit".into();
    corrected.retryable = false;
    Some(corrected)
}

fn quota_rejection(status: Option<u16>, error: &Value) -> bool {
    if status.is_some_and(|status| !matches!(status, 400 | 402 | 403 | 429)) {
        return false;
    }
    let Some(message) = error.get("message").and_then(Value::as_str) else { return false; };
    let message = message.to_ascii_lowercase();
    if ["insufficient credits", "insufficient balance", "insufficient funds",
        "credit balance is too low", "余额不足"].iter().any(|phrase| message.contains(phrase)) {
        return true;
    }
    if ["per minute", "per second", "每分钟", "每秒"].iter().any(|phrase| message.contains(phrase)) {
        return false;
    }
    ["额度已用尽", "额度已耗尽"].iter().any(|phrase| message.contains(phrase))
        || (["daily quota", "monthly quota", "daily usage limit", "monthly usage limit", "spend limit"]
            .iter().any(|phrase| message.contains(phrase))
            && ["exceeded", "exhausted", "reached"].iter().any(|phrase| message.contains(phrase)))
}

pub(super) fn provider(
    status: Option<u16>,
    body: &Value,
    retry_after_ms: Option<u64>,
    request: Option<&Value>,
) -> HarnessError {
    let error = body.get("error").unwrap_or(body);
    let codes: Vec<_> = ["code", "type", "status"]
        .iter()
        .filter_map(|key| error.get(*key).and_then(Value::as_str))
        .collect();
    let has = |values: &[&str]| codes.iter().any(|code| values.contains(code));
    let daily_quota = error
        .get("details")
        .and_then(Value::as_array)
        .is_some_and(|details| {
            details
                .iter()
                .filter(|detail| detail["@type"] == "type.googleapis.com/google.rpc.QuotaFailure")
                .filter_map(|detail| detail["violations"].as_array())
                .flatten()
                .filter_map(|violation| violation["quotaId"].as_str())
                .any(|id| id.contains("PerDay") || id.contains("PerMonth"))
        });
    let (code, message, retryable) = if has(&["context_length_exceeded", "model_context_window_exceeded"])
        || context_rejection(status, error, request) {
        (
            "context_limit",
            "model input exceeds the context window",
            false,
        )
    } else if media_context_rejection(status, error) {
        (
            "context_limit",
            "model input exceeds the request image/document limit",
            false,
        )
    } else if image_input_rejection(status, error) {
        (
            "unsupported_image_input",
            "this model route does not accept image input",
            false,
        )
    } else if status == Some(402)
        || daily_quota
        || quota_rejection(status, error)
        || has(&[
            "Arrearage",
            "insufficient_quota",
            "quota_exceeded",
            "billing_error",
            "billing_hard_limit_reached",
            "billing_not_active",
            "billing_limit_reached",
            "credit_balance_too_low",
            "organization_usage_limit_exceeded",
            "project_usage_limit_exceeded",
            "usage_limit_reached",
            "insufficient_credits",
        ])
    {
        (
            "quota_exhausted",
            "model quota or billing allowance requires attention",
            false,
        )
    } else if matches!(status, Some(401 | 403))
        || has(&[
            "authentication_error",
            "invalid_api_key",
            "permission_error",
            "UNAUTHENTICATED",
            "PERMISSION_DENIED",
            "authentication_failed",
            "permission_denied",
        ])
    {
        (
            "authentication",
            "model authentication or permission was rejected",
            false,
        )
    } else if status == Some(429)
        || has(&[
            "rate_limit_error",
            "rate_limit_exceeded",
            "RESOURCE_EXHAUSTED",
            "rate_limited",
        ])
    {
        ("rate_limited", "model rate limit was reached", true)
    } else if matches!(status, Some(408 | 504)) || has(&["DEADLINE_EXCEEDED", "timeout_error"]) {
        ("timeout", "provider timed out", true)
    } else if has(&["invalid_prompt", "invalid_request_error", "validation_error", "data_inspection_failed", "content_policy_violation"])
        || error.get("message").and_then(Value::as_str).is_some_and(|message|
            message.trim().to_ascii_lowercase().starts_with("invalid prompt:"))
    {
        ("invalid_request", "model provider rejected the request", false)
    } else if status.is_some_and(|status| status >= 500)
        || has(&[
            "overloaded_error",
            "server_is_overloaded",
            "service_unavailable_error",
            "api_error",
            "server_error",
            "internal_server_error",
            "upstream_error",
            "provider_connection_failed",
            "UNAVAILABLE",
            "INTERNAL",
            "service_unavailable",
        ])
    {
        (
            "service_unavailable",
            "model service is temporarily unavailable",
            true,
        )
    } else {
        (
            "invalid_request",
            "model provider rejected the request",
            false,
        )
    };
    HarnessError::Model {
        code: code.into(),
        message: if let Some(status) = status {
            format!("{message} (HTTP {status})")
        } else {
            message.into()
        },
        retryable,
        retry_after_ms: retryable.then_some(retry_after_ms).flatten(),
        details: Default::default(),
    }
}
