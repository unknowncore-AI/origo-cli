use std::sync::OnceLock;

use aros_protocol::ModelConfig;
use serde::Deserialize;
use serde_json::{json, Value};

#[derive(Deserialize)]
struct Profiles {
    profiles: Vec<Profile>,
}

#[derive(Deserialize)]
struct Profile {
    namespace: String,
    hosts: Vec<String>,
    protocols: Vec<String>,
    models: Vec<String>,
    #[serde(default)]
    reference_aliases: Vec<String>,
    efforts: Vec<String>,
    default_effort: Option<String>,
    source: String,
}

fn profiles() -> &'static [Profile] {
    static PROFILES: OnceLock<Profiles> = OnceLock::new();
    &PROFILES
        .get_or_init(|| {
            serde_json::from_str(include_str!("catalog_reasoning_profiles.json"))
                .expect("bundled reasoning profiles must be valid")
        })
        .profiles
}

pub(super) fn effort_path(protocol: &str, host: Option<&str>) -> Option<Vec<String>> {
    let parts: &[&str] = if host == Some("openrouter.ai")
        && matches!(
            protocol,
            "openai" | "openai_compatible" | "openai-compatible" | "openai_responses"
        ) {
        &["reasoning", "effort"]
    } else {
        match protocol {
            "openai" | "openai_compatible" | "openai-compatible" | "azure_openai" => {
                &["reasoning_effort"]
            }
            "openai_responses" | "azure_responses" => &["reasoning", "effort"],
            "anthropic" => &["output_config", "effort"],
            "gemini" | "vertex_gemini" => &["generationConfig", "thinkingConfig", "thinkingLevel"],
            _ => return None,
        }
    };
    Some(parts.iter().map(|part| (*part).into()).collect())
}

