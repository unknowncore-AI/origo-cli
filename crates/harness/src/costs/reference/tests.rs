use super::*;
use aros_storage::params;

fn route(endpoint: &str) -> Route {
    ("openai_compatible".into(), endpoint.into())
}
fn metadata(endpoint: &str, currency: &str) -> BTreeMap<Route, Value> {
    let price = |factor: f64| json!({"currency":currency,"version":"published-v1","source":"https://official.test/pricing","input_per_million":0.15*factor,"output_per_million":0.6*factor,"cached_input_per_million":0.003*factor});
    BTreeMap::from([(
        route(endpoint),
        json!({"models":{"model":{"pricing_options":[{"label":"short","pricing":price(1.0),"conditions":{"max_prompt_tokens":1000}},{"label":"long","pricing":price(2.0),"conditions":{"min_prompt_tokens":1001}}]}}}),
    )])
}

fn attempt(endpoint: &str, cache: Option<u64>) -> Attempt {
    let mut raw = json!({"usage":{"prompt_tokens":1000,"completion_tokens":100}});
    if let Some(cache) = cache {
        raw["usage"]["prompt_cache_hit_tokens"] = json!(cache);
    }
    with_meters(
        Attempt {
            route: route(endpoint),
            model: "model".into(),
            started_at: Some("2026-11-04T12:00:00Z".into()),
            ..Default::default()
        },
        &raw,
        &Usage {
            input_tokens: Some(1000),
            output_tokens: Some(100),
            ..Default::default()
        },
        "completed",
    )
}
#[test]
fn current_reference_prices_keep_meters_and_price_the_same_model_across_channels() {
    let endpoint = "https://api.deepseek.com";
    let view = summarize(
        ScopeUsage {
            attempts: vec![attempt(endpoint, Some(800))],
            retired: false,
        },
        &metadata(endpoint, "USD"),
        "now",
    );
    assert_eq!(view.unpriced_attempt_count, Some(0));
    assert_eq!(view.incomplete_attempt_count, 0);
    let price = &view.currencies[0];
    assert!((price.min_estimate.unwrap() - 0.0000924).abs() < 1e-12);
    assert!((price.max_estimate.unwrap() - 0.0000924).abs() < 1e-12);
    assert_eq!(view.sources.len(), 1);
    let incomplete = summarize(
        ScopeUsage {
            attempts: vec![attempt(endpoint, None)],
            retired: false,
        },
        &metadata(endpoint, "USD"),
        "now",
    );
    assert_eq!(incomplete.incomplete_attempt_count, 1);
    assert_eq!(incomplete.currencies[0].estimate, None);
    assert!((incomplete.currencies[0].min_estimate.unwrap() - 0.000063).abs() < 1e-12);
    assert!((incomplete.currencies[0].max_estimate.unwrap() - 0.00021).abs() < 1e-12);
    let mut missing_output = attempt(endpoint, None);
    missing_output
        .meters
        .iter_mut()
        .find(|(meter, _)| *meter == "output")
        .unwrap()
        .1 = None;
    let unbounded = summarize(
        ScopeUsage {
            attempts: vec![missing_output],
            ..Default::default()
        },
        &metadata(endpoint, "USD"),
        "now",
    );
    assert_eq!(unbounded.incomplete_attempt_count, 1);
    assert_eq!(unbounded.currencies[0].min_estimate, None);
    let gateway = summarize(
        ScopeUsage {
            attempts: vec![attempt("https://custom.test", Some(800))],
            retired: false,
        },
        &metadata("https://custom.test", "USD"),
        "now",
    );
    assert_eq!(gateway.unpriced_attempt_count, Some(0));
    assert_eq!(gateway.currencies[0].estimate, price.estimate);
    let retired = summarize(
        ScopeUsage {
            attempts: vec![attempt(endpoint, Some(800))],
            retired: true,
        },
        &metadata(endpoint, "USD"),
        "now",
    );
    assert_eq!(retired.unpriced_attempt_count, None);
    assert_eq!(retired.currencies[0].min_estimate, None);
    assert_eq!(
        retired.currencies[0].known_min_estimate,
        price.known_min_estimate
    );
}

