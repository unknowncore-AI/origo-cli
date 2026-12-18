use super::*;

#[test]
fn anthropic_cache_defaults_write_stable_and_growing_prefixes() {
    let mut spec = spec("anthropic", "https://model.invalid".into());
    spec.messages[0] = Message::text("system", MessageRole::System, "Keep the research goal.");
    let original = spec.clone();
    let first = ModelClient::request_body(&spec, &spec.messages).unwrap();
    assert_eq!(first["cache_control"], json!({"type":"ephemeral"}));
    assert_eq!(first["system"][0]["cache_control"], first["cache_control"]);
    assert_eq!(first["tools"].as_array().unwrap().last().unwrap()["cache_control"], first["cache_control"]);
    spec.messages.push(Message::text("answer", MessageRole::Assistant, "The initial result is conditional."));
    spec.messages.push(Message::text("followup", MessageRole::User, "Resolve the remaining condition."));
    let next = ModelClient::request_body(&spec, &spec.messages).unwrap();
    assert_eq!(next["system"], first["system"]);
    assert_eq!(next["tools"], first["tools"]);
    assert!(next["messages"].as_array().unwrap().starts_with(first["messages"].as_array().unwrap()));
    assert_eq!(original.model.extra_body, spec.model.extra_body);
    assert_eq!(original.messages, spec.messages[..original.messages.len()]);
}

#[test]
fn anthropic_cache_preserves_empty_system_blocks() {
    for (texts, expected) in [
        (vec!["", "Earlier instructions", "Stable instructions", ""], json!([
            {"type":"text","text":""},
            {"type":"text","text":"Earlier instructions"},
            {"type":"text","text":"Stable instructions","cache_control":{"type":"ephemeral"}},
            {"type":"text","text":""}
        ])),
        (vec!["", ""], json!([
            {"type":"text","text":""},
            {"type":"text","text":""}
        ])),
    ] {
        let mut spec = spec("anthropic", "https://model.invalid".into());
        spec.messages[0].role = MessageRole::System;
        spec.messages[0].content = texts.into_iter().map(|text| ContentBlock::Text { text: text.into() }).collect();
        let original = spec.clone();
        let body = ModelClient::request_body(&spec, &spec.messages).unwrap();
        assert_eq!(body["system"], expected);
        assert_eq!(body["cache_control"], json!({"type":"ephemeral"}));
        assert_eq!(body["tools"].as_array().unwrap().last().unwrap()["cache_control"], body["cache_control"]);
        assert_eq!(spec, original);
    }
}

#[test]
fn anthropic_cache_preserves_explicit_null() {
    let mut spec = spec("anthropic", "https://model.invalid".into());
    spec.messages[0] = Message::text("system", MessageRole::System, "Stable instructions");
    spec.model.extra_body.insert("cache_control".into(), Value::Null);
    let original = spec.clone();
    let body = ModelClient::request_body(&spec, &spec.messages).unwrap();
    assert_eq!(body.get("cache_control"), Some(&Value::Null));
    assert!(body["system"].as_array().unwrap().iter().all(|block| block.get("cache_control").is_none()));
    assert!(body["tools"].as_array().unwrap().iter().all(|tool| tool.get("cache_control").is_none()));
    assert!(body["messages"].as_array().unwrap().iter().flat_map(|message| message["content"].as_array().unwrap()).all(|block| block.get("cache_control").is_none()));
    assert_eq!(spec, original);
}

#[test]
fn anthropic_cache_preserves_explicit_ttl_and_block_layout() {
    let mut spec = spec("anthropic", "https://model.invalid".into());
    spec.messages[0] = Message::text("system", MessageRole::System, "Stable instructions");
    spec.model.extra_body.insert("cache_control".into(), json!({"type":"ephemeral","ttl":"1h"}));
    let body = ModelClient::request_body(&spec, &spec.messages).unwrap();
    assert_eq!(body["cache_control"], json!({"type":"ephemeral","ttl":"1h"}));
    assert!(body["system"][0].get("cache_control").is_none());
    assert!(body["tools"][0].get("cache_control").is_none());

    spec.model.extra_body.remove("cache_control");
    for index in 0..4 {
        spec.messages[0].content.push(ContentBlock::Native { provider: "anthropic".into(), data:
            json!({"type":"text","text":format!("Section {index}"),"cache_control":{"type":"ephemeral","ttl":"1h"}}) });
    }
    let body = ModelClient::request_body(&spec, &spec.messages).unwrap();
    assert!(body.get("cache_control").is_none());
    assert_eq!(body["system"].as_array().unwrap().iter().filter(|block| block.get("cache_control").is_some()).count(), 4);
    assert!(body["tools"][0].get("cache_control").is_none());
}

#[test]
fn anthropic_cache_preserves_conversation_breakpoint() {
    let mut spec = spec("anthropic", "https://model.invalid".into());
    spec.messages[1].content.push(ContentBlock::Native { provider: "anthropic".into(), data:
        json!({"type":"text","text":"A caller-owned prefix","cache_control":{"type":"ephemeral"}}) });
    let body = ModelClient::request_body(&spec, &spec.messages).unwrap();
    assert!(body.get("cache_control").is_none());
    assert!(body["tools"][0].get("cache_control").is_none());
    assert_eq!(body["messages"][0]["content"][1]["cache_control"], json!({"type":"ephemeral"}));
}

#[test]
fn anthropic_cache_handles_requests_without_system_or_tools() {
    let mut spec = spec("anthropic", "https://model.invalid".into());
    spec.tools.clear();
    spec.messages.remove(0);
    let body = ModelClient::request_body(&spec, &spec.messages).unwrap();
    assert_eq!(body["cache_control"], json!({"type":"ephemeral"}));
    assert!(body.get("system").is_none());
    assert!(body.get("tools").is_none());
}

#[test]
fn anthropic_cache_settings_do_not_enter_other_provider_requests() {
    for provider in ["openai", "openai_responses", "gemini", "bedrock_converse", "ollama", "cohere"] {
        let spec = spec(provider, "https://model.invalid".into());
        let body = ModelClient::request_body(&spec, &spec.messages).unwrap();
        assert!(!body.to_string().contains("cache_control"), "{provider}");
    }
}
