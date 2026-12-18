use super::*;
fn priced(provider: &str) -> ModelConfig {
    ModelConfig {
        provider: provider.into(),
        pricing: Some(ModelPricing {
            currency: "USD".into(),
            version: "fixture-v1".into(),
            source: "configured contract".into(),
            input_per_million: 2.0,
            output_per_million: 8.0,
            cached_input_per_million: Some(0.2),
            cache_write_per_million: Some(2.5),
            cache_write_1h_per_million: Some(4.0),
            cache_write_12h_per_million: Some(5.0),
        }),
        ..Default::default()
    }
}
fn amount(provider: &str, raw: Value) -> AttemptCost {
    let usage = crate::model::ModelClient::usage(provider, &raw);
    estimate("attempt", Some(&priced(provider)), &raw, usage)
}
#[test]
fn provider_meter_semantics_do_not_double_count_cache_or_reasoning() {
    let chat = amount(
        "openai_compatible",
        json!({"usage":{"prompt_tokens":1000,"completion_tokens":100,"prompt_tokens_details":{"cached_tokens":800},"completion_tokens_details":{"reasoning_tokens":80}}}),
    );
    assert!((chat.estimate.unwrap() - 0.00136).abs() < 1e-10);
    let anthropic = amount(
        "anthropic",
        json!({"usage":{"input_tokens":200,"output_tokens":100,"cache_read_input_tokens":800,"cache_creation_input_tokens":300,"cache_creation":{"ephemeral_1h_input_tokens":100,"ephemeral_5m_input_tokens":200}}}),
    );
    assert!((anthropic.estimate.unwrap() - 0.00226).abs() < 1e-10);
    let gemini = amount(
        "gemini",
        json!({"usageMetadata":{"promptTokenCount":1000,"cachedContentTokenCount":800,"candidatesTokenCount":20,"thoughtsTokenCount":80}}),
    );
    assert_eq!(gemini.estimate, chat.estimate);
    let bedrock = amount(
        "bedrock_converse",
        json!({"usage":{"inputTokens":200,"outputTokens":100,"cacheReadInputTokens":800,"cacheWriteInputTokens":300,"cacheDetails":[{"ttl":"1h","inputTokens":100},{"ttl":"5m","inputTokens":200}]}}),
    );
    assert_eq!(bedrock.estimate, anthropic.estimate);
    let cohere = amount(
        "cohere",
        json!({"usage":{"tokens":{"input_tokens":4000.0,"output_tokens":400.0},"billed_units":{"input_tokens":1000.0,"output_tokens":100.0}}}),
    );
    assert!((cohere.estimate.unwrap() - 0.0028).abs() < 1e-10);
}

#[test]
fn response_cache_lifetimes_charge_each_input_token_once() {
    let cost = amount(
        "openai_responses",
        json!({"usage":{"input_tokens":12000,"output_tokens":100,
        "input_tokens_details":{"cached_tokens":4000,"cache_write_tokens":7000,
        "cache_write_tokens_details":{"ttl_30m_tokens":3000,"ttl_12h_tokens":4000}}}}),
    );
    assert_eq!(
        cost.components
            .iter()
            .map(|v| v.tokens.unwrap())
            .sum::<u64>(),
        12100
    );
    let expected =
        (1000.0 * 2.0 + 4000.0 * 0.2 + 3000.0 * 2.5 + 4000.0 * 5.0 + 100.0 * 8.0) / 1_000_000.0;
    assert!((cost.estimate.unwrap() - expected).abs() < 1e-12);
    assert_eq!(cost.cache.unwrap().write_tokens, Some(7000));
    let incomplete = amount(
        "openai_responses",
        json!({"usage":{"input_tokens":12000,"output_tokens":100,
        "input_tokens_details":{"cached_tokens":4000,"cache_write_tokens":7000}}}),
    );
    assert!(incomplete.estimate.is_none());
}