pub(super) fn enrich(model: &ModelConfig, result: &mut Value) {
    let endpoint = reqwest::Url::parse(&model.base_url).ok();
    let host = endpoint.as_ref().and_then(|value| value.host_str());
    let protocol = model.provider.to_lowercase();
    let Some(path) = effort_path(&protocol, host) else {
        return;
    };
    let Some(models) = result.get_mut("models").and_then(Value::as_object_mut) else {
        return;
    };
    for (id, metadata) in models {
        let Some(entry) = metadata.as_object_mut() else {
            continue;
        };
        let capabilities = entry.get("capabilities").and_then(Value::as_object);
        if capabilities.and_then(|value| value.get("reasoning")) == Some(&json!(false)) {
            continue;
        }
        let mut control = entry
            .get("reasoning_control")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let declared = capabilities
            .and_then(|value| value.get("reasoning_efforts"))
            .or_else(|| {
                (control.get("basis") != Some(&json!("reference")))
                    .then(|| control.get("efforts"))
                    .flatten()
            })
            .cloned();
        let disable =
            capabilities.and_then(|value| value.get("reasoning_disable")) == Some(&json!(false));
        if declared
            .as_ref()
            .is_some_and(|values| values.as_array().is_some_and(Vec::is_empty))
        {
            continue;
        }
        let profile = profiles().iter().find(|profile| {
            let candidate = id.strip_prefix("models/").unwrap_or(id);
            let candidate = candidate
                .strip_prefix(&format!("{}/", profile.namespace))
                .unwrap_or(candidate);
            profile
                .models
                .iter()
                .chain(&profile.reference_aliases)
                .any(|model| model == candidate)
        });
        let official = profile.is_some_and(|profile| {
            host.is_some_and(|host| profile.hosts.iter().any(|candidate| candidate == host))
                && profile.protocols.contains(&protocol)
                && profile
                    .models
                    .iter()
                    .any(|model| model == id.strip_prefix("models/").unwrap_or(id))
        });
        if let Some(values) = declared {
            control.entry("efforts").or_insert(values);
            control.entry("basis").or_insert(json!("declared"));
            if let Some(source) = entry.get("source") {
                control.entry("source").or_insert_with(|| source.clone());
            }
        } else if let Some(profile) = profile {
            let efforts: Vec<_> = profile
                .efforts
                .iter()
                .filter(|effort| !disable || !matches!(effort.as_str(), "none" | "disabled"))
                .collect();
            control.entry("efforts").or_insert(json!(efforts));
            control.insert(
                "basis".into(),
                json!(if official { "declared" } else { "reference" }),
            );
            control.insert("source".into(), json!(profile.source));
            if official {
                let capabilities = entry.entry("capabilities").or_insert(json!({}));
                if let Some(capabilities) = capabilities.as_object_mut() {
                    capabilities.entry("reasoning").or_insert(json!(true));
                    capabilities
                        .entry("reasoning_efforts")
                        .or_insert(json!(efforts));
                }
            }
        }
        if official {
            if let Some(default) = profile.and_then(|profile| profile.default_effort.as_ref()) {
                if control
                    .get("efforts")
                    .and_then(Value::as_array)
                    .is_some_and(|values| {
                        values
                            .iter()
                            .any(|value| value.as_str() == Some(default.as_str()))
                    })
                {
                    control.entry("default_effort").or_insert(json!(default));
                }
            }
        }
        if !control.is_empty() {
            if control
                .get("efforts")
                .and_then(Value::as_array)
                .is_some_and(|values| !values.is_empty())
            {
                control.entry("effort_path").or_insert_with(|| json!(path));
            }
            entry.insert("reasoning_control".into(), Value::Object(control));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn discover(base_url: &str, provider: &str, entries: Value) -> Value {
        let model: ModelConfig = serde_json::from_value(json!({
            "base_url": base_url, "provider": provider, "model": ""
        }))
        .unwrap();
        let mut result = json!({"models": entries});
        enrich(&model, &mut result);
        result["models"].take()
    }

    #[test]
    fn gateway_reference_does_not_claim_native_support_or_default() {
        let entries = discover(
            "https://gateway.example/v1",
            "openai_compatible",
            json!({
                "openai/gpt-6.2-sol": {"capabilities": {"reasoning": true}},
                "deepseek-v4.1-flash": {"capabilities": {"reasoning": true}},
                "future-model": {"capabilities": {"reasoning": true}}
            }),
        );
        assert_eq!(
            entries["openai/gpt-6.2-sol"]["reasoning_control"]["basis"],
            "reference"
        );
        assert_eq!(
            entries["deepseek-v4.1-flash"]["reasoning_control"]["efforts"],
            json!(["low", "high", "max"])
        );
        for id in ["openai/gpt-6.2-sol", "deepseek-v4.1-flash"] {
            assert!(entries[id]["capabilities"]
                .get("reasoning_efforts")
                .is_none());
            assert!(entries[id]["reasoning_control"]
                .get("default_effort")
                .is_none());
        }
        assert!(entries["future-model"].get("reasoning_control").is_none());
    }

    #[test]
    fn native_declarations_win_over_official_profiles() {
        let entries = discover(
            "https://api.deepseek.com",
            "openai_responses",
            json!({
                "deepseek-flash": {"capabilities": {"reasoning_efforts": ["custom"]}, "reasoning_control": {"default_effort": "custom", "effort_path": ["native", "effort"]}},
                "deepseek-v4-pro": {"capabilities": {"reasoning_efforts": []}}
            }),
        );
        assert_eq!(
            entries["deepseek-flash"]["reasoning_control"]["efforts"],
            json!(["custom"])
        );
        assert_eq!(
            entries["deepseek-flash"]["reasoning_control"]["default_effort"],
            "custom"
        );
        assert_eq!(
            entries["deepseek-flash"]["reasoning_control"]["effort_path"],
            json!(["native", "effort"])
        );
        assert!(entries["deepseek-v4-pro"]
            .get("reasoning_control")
            .is_none());
        for base in ["https://api.deepseek.com", "https://gateway.example/v1"] {
            let declared = json!({
                "efforts":["custom"], "effort_path":["native","effort"],
                "source":format!("{base}/models"), "basis":"declared", "default_effort":"custom"
            });
            let empty =
                json!({"efforts":[], "source":format!("{base}/models"), "basis":"declared"});
            let entries = discover(
                base,
                "openai_responses",
                json!({
                    "deepseek-flash":{"reasoning_control":declared},
                    "deepseek-v4-pro":{"reasoning_control":empty}
                }),
            );
            assert_eq!(entries["deepseek-flash"]["reasoning_control"], declared);
            assert_eq!(entries["deepseek-v4-pro"]["reasoning_control"], empty);
            for id in ["deepseek-flash", "deepseek-v4-pro"] {
                assert!(entries[id].get("capabilities").is_none());
            }
        }
    }

    #[test]
    fn official_defaults_and_paths_follow_the_selected_protocol() {
        for (provider, expected) in [
            ("openai_compatible", json!(["reasoning_effort"])),
            ("openai_responses", json!(["reasoning", "effort"])),
            ("anthropic", json!(["output_config", "effort"])),
        ] {
            let entries = discover(
                "https://api.deepseek.com",
                provider,
                json!({"deepseek-flash": {}}),
            );
            assert_eq!(
                entries["deepseek-flash"]["reasoning_control"]["effort_path"],
                expected
            );
            assert_eq!(
                entries["deepseek-flash"]["reasoning_control"]["default_effort"],
                "high"
            );
            assert_eq!(
                entries["deepseek-flash"]["capabilities"]["reasoning_efforts"],
                json!(["low", "high", "max"])
            );
        }
        let entries = discover(
            "https://api.deepseek.com.example",
            "openai_compatible",
            json!({"deepseek-flash": {}}),
        );
        assert_eq!(
            entries["deepseek-flash"]["reasoning_control"]["basis"],
            "reference"
        );
        assert!(entries["deepseek-flash"]["reasoning_control"]
            .get("default_effort")
            .is_none());
    }
}