#[test]
fn retained_unknown_cache_calls_use_bundled_prices_as_bounds_not_exact_costs() {
    let endpoint = "https://gateway.example/v1";
    let source = "https://developers.openai.com/api/docs/pricing.md";
    let bundled: Value =
        serde_json::from_str(include_str!("../../model/catalog_reference_prices.json")).unwrap();
    let prices = BTreeMap::from([(
        route(endpoint),
        json!({"models": bundled["sources"][source]}),
    )]);
    let attempts = [(27724, 321), (109877, 1298)]
        .into_iter()
        .map(|(input, output)| {
            with_meters(
                Attempt {
                    route: route(endpoint),
                    model: "gpt-6.2-sol".into(),
                    ..Default::default()
                },
                &json!({"usage":{"prompt_tokens":input,"completion_tokens":output}}),
                &Usage {
                    input_tokens: Some(input),
                    output_tokens: Some(output),
                    ..Default::default()
                },
                "completed",
            )
        })
        .collect();
    let view = summarize(
        ScopeUsage {
            attempts,
            ..Default::default()
        },
        &prices,
        "calculated-now",
    );
    assert_eq!(view.unpriced_attempt_count, Some(0));
    assert_eq!(view.incomplete_attempt_count, 2);
    assert_eq!(view.currencies.len(), 1);
    let currency = &view.currencies[0];
    assert_eq!(currency.currency, "USD");
    assert_eq!(currency.estimate, None);
    assert_eq!(currency.known_estimate, None);
    assert!((currency.min_estimate.unwrap() - 0.0299501).abs() < 1e-10);
    assert!((currency.max_estimate.unwrap() - 0.291392).abs() < 1e-10);
    assert_eq!(view.sources.len(), 1);
    assert_eq!(view.sources[0].url, source);
    assert_eq!(
        view.sources[0].retrieved_at.as_deref(),
        bundled["sources"][source]["gpt-6.2-sol"]["retrieved_at"].as_str()
    );
    assert_eq!(view.as_of, "calculated-now");
}

#[test]
fn reference_prices_follow_each_attempt_route_without_channel_fallback() {
    let direct = "https://api.moonshot.cn/v1";
    let channel = "https://dashscope.aliyuncs.com/compatible-mode/v1";
    let mut prices = metadata(direct, "USD");
    prices.extend(metadata(channel, "CNY"));
    let view = summarize(
        ScopeUsage {
            attempts: vec![attempt(direct, Some(800)), attempt(channel, Some(800))],
            ..Default::default()
        },
        &prices,
        "now",
    );
    assert_eq!(view.unpriced_attempt_count, Some(0));
    assert_eq!(view.incomplete_attempt_count, 0);
    assert_eq!(view.currencies.len(), 2);
    assert_eq!(view.currencies[0].currency, "CNY");
    assert_eq!(view.currencies[1].currency, "USD");
    for price in view.currencies {
        assert!((price.estimate.unwrap() - 0.0000924).abs() < 1e-12);
    }

    let mut other_provider = attempt(channel, Some(800));
    other_provider.route.0 = "anthropic".into();
    let unknown = summarize(
        ScopeUsage {
            attempts: vec![attempt("https://custom.test/v1", Some(800)), other_provider],
            ..Default::default()
        },
        &prices,
        "now",
    );
    assert_eq!(unknown.unpriced_attempt_count, Some(2));
    assert!(unknown.currencies.is_empty());
}