#[test]
fn frozen_price_schedule_uses_the_attempt_time_and_reported_input() {
    let mut model = priced("openai_compatible");
    let mut later = model.pricing.clone().unwrap();
    later.input_per_million = 4.0;
    model.pricing_options = Some(vec![
        ModelPricingOption {
            label: "current".into(),
            pricing: model.pricing.clone().unwrap(),
            conditions: json!({"valid_until":"2026-12-01T00:00:00Z"}),
        },
        ModelPricingOption {
            label: "later".into(),
            pricing: later,
            conditions: json!({"valid_from":"2026-12-01T00:00:00Z"}),
        },
    ]);
    let raw = json!({"usage":{"prompt_tokens":1000,"completion_tokens":100,"prompt_tokens_details":{"cached_tokens":0}}});
    let usage = crate::model::ModelClient::usage("openai_compatible", &raw);
    let first = estimate_at(
        "a",
        Some(&model),
        &raw,
        usage.clone(),
        Some("2026-11-30T23:59:59Z"),
    );
    let second = estimate_at("b", Some(&model), &raw, usage, Some("2026-12-01T00:00:00Z"));
    assert_eq!(first.pricing.unwrap().input_per_million, 2.0);
    assert_eq!(second.pricing.unwrap().input_per_million, 4.0);
    assert!(first.estimate.unwrap() < second.estimate.unwrap());
}
#[test]
fn missing_price_usage_and_cache_rates_remain_distinct() {
    let mut model = priced("anthropic");
    model.pricing.as_mut().unwrap().cached_input_per_million = None;
    let raw = json!({"usage":{"input_tokens":0,"output_tokens":0,"cache_read_input_tokens":50}});
    let result = estimate(
        "x",
        Some(&model),
        &raw,
        crate::model::ModelClient::usage("anthropic", &raw),
    );
    assert_eq!(result.estimate, None);
    assert_eq!(result.components[1].tokens, Some(50));
    assert_eq!(
        estimate("x", Some(&ModelConfig::default()), &raw, Usage::default())
            .reason
            .as_deref(),
        Some("price_not_configured")
    );
    assert_eq!(
        amount(
            "cohere",
            json!({"usage":{"tokens":{"input_tokens":10,"output_tokens":2}}})
        )
        .estimate,
        None
    );
    assert_eq!(
        amount(
            "openai_compatible",
            json!({"usage":{"prompt_tokens":0,"completion_tokens":0}})
        )
        .estimate,
        Some(0.0)
    );
    assert_eq!(amount("openai_compatible", Value::Null).estimate, None);
}

