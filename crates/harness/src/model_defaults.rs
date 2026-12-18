use aros_protocol::ModelConfig;

/// Compatibility fallback for routes without a declared output capacity.
/// Anthropic requires max_tokens; this is not a model capacity or user setting.
const ANTHROPIC_OUTPUT_TOKENS: u64 = 4096;

pub(crate) fn output_limit(model: &ModelConfig) -> Option<u64> {
    model.max_output_tokens.map(u64::from).or_else(|| {
        (model.provider == "anthropic").then(|| {
            model
                .capabilities
                .as_ref()
                .and_then(|capabilities| capabilities.max_output_tokens)
                .unwrap_or(ANTHROPIC_OUTPUT_TOKENS)
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{capabilities, ModelClient};
    use aros_protocol::{Message, MessageRole, ModelCapabilities, RunSpec};
    use serde_json::json;

    fn spec() -> RunSpec {
        RunSpec {
            model: ModelConfig {
                provider: "anthropic".into(),
                base_url: "https://example.test".into(),
                model: "catalog-model".into(),
                capabilities: Some(ModelCapabilities {
                    max_output_tokens: Some(65536),
                    ..Default::default()
                }),
                ..Default::default()
            },
            messages: vec![Message::text(
                "question",
                MessageRole::User,
                "Research this question",
            )],
            ..Default::default()
        }
    }

    #[test]
    fn anthropic_output_uses_declared_capacity_without_inventing_user_configuration() {
        let mut spec = spec();
        let body = ModelClient::request_body(&spec, &spec.messages).unwrap();
        assert_eq!(body["max_tokens"], 65536);
        assert_eq!(capabilities::output_limit(&spec.model), Some(65536));
        assert_eq!(spec.model.max_output_tokens, None);
        spec.model.context_window = Some(32768);
        assert!(ModelClient::request_body(&spec, &spec.messages).is_err());
    }

    #[test]
    fn anthropic_output_preserves_explicit_limits_and_unknown_gateway_compatibility() {
        let mut spec = spec();
        spec.model.max_output_tokens = Some(4096);
        assert_eq!(
            ModelClient::request_body(&spec, &spec.messages).unwrap()["max_tokens"],
            4096
        );
        spec.model
            .extra_body
            .insert("max_tokens".into(), json!(16384));
        assert_eq!(
            ModelClient::request_body(&spec, &spec.messages).unwrap()["max_tokens"],
            16384
        );
        assert_eq!(capabilities::output_limit(&spec.model), Some(16384));
        spec.model.extra_body.clear();
        spec.model.max_output_tokens = None;
        spec.model.capabilities = None;
        assert_eq!(
            ModelClient::request_body(&spec, &spec.messages).unwrap()["max_tokens"],
            4096
        );
        assert_eq!(spec.model.max_output_tokens, None);
    }

    #[test]
    fn capacity_reserve_matches_native_wire_limits_and_unspecified_outputs_stay_unknown() {
        for (provider, extra, path) in [
            ("openai_compatible", json!({"max_tokens":8192}), "/max_tokens"),
            ("openai_compatible", json!({"max_completion_tokens":8192}), "/max_completion_tokens"),
            ("openai_responses", json!({"max_output_tokens":8192}), "/max_output_tokens"),
            ("azure_responses", json!({"max_output_tokens":8192}), "/max_output_tokens"),
            ("anthropic", json!({"max_tokens":8192}), "/max_tokens"),
            ("cohere", json!({"max_tokens":8192}), "/max_tokens"),
            ("gemini", json!({"generationConfig":{"maxOutputTokens":8192}}), "/generationConfig/maxOutputTokens"),
            ("vertex_gemini", json!({"generationConfig":{"maxOutputTokens":8192}}), "/generationConfig/maxOutputTokens"),
            ("bedrock_converse", json!({"inferenceConfig":{"maxTokens":8192}}), "/inferenceConfig/maxTokens"),
            ("ollama", json!({"options":{"num_predict":8192}}), "/options/num_predict"),
        ] {
            let mut spec = spec();
            spec.model.provider = provider.into();
            if provider == "vertex_gemini" {
                spec.model.provider_options.insert("project".into(), json!("fixture"));
                spec.model.provider_options.insert("location".into(), json!("test"));
            }
            spec.model.max_output_tokens = Some(1024);
            spec.model.extra_body = serde_json::from_value(extra).unwrap();
            let body = ModelClient::request_body(&spec, &spec.messages).unwrap();
            assert_eq!(body.pointer(path).and_then(|value| value.as_u64()), Some(8192), "{provider}");
            assert_eq!(crate::context_pressure::output_reserve(&spec.model, Some(25)), Some((8192, "request_output_limit")), "{provider}");
            spec.model.extra_body.clear();
            spec.model.max_output_tokens = None;
            let body = ModelClient::request_body(&spec, &spec.messages).unwrap();
            if provider == "anthropic" {
                assert_eq!(body["max_tokens"], 65536);
                assert_eq!(crate::context_pressure::output_reserve(&spec.model, None), Some((65536, "request_output_limit")));
            } else {
                assert!(body.pointer(path).is_none(), "{provider}");
                assert_eq!(crate::context_pressure::output_reserve(&spec.model, None), None, "{provider}");
                assert_eq!(crate::context_pressure::output_reserve(&spec.model, Some(25)), Some((25, "previous_output_observation")), "{provider}");
            }
        }
    }
}