fn fixture_sql(text: &str) -> Sql<'_> {
    // Fixtures use the same table shape on both supported stores.
    Sql::new("reference fixture", text, text)
}
fn fixture(db: Connection) -> Connection {
    db.execute_batch(fixture_sql("CREATE TABLE runs(run_id TEXT PRIMARY KEY);CREATE TABLE turns(turn_id TEXT,run_id TEXT);CREATE TABLE model_operations(operation_key TEXT PRIMARY KEY,budget_group_id TEXT);CREATE TABLE model_attempts(attempt_id TEXT PRIMARY KEY,turn_id TEXT,operation_key TEXT,status TEXT,response TEXT,started_at TEXT DEFAULT '2026-11-04T12:00:00Z',request TEXT DEFAULT '{}' );CREATE TABLE attempt_models(attempt_id TEXT,config TEXT);CREATE TABLE attempt_usage(attempt_id TEXT,input_tokens BIGINT,output_tokens BIGINT,usage_source TEXT);CREATE TABLE run_budget_groups(run_id TEXT,group_id TEXT);CREATE TABLE retired_run_usage(run_id TEXT PRIMARY KEY,group_id TEXT,usage TEXT,costs TEXT);CREATE TABLE events(run_id TEXT,seq INTEGER,event TEXT);INSERT INTO runs VALUES('r'),('other');INSERT INTO turns VALUES('t','r'),('t2','other');INSERT INTO run_budget_groups VALUES('r','g');")).unwrap();
    if db.is_postgres() {
        db.execute_batch(fixture_sql(
            "ALTER TABLE model_attempts ADD COLUMN row_order BIGSERIAL;
             ALTER TABLE events ADD COLUMN index_data TEXT",
        ))
        .unwrap();
    }
    crate::import::initialize(&db).unwrap();
    let raw = json!({"usage":{"prompt_tokens":1000,"completion_tokens":100,"prompt_cache_hit_tokens":800},"choices":[{"message":{"content":"not price input"}}]});
    for (id, turn, stream) in [
        ("response", "t", false),
        ("stream", "t", true),
        ("excluded", "t2", false),
    ] {
        let model = ModelConfig {
            provider: "openai_compatible".into(),
            model: "model".into(),
            base_url: "https://api.deepseek.com".into(),
            ..Default::default()
        };
        db.execute(fixture_sql("INSERT INTO model_attempts(attempt_id,turn_id,status,response) VALUES($1,$2,'completed',$3)"),params![id,turn,(!stream).then(||raw.to_string())]).unwrap();
        db.execute(
            fixture_sql("INSERT INTO attempt_models VALUES($1,$2)"),
            params![id, serde_json::to_string(&model).unwrap()],
        )
        .unwrap();
        db.execute(
            fixture_sql("INSERT INTO attempt_usage VALUES($1,1000,100,$2)"),
            params![id, if stream { "stream" } else { "response" }],
        )
        .unwrap();
    }
    let delta = aros_protocol::RunEvent {
        run_id: "r".into(),
        seq: 1,
        kind: aros_protocol::RunEventKind::ModelDelta,
        data: json!({"attempt_id": "stream", "data": {"usage": raw["usage"]}}),
        ..Default::default()
    };
    let body = serde_json::to_string(&delta).unwrap();
    if db.is_postgres() {
        let index = crate::store::content_index::event(&delta).unwrap();
        db.execute(
            fixture_sql("INSERT INTO events(run_id,seq,event,index_data) VALUES('r',1,$1,$2)"),
            [body, index],
        ).unwrap();
    } else {
        db.execute(fixture_sql("INSERT INTO events(run_id,seq,event) VALUES('r',1,$1)"), [body]).unwrap();
    }
    super::super::initialize(&db).unwrap();
    db
}

#[test]
fn historical_usage_is_repriced_without_modifying_recorded_costs_or_fetching_messages() {
    check_historical(Connection::open_in_memory().unwrap());
}
fn check_historical(db: Connection) {
    let db = fixture(db);
    let before = super::super::summary(&db, UsageScope::Group, "g").unwrap();
    assert_eq!(before.unpriced_attempt_ids.len(), 2);
    let mut input = ReferenceCostInput::default();
    input.read(&db, UsageScope::Group, "g").unwrap();
    input.read(&db, UsageScope::Run, "r").unwrap();
    let scope = input.scopes.remove("g").unwrap();
    assert_eq!(scope.attempts.len(), 2);
    assert_eq!(scope.attempts[0].meters, scope.attempts[1].meters);
    let view = summarize(scope, &metadata("https://api.deepseek.com", "USD"), "now");
    assert!((view.currencies[0].min_estimate.unwrap() - 0.0001848).abs() < 1e-12);
    assert_eq!(
        view,
        summarize(
            input.scopes.remove("r").unwrap(),
            &metadata("https://api.deepseek.com", "USD"),
            "now"
        )
    );
    assert_eq!(before, super::super::summary(&db, UsageScope::Group, "g").unwrap());
    let projection: String = db
        .query_row(
            fixture_sql("SELECT projection FROM attempt_costs WHERE attempt_id='response'"),
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&projection).unwrap()["reason"],
        "price_not_configured"
    );
}

#[cfg(unix)]
#[path = "../../../../storage/tests/support/postgres.rs"]
mod postgres;