#[test]
fn reported_cache_is_independent_of_prices_and_keeps_missing_distinct_from_zero() {
    for (provider, raw, read, write) in [
        (
            "anthropic",
            json!({"usage":{"cache_read_input_tokens":80,"cache_creation_input_tokens":30,"cache_creation":{"ephemeral_5m_input_tokens":10,"ephemeral_1h_input_tokens":20}}}),
            Some(80),
            Some(30),
        ),
        (
            "bedrock_converse",
            json!({"usage":{"cacheReadInputTokens":80,"cacheWriteInputTokens":30,"cacheDetails":[{"ttl":"1h","inputTokens":20}]}}),
            Some(80),
            Some(30),
        ),
        (
            "openai_responses",
            json!({"usage":{"input_tokens_details":{"cached_tokens":0}}}),
            Some(0),
            None,
        ),
        (
            "openai_compatible",
            json!({"usage":{"prompt_cache_hit_tokens":25}}),
            Some(25),
            None,
        ),
        (
            "gemini",
            json!({"usageMetadata":{"cachedContentTokenCount":35}}),
            Some(35),
            None,
        ),
        ("ollama", json!({"prompt_eval_count":100}), None, None),
        ("openai", json!({"usage":{"prompt_tokens":100}}), None, None),
    ] {
        let model = ModelConfig {
            provider: provider.into(),
            ..Default::default()
        };
        let result = estimate("cache", Some(&model), &raw, Usage::default());
        let cache = result.cache.unwrap();
        assert_eq!(
            (cache.read_tokens, cache.write_tokens),
            (read, write),
            "{provider}"
        );
        assert_eq!(result.estimate, None);
        assert_eq!(result.reason.as_deref(), Some("price_not_configured"));
    }
}
#[test]
fn frozen_prices_project_once_and_do_not_mix_currencies() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(aros_storage::Sql::new("SQLite unit fixture","CREATE TABLE runs(run_id TEXT PRIMARY KEY);CREATE TABLE turns(turn_id TEXT,run_id TEXT);CREATE TABLE model_operations(operation_key TEXT PRIMARY KEY,budget_group_id TEXT);CREATE TABLE model_attempts(attempt_id TEXT PRIMARY KEY,turn_id TEXT,operation_key TEXT,status TEXT,response TEXT,started_at TEXT DEFAULT '2026-11-04T12:00:00Z',request TEXT DEFAULT '{}' );CREATE TABLE attempt_models(attempt_id TEXT,config TEXT);CREATE TABLE attempt_usage(attempt_id TEXT,input_tokens INTEGER,output_tokens INTEGER,usage_source TEXT);CREATE TABLE run_budget_groups(run_id TEXT,group_id TEXT);CREATE TABLE retired_run_usage(run_id TEXT PRIMARY KEY,group_id TEXT,usage TEXT,costs TEXT);INSERT INTO runs VALUES('r');INSERT INTO turns VALUES('t','r');INSERT INTO run_budget_groups VALUES('r','g');", "")).unwrap();
    crate::import::initialize(&db).unwrap();
    let raw = json!({"usage":{"prompt_tokens":1000,"completion_tokens":100}});
    for (id, currency, status) in [
        ("one", "USD", "completed"),
        ("two", "CNY", "completed"),
        ("flight", "USD", "requesting"),
    ] {
        let mut raw = raw.clone();
        if id == "one" || id == "flight" {
            raw["usage"]["prompt_tokens_details"] =
                json!({"cached_tokens": if id == "one" {0} else {800}});
        }
        let mut model = priced("openai_compatible");
        model.pricing.as_mut().unwrap().currency = currency.into();
        db.execute(
            aros_storage::Sql::new(
                "SQLite unit fixture",
                "INSERT INTO model_attempts(attempt_id,turn_id,status,response) VALUES(?1,'t',?2,?3)",
                "",
            ),
            params![id, status, raw.to_string()],
        )
        .unwrap();
        db.execute(
            aros_storage::Sql::new(
                "SQLite unit fixture",
                "INSERT INTO attempt_models VALUES(?1,?2)",
                "",
            ),
            params![id, serde_json::to_string(&model).unwrap()],
        )
        .unwrap();
        db.execute(
            aros_storage::Sql::new(
                "SQLite unit fixture",
                "INSERT INTO attempt_usage VALUES(?1,1000,100,'response')",
                "",
            ),
            [id],
        )
        .unwrap();
    }
    initialize(&db).unwrap();
    initialize(&db).unwrap();
    assert_eq!(
        db.query_row(
            aros_storage::Sql::new(
                "SQLite unit fixture",
                "SELECT COUNT(*) FROM attempt_costs",
                ""
            ),
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        2
    );
    let view = summary(&db, crate::usage_scope::UsageScope::Group, "g").unwrap();
    assert_eq!(view.currencies.len(), 2);
    assert_eq!(view.currencies[0].currency, "CNY");
    assert_eq!(view.currencies[0].estimate, Some(0.0028));
    assert_eq!(view.currencies[1].currency, "USD");
    assert_eq!(view.currencies[1].estimate, None);
    assert_eq!(view.currencies[1].known_estimate, 0.0028);
    let mut usage = UsageSummary::default();
    cache::project(&db, crate::usage_scope::UsageScope::Group, "g", &mut usage).unwrap();
    assert_eq!(usage.known_cache_read_tokens, Some(0));
    assert_eq!(usage.known_cache_write_tokens, None);
    assert_eq!(usage.cache_read_unknown_attempt_count, Some(2));
    assert_eq!(usage.cache_write_unknown_attempt_count, Some(3));
}

