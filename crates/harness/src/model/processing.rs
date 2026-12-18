//! Whole-request encoding and complete native reply assembly can involve long
//! contexts. Keep that CPU work off the runtime's network/stream workers.
use aros_protocol::ModelConfig;
use serde_json::{json, Value};
use std::sync::Arc;

use super::{delta_envelope, failure, reject_error, DeltaObserver, ModelClient, ModelReply, Provider};
use crate::{HarnessError, Result};

pub(super) async fn offload<T: Send + 'static>(
    operation: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(operation).await.map_err(|error| {
        HarnessError::Io(std::io::Error::other(format!("model data worker failed: {error}")))
    })?
}

// The same pure projection is used before attempt admission and before send.
// Keeping it idempotent also accepts pre-upgrade saved canonical requests.
fn prepare_body(provider: Provider, body: &mut Value, stream: bool) -> Result<()> {
    let body = body.as_object_mut().ok_or_else(|| {
        HarnessError::InvalidRequest("model request body must be an object".into())
    })?;
    if matches!(provider, Provider::OpenAi | Provider::Cohere) {
        if let Some(tools) = body.get_mut("tools").and_then(Value::as_array_mut) {
            for tool in tools {
                if tool["type"] == "function" {
                    if let Some(parameters) = tool.pointer_mut("/function/parameters") {
                        super::tool_schema::normalize_chat_parameters(parameters);
                    }
                }
            }
        }
    }
    if !matches!(provider, Provider::Gemini | Provider::Bedrock) {
        body.insert("stream".into(), json!(stream));
    }
    if matches!(provider, Provider::OpenAi) {
        super::openai::normalize_reasoning_content(body);
        if stream {
            let options = body
                .entry("stream_options")
                .or_insert(json!({}))
                .as_object_mut()
                .ok_or_else(|| {
                    HarnessError::InvalidRequest("stream_options must be an object".into())
                })?;
            options.entry("include_usage").or_insert(json!(true));
        } else {
            body.remove("stream_options");
        }
    }
    Ok(())
}

impl ModelClient {
    pub(crate) fn prepare_transport_body(model: &ModelConfig, mut body: Value) -> Result<Value> {
        let stream = model.provider_options.get("streaming") != Some(&Value::Bool(false));
        prepare_body(Provider::resolve(&model.provider)?, &mut body, stream)?;
        Ok(body)
    }
}

pub(super) async fn request(
    client: reqwest::Client,
    endpoint: reqwest::Url,
    provider: Provider,
    body: Arc<Value>,
    stream: bool,
) -> Result<reqwest::RequestBuilder> {
    offload(move || {
        let mut body = (*body).clone();
        prepare_body(provider, &mut body, stream)?;
        Ok(client.post(endpoint).json(&body))
    })
    .await
}

pub(super) async fn complete_json(
    response: reqwest::Response,
    provider: Provider,
    name: String,
    error_context: failure::HttpErrorContext,
    observer: DeltaObserver,
) -> Result<ModelReply> {
    let bytes = response.bytes().await.map_err(super::json_response_error)?;
    observer.finish_receiving();
    let (raw, event, name) = offload(move || {
        let raw: Value = serde_json::from_slice(&bytes).map_err(|_| {
            failure::model("invalid_response", "model response was not valid JSON", false)
        })?;
        reject_error(&raw, Some(&error_context))?;
        let event = delta_envelope(provider, &name, "response", &raw, false);
        Ok((raw, event, name))
    }).await?;
    // Usage must reach the durable observer before native content validation;
    // malformed model content does not erase an explicitly reported charge.
    observer.publish(event).await?;
    offload(move || ModelClient::parse_reply(provider, &name, raw)).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transport_projection_is_idempotent_and_preserves_explicit_usage_options() {
        for provider in [
            "openai_compatible",
            "anthropic",
            "openai_responses",
            "gemini",
            "bedrock_converse",
            "cohere",
            "ollama",
        ] {
            let model = ModelConfig {
                provider: provider.into(),
                ..Default::default()
            };
            let body =
                json!({"model":"fixture", "messages":[{"role":"user","content":"original input"}]});
            let prepared = ModelClient::prepare_transport_body(&model, body.clone()).unwrap();
            assert_eq!(
                ModelClient::prepare_transport_body(&model, prepared.clone()).unwrap(),
                prepared
            );
            assert_eq!(prepared["messages"], body["messages"]);
            if matches!(provider, "gemini" | "bedrock_converse") {
                assert_eq!(prepared, body);
            } else {
                assert_eq!(prepared["stream"], true);
            }
            let nonstream = ModelConfig {
                provider_options: [("streaming".into(), json!(false))].into(),
                ..model
            };
            let mut expected = body;
            if !matches!(provider, "gemini" | "bedrock_converse") {
                expected["stream"] = json!(false);
            }
            assert_eq!(
                ModelClient::prepare_transport_body(&nonstream, prepared).unwrap(),
                expected
            );
        }
        let model = ModelConfig {
            provider: "openai_compatible".into(),
            ..Default::default()
        };
        let body = json!({"stream_options":{"include_usage":false,"continuous_usage_stats":true}});
        let prepared = ModelClient::prepare_transport_body(&model, body).unwrap();
        assert_eq!(
            prepared["stream_options"],
            json!({"include_usage":false,"continuous_usage_stats":true})
        );
    }
}