#[cfg(unix)]
#[test]
fn postgres_reference_uses_retained_usage_without_rewriting_prices() {
    if std::env::var_os("AROS_TEST_PG_BIN").is_none() {
        return;
    }
    let pg = postgres::Pg::launch();
    std::env::set_var(
        "AROS_REFERENCE_PRICE_PG",
        format!(
            "host=localhost port={} user=aros_fixture dbname=postgres",
            pg.port
        ),
    );
    let db = Connection::open_postgres(
        &aros_storage::PostgresConfig {
            connection_ref: "AROS_REFERENCE_PRICE_PG".into(),
            tls_mode: aros_storage::TlsMode::VerifyFull,
            tls_ca_file: Some(pg.directory.path().join("server.crt")),
            connect_timeout_ms: 2000,
            operation_timeout_ms: 3000,
        },
        "reference_price_test",
    )
    .unwrap();
    check_historical(db);
}

#[cfg(unix)]
#[test]
fn postgres_reference_handles_long_request_history() {
    if std::env::var_os("AROS_TEST_PG_BIN").is_none() {
        return;
    }
    let pg = postgres::Pg::launch();
    std::env::set_var(
        "AROS_REFERENCE_LONG_PG",
        format!("host=localhost port={} user=aros_fixture dbname=postgres", pg.port),
    );
    check_reference_projection(aros_storage::StoreConfig {
        backend: aros_storage::BackendConfig::Postgres(aros_storage::PostgresConfig {
            connection_ref: "AROS_REFERENCE_LONG_PG".into(),
            tls_mode: aros_storage::TlsMode::VerifyFull,
            tls_ca_file: Some(pg.directory.path().join("server.crt")),
            connect_timeout_ms: 2000,
            operation_timeout_ms: 30000,
        }),
        namespace: "reference_long_test".into(),
    });
}

#[test]
fn sqlite_reference_prepares_only_selected_history_and_preserves_settlement() {
    check_reference_projection(aros_storage::StoreConfig::default());
}