#[test]
fn terminal_stream_metadata_preserves_cache_meters_after_content_failure() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(aros_storage::Sql::new(
        "SQLite unit fixture",
        "CREATE TABLE events(run_id TEXT,seq INTEGER,event TEXT);",
        "",
    ))
    .unwrap();
    for (seq, data) in [
        (
            1,
            json!({"type":"message_start","message":{"usage":{"input_tokens":200,"cache_read_input_tokens":800,"cache_creation_input_tokens":0,"output_tokens":1}}}),
        ),
        (
            2,
            json!({"type":"message_delta","usage":{"output_tokens":100}}),
        ),
    ] {
        db.execute(
            aros_storage::Sql::new(
                "SQLite unit fixture",
                "INSERT INTO events VALUES('r',?1,?2)",
                "",
            ),
            params![
                seq,
                json!({"kind":"model_delta","data":{"attempt_id":"a","data":data}}).to_string()
            ],
        )
        .unwrap();
    }
    let raw = stream_counters(&db, "r", "a", "anthropic").unwrap();
    assert_eq!(raw["usage"]["output_tokens"], 100);
    let value = amount("anthropic", raw);
    assert!((value.estimate.unwrap() - 0.00136).abs() < 1e-10);
}

#[test]
fn aliyun_cache_tariff_uses_request_structure_without_reading_message_text() {
    let db = Connection::open_in_memory().unwrap();
    let sql = |text| aros_storage::Sql::new("cache tariff fixture", text, "");
    db.execute_batch(sql("CREATE TABLE runs(run_id TEXT PRIMARY KEY);CREATE TABLE turns(turn_id TEXT,run_id TEXT);CREATE TABLE model_attempts(attempt_id TEXT PRIMARY KEY,turn_id TEXT,status TEXT,response TEXT,started_at TEXT,request TEXT);CREATE TABLE attempt_models(attempt_id TEXT,config TEXT);CREATE TABLE attempt_usage(attempt_id TEXT,input_tokens INTEGER,output_tokens INTEGER,usage_source TEXT);INSERT INTO runs VALUES('r');INSERT INTO turns VALUES('t','r');")).unwrap();
    let mut model = priced("openai_compatible");
    model.base_url = "https://dashscope.aliyuncs.com/compatible-mode/v1".into();
    model.pricing_options = Some(vec![ModelPricingOption {
        label: "implicit".into(),
        conditions: json!({"cache_mode":"implicit"}),
        pricing: model.pricing.clone().unwrap(),
    }]);
    let raw = json!({"usage":{"prompt_tokens":1000,"completion_tokens":100,"prompt_tokens_details":{"cached_tokens":800}}});
    for (id, request) in [
        (
            "implicit",
            json!({"messages":[{"role":"user","content":"cache_control is a word, not a request setting"}]}),
        ),
        (
            "explicit",
            json!({"messages":[{"role":"user","content":[{"type":"text","text":"question","cache_control":{"type":"ephemeral"}}]}]}),
        ),
    ] {
        db.execute(sql("INSERT INTO model_attempts VALUES(?1,'t','completed',?2,'2026-11-04T12:00:00Z',?3)"),params![id,raw.to_string(),request.to_string()]).unwrap();
        db.execute(
            sql("INSERT INTO attempt_models VALUES(?1,?2)"),
            params![id, serde_json::to_string(&model).unwrap()],
        )
        .unwrap();
        db.execute(
            sql("INSERT INTO attempt_usage VALUES(?1,1000,100,'response')"),
            [id],
        )
        .unwrap();
    }
    initialize(&db).unwrap();
    let cost = |id: &str| -> AttemptCost {
        let value: String = db
            .query_row(
                sql("SELECT projection FROM attempt_costs WHERE attempt_id=?1"),
                [id],
                |r| r.get(0),
            )
            .unwrap();
        serde_json::from_str(&value).unwrap()
    };
    assert!(cost("implicit").estimate.is_some());
    assert!(cost("explicit").pricing.is_none());
    assert!(cost("explicit").estimate.is_none());
}