fn check_reference_projection(config: aros_storage::StoreConfig) {
    use crate::HarnessOptions;
    use aros_execution::LocalExecutor;
    use std::{sync::Arc, time::Instant};

    let temp = tempfile::tempdir().unwrap();
    let executor = Arc::new(LocalExecutor::open(temp.path().join("workspace"), temp.path().join("execution")).unwrap());
    let harness = Harness::open_with_storage(temp.path().join("harness.sqlite"), executor.clone(), HarnessOptions::default(), config.clone()).unwrap();
    let model = ModelConfig {
        provider: "openai_compatible".into(),
        model: "model".into(),
        base_url: "https://dashscope.aliyuncs.com/compatible-mode/v1".into(),
        pricing: Some(ModelPricing {
            currency: "USD".into(), version: "original".into(), source: "https://original.test/pricing".into(),
            input_per_million: 0.15, output_per_million: 0.6, cached_input_per_million: Some(0.003),
            ..Default::default()
        }),
        ..Default::default()
    };
    for (id, user) in [("r", "owner"), ("other", "another-owner")] {
        harness.submit_run(RunSpec {
            run_id: id.into(), model: model.clone(),
            scope: Scope { user_id: user.into(), workspace_id: "research".into(), ..Default::default() },
            workspace_root: executor.workspace().root().to_string_lossy().into(),
            messages: vec![Message::text(format!("input-{id}"), MessageRole::User, "Continue research")],
            ..Default::default()
        }).unwrap();
    }
    let request = json!({"messages":[{"role":"user","content":"research context ".repeat(65536)}]}).to_string();
    let response = json!({"usage":{"prompt_tokens":1000,"completion_tokens":100,"prompt_cache_hit_tokens":800},"choices":[{"message":{"content":"Retained answer"}}]}).to_string();
    {
        let mut db = harness.inner.store.connection.lock().unwrap();
        let tx = db.transaction().unwrap();
        tx.execute_batch(fixture_sql("INSERT INTO turns(turn_id,run_id,ordinal,status,request) VALUES('t','r',1,'responded','{}'),('t-other','other',1,'responded','{}')")).unwrap();
        for n in 0..99 {
            let id = format!("history-{n}");
            let run = if n == 98 { "other" } else { "r" };
            let turn = if n == 98 { "t-other" } else { "t" };
            let status = if n == 97 { "requesting" } else if n == 96 { "unknown" } else { "completed" };
            tx.execute(fixture_sql("INSERT INTO model_attempts(attempt_id,turn_id,status,started_at,response,request) VALUES($1,$2,$3,'2026-11-04T12:00:00Z',$4,$5)"), params![id,turn,status,(n < 96 || n == 98).then_some(&response),(n != 96).then_some(&request)]).unwrap();
            tx.execute(fixture_sql("INSERT INTO attempt_models(attempt_id,config) VALUES($1,$2)"), params![id,serde_json::to_string(&model).unwrap()]).unwrap();
            tx.execute(fixture_sql("INSERT INTO attempt_usage(attempt_id,run_id,input_tokens,output_tokens,total_tokens,usage_source) VALUES($1,$2,$3,$4,$5,$6)"), params![id,run,(n != 96).then_some(1000),(n < 96 || n == 98).then_some(100),(n < 96 || n == 98).then_some(1100),(n < 96 || n == 98).then_some("response")]).unwrap();
        }
        super::super::initialize(&tx).unwrap();
        tx.commit().unwrap();
    }
    let recorded = harness.account_usage_summary("owner").unwrap();
    let costs_before = saved_costs(&harness);
    {
        let db = harness.inner.store.connection.lock().unwrap();
        db.execute_batch(fixture_sql("ALTER TABLE attempt_costs DROP COLUMN reference_usage")).unwrap();
        super::super::initialize(&db).unwrap();
        let populated: u64 = db.query_row(fixture_sql("SELECT count(*) FROM attempt_costs WHERE reference_usage IS NOT NULL"), [], |row| row.get(0)).unwrap();
        assert_eq!(populated, 0);
    }
    let started = Instant::now();
    let (cold_usage, mut cold) = harness.account_usage_for_display("owner").unwrap();
    let cold_elapsed = started.elapsed();
    assert_eq!(cold_usage, recorded);
    assert_eq!(cold.scopes["owner"].attempts.len(), 98);
    assert_eq!(cold.scopes["owner"].attempts.iter().filter(|attempt| attempt.cache_mode.as_deref() == Some("implicit")).count(), 96);
    let cold_price = summarize(cold.scopes.remove("owner").unwrap(), &metadata(&model.base_url, "CNY"), "now");
    assert_eq!(cold_price.unpriced_attempt_count, Some(1));
    assert_eq!(cold_price.incomplete_attempt_count, 1);
    assert!((cold_price.currencies[0].known_min_estimate - 96.0 * 0.0000924).abs() < 1e-12);
    {
        let db = harness.inner.store.connection.lock().unwrap();
        let (total, filled): (u64,u64) = db.query_row(fixture_sql("SELECT count(*),count(reference_usage) FROM attempt_costs"), [], |row| Ok((row.get(0)?,row.get(1)?))).unwrap();
        assert_eq!((total, filled), (98, 97));
        let active: bool = db.query_row(fixture_sql("SELECT EXISTS(SELECT 1 FROM attempt_costs WHERE attempt_id='history-97')"), [], |row| row.get(0)).unwrap();
        assert!(!active);
        assert!(super::super::input::pending_reference(&db, UsageScope::Account, "owner").unwrap().is_empty());
        if db.is_postgres() {
            let schema = format!("{}_harness", config.namespace);
            db.execute_batch(fixture_sql(&format!("CREATE ROLE reference_reader; GRANT USAGE ON SCHEMA {schema} TO reference_reader; GRANT SELECT ON ALL TABLES IN SCHEMA {schema} TO reference_reader; REVOKE SELECT ON {schema}.model_attempts,{schema}.events FROM reference_reader; GRANT SELECT(attempt_id,turn_id,operation_key,status,started_at,finished_at,row_order,response) ON {schema}.model_attempts TO reference_reader"))).unwrap();
            harness.inner.store.reader().unwrap().execute_batch(fixture_sql("SET ROLE reference_reader")).unwrap();
        }
    }
    let started = Instant::now();
    let (warm_usage, mut warm) = harness.account_usage_for_display("owner").unwrap();
    let warm_elapsed = started.elapsed();
    assert_eq!(warm_usage, cold_usage);
    assert_eq!(cold_price, summarize(warm.scopes.remove("owner").unwrap(), &metadata(&model.base_url, "CNY"), "now"));
    if matches!(config.backend, aros_storage::BackendConfig::Postgres(_)) {
        harness.inner.store.reader().unwrap().execute_batch(fixture_sql("RESET ROLE")).unwrap();
    }
    assert_eq!(costs_before, saved_costs(&harness));
    eprintln!("reference display: {} request bytes; cold {:?}; warm {:?}", request.len() * 96, cold_elapsed, warm_elapsed);
    {
        let mut db = harness.inner.store.connection.lock().unwrap();
        let retained: u64 = db.query_row(fixture_sql("SELECT count(*) FROM model_attempts WHERE request=$1 AND response=$2"), params![request,response], |row| row.get(0)).unwrap();
        assert_eq!(retained, 97);
        db.execute_batch(fixture_sql("UPDATE attempt_costs SET reference_usage=NULL WHERE attempt_id='history-0'")).unwrap();
        let old_batch = super::super::input::pending_reference(&db, UsageScope::Account, "owner").unwrap();
        assert_eq!(old_batch.len(), 1);
        let tx = db.transaction().unwrap();
        let updated = json!({"usage":{"prompt_tokens":1200,"completion_tokens":200,"prompt_cache_hit_tokens":600}}).to_string();
        tx.execute(fixture_sql("UPDATE model_attempts SET status='completed',response=$1 WHERE attempt_id IN ('history-0','history-97')"), [&updated]).unwrap();
        tx.execute_batch(fixture_sql("UPDATE attempt_usage SET input_tokens=1200,output_tokens=200,total_tokens=1400,usage_source='response' WHERE attempt_id IN ('history-0','history-97')")).unwrap();
        for id in ["history-0", "history-97"] { super::super::record(&tx, id).unwrap(); }
        for (id, usage) in old_batch {
            assert_eq!(tx.execute(crate::store::queries::FILL_REFERENCE_USAGE, params![id,usage]).unwrap(), 0);
        }
        tx.commit().unwrap();
    }
    let (_, mut settled) = harness.account_usage_for_display("owner").unwrap();
    assert_eq!(settled.scopes["owner"].attempts.iter().filter(|attempt| attempt.meters.contains(&("cache_read",Some(600)))).count(), 2);
    let settled = summarize(settled.scopes.remove("owner").unwrap(), &metadata(&model.base_url, "CNY"), "now");
    assert_eq!(settled.unpriced_attempt_count, Some(1));
    assert_eq!(settled.incomplete_attempt_count, 0);
    let (_, mut run) = harness.run_usage_for_display(&["r".into()]).unwrap();
    let run = summarize(run.scopes.remove("r").unwrap(), &metadata(&model.base_url, "CNY"), "now");
    assert_eq!(settled.unpriced_attempt_count, run.unpriced_attempt_count);
    assert_eq!(settled.incomplete_attempt_count, run.incomplete_attempt_count);
    assert_eq!(settled.sources, run.sources);
    assert_eq!(settled.currencies[0].currency, run.currencies[0].currency);
    assert!((settled.currencies[0].known_min_estimate - run.currencies[0].known_min_estimate).abs() < 1e-12);
}

fn saved_costs(harness: &Harness) -> Vec<(String,String)> {
    harness.inner.store.reader().unwrap()
        .prepare(fixture_sql("SELECT attempt_id,projection FROM attempt_costs ORDER BY attempt_id")).unwrap()
        .query_map([], |row| Ok((row.get(0)?,row.get(1)?))).unwrap()
        .collect::<std::result::Result<Vec<_>,_>>().unwrap()
}

#[tokio::test]
#[ignore = "public reference documents only; no gateway, credentials, or model calls"]
async fn live_gateway_reference_uses_official_model_names_and_token_meters() {
    let endpoint = "https://gateway.example/v1";
    let client = crate::model::ModelClient::new().unwrap();
    let model = ModelConfig {
        provider: "openai_compatible".into(),
        base_url: endpoint.into(),
        ..Default::default()
    };
    let ids = [
        "deepseek-v4.1-flash",
        "deepseek/deepseek-flash",
        "openai/gpt-6.2-sol",
        "gpt-6-astra",
        "deepseek-v4.1-flash-unknown",
    ]
    .map(String::from);
    let prices = client.public_metadata(&model, &ids).await.unwrap();
    let metadata = BTreeMap::from([(route(endpoint), prices)]);
    for (index, id) in ids.iter().enumerate() {
        let mut call = attempt(endpoint, Some(800));
        call.model = id.clone();
        let view = summarize(
            ScopeUsage {
                attempts: vec![call],
                ..Default::default()
            },
            &metadata,
            "now",
        );
        if index == ids.len() - 1 {
            assert_eq!(view.unpriced_attempt_count, Some(1));
            assert!(view.currencies.is_empty());
            continue;
        }
        assert_eq!(view.unpriced_attempt_count, Some(0), "{id}");
        assert_eq!(view.incomplete_attempt_count, 0, "{id}");
        assert_eq!(view.currencies.len(), 1, "{id}");
        let price = &view.currencies[0];
        assert_eq!(price.currency, if index < 2 { "CNY" } else { "USD" });
        assert!(price.estimate.is_some_and(|amount| amount > 0.0), "{id}");
        assert_eq!(view.sources.len(), 1, "{id}");
        assert!(!view.sources[0].url.contains("gateway.example"));
        println!("{id}: {} {}", price.currency, price.estimate.unwrap());
    }
}

#[tokio::test]
#[ignore = "reads current model-owner price pages, with no model credentials"]
async fn live_official_reference_prices_cover_direct_and_gateway_models() {
    let endpoint = "https://api.deepseek.com";
    let client = crate::model::ModelClient::new().unwrap();
    let model = ModelConfig {
        provider: "openai_compatible".into(),
        base_url: endpoint.into(),
        ..Default::default()
    };
    let value = client
        .public_metadata(
            &model,
            &[
                "deepseek-flash".into(),
                "deepseek-v4.1-flash-1017".into(),
                "kimi/kimi-k3.1-pro".into(),
                "claude-opus-5-5".into(),
                "claude-fable-5-1".into(),
                "models/gemini-3.8-flash".into(),
                "models/gemini-4-argon".into(),
                "qwen3.8-max".into(),
                "gpt-5.2".into(),
                "grok-4.7".into(),
                "minimax-m3.1-flash".into(),
                "glm-5.3".into(),
            ],
        )
        .await
        .unwrap();
    let mut original = attempt(endpoint, Some(800));
    original.model = "deepseek-flash".into();
    let view = summarize(
        ScopeUsage {
            attempts: vec![original],
            retired: false,
        },
        &BTreeMap::from([(route(endpoint), value.clone())]),
        &crate::store::now(),
    );
    assert_eq!(view.unpriced_attempt_count, Some(0));
    assert_eq!(view.incomplete_attempt_count, 0);
    assert_eq!(view.currencies[0].currency, "CNY");
    assert!(view.currencies[0].min_estimate.unwrap() > 0.0);
    assert!(view.currencies[0].max_estimate >= view.currencies[0].min_estimate);
    assert!(view
        .sources
        .iter()
        .all(|v| v.url == "https://api-docs.deepseek.com/zh-cn/quick_start/pricing/"));
    let mut missing = Vec::new();
    for id in ["deepseek-v4.1-flash-1017", "kimi/kimi-k3.1-pro", "claude-opus-5-5", "claude-fable-5-1", "models/gemini-3.8-flash", "models/gemini-4-argon", "qwen3.8-max", "gpt-5.2", "grok-4.7", "minimax-m3.1-flash", "glm-5.3"] {
        let mut routed = attempt(
            "https://dashscope.aliyuncs.com/compatible-mode/v1",
            Some(800),
        );
        routed.model = id.into();
        let cost = summarize(
            ScopeUsage {
                attempts: vec![routed],
                retired: false,
            },
            &BTreeMap::from([(
                route("https://dashscope.aliyuncs.com/compatible-mode/v1"),
                value.clone(),
            )]),
            &crate::store::now(),
        );
        if cost.unpriced_attempt_count != Some(0) {
            missing.push(id);
            println!("No price for {id}: {}", value["models"][id]);
            continue;
        }
        assert_eq!(cost.incomplete_attempt_count, 0, "{id}");
        assert!(cost.currencies[0].estimate.unwrap() > 0.0, "{id}");
        println!("{id}: {} {}", cost.currencies[0].currency, cost.currencies[0].estimate.unwrap());
    }
    assert!(missing.is_empty(), "Missing published prices: {missing:?}");
}
