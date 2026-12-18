use super::{server, spec, ModelClient, Plan};
use serde_json::json;
use std::sync::Arc;

#[tokio::test]
async fn unavailable_directory_does_not_resolve_a_key_or_change_the_model() {
    let client = ModelClient::new()
        .unwrap()
        .with_credential_resolver(Arc::new(|_, _| {
            panic!("An unavailable directory must not resolve credentials")
        }));
    for (provider, path) in [
        ("openai_compatible", "/api/plan/v3"),
        ("openai_compatible", "/api/plan/v3/"),
        ("openai_compatible", "/api/plan/v3/chat/completions"),
        ("openai_compatible", "/api/plan/v3/models"),
        ("openai_responses", "/api/plan/v3/responses"),
    ] {
        let mut model = spec(provider, format!("https://ark.cn-beijing.volces.com{path}")).model;
        model.credential_ref = Some("saved-plan-account".into());
        let before = model.clone();
        for error in [
            client.discover_catalog(&model, None).await.unwrap_err(),
            client.catalog(&model).await.unwrap_err(),
        ] {
            assert_eq!(error.info().code, "catalog_unavailable");
            assert!(!error.info().retryable);
        }
        assert_eq!(model, before);
    }
}

#[tokio::test]
async fn unavailable_directory_allows_an_explicit_catalog_and_retains_authentication_errors() {
    let mut rejected =
        Plan::json(json!({"error":{"type":"authentication_error","message":"Invalid API key"}}));
    rejected.status = 401;
    let (base, requests, task) = server(vec![
        Plan::json(json!({"data":[{"id":"configured-plan-model"}]})),
        rejected,
    ])
    .await;
    let mut model = spec(
        "openai_compatible",
        "https://ark.cn-beijing.volces.com/api/plan/v3".into(),
    )
    .model;
    model
        .provider_options
        .insert("catalog_url".into(), json!(format!("{base}/directory")));
    let client = ModelClient::new().unwrap();
    let catalog = client
        .discover_catalog(&model, Some("fixture-key"))
        .await
        .unwrap();
    assert_eq!(catalog["data"][0]["id"], "configured-plan-model");
    let error = client
        .discover_catalog(&model, Some("fixture-key"))
        .await
        .unwrap_err();
    assert_eq!(error.info().code, "authentication");
    assert!(!error.info().retryable);
    task.await.unwrap();
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests
        .iter()
        .all(|request| request.head.starts_with("GET /directory ")));
}

#[tokio::test]
async fn discovery_retains_native_reasoning_controls_without_changing_model_settings() {
    let raw = json!({"data":[
        {"id":"lab/mandatory", "reasoning":{
            "supported_efforts":["high","medium","low","none"], "default_effort":"medium",
            "default_enabled":true, "mandatory":true, "supports_max_tokens":true}},
        {"id":"lab/all", "reasoning":{"supported_efforts":null,"mandatory":false}},
        {"id":"lab/budget", "reasoning":{"supports_max_tokens":true,"default_enabled":false}},
        {"id":"lab/unknown", "reasoning":true},
        {"id":"lab/object", "reasoning":{}},
        {"id":"lab/explicit", "capabilities":{"reasoning":false,"reasoning_efforts":[]},
            "reasoning":{"supported_efforts":null}},
        {"id":"lab/invalid", "reasoning":{"supported_efforts":["high",3]}},
        {"id":"lab/native", "capabilities":{"reasoning_efforts":["low","high"]},
            "reasoning_control":{"effort_path":["thinking","effort"],"default_effort":"high"}}
    ]});
    let (base, requests, task) = server(vec![Plan::json(raw.clone())]).await;
    let mut model = spec("openai_compatible", format!("{base}/v1")).model;
    model
        .extra_body
        .insert("reasoning_effort".into(), json!("low"));
    let before = model.clone();
    let result = ModelClient::new()
        .unwrap()
        .discover_catalog(&model, None)
        .await
        .unwrap();
    assert_eq!(result["data"], raw["data"]);
    assert_eq!(model, before);
    let models = &result["aros_metadata"]["models"];
    let mandatory = &models["lab/mandatory"];
    assert_eq!(
        mandatory["capabilities"],
        json!({
            "reasoning":true,"reasoning_disable":false,"reasoning_efforts":["high","medium","low"]
        })
    );
    assert_eq!(
        mandatory["reasoning_control"],
        json!({
            "efforts":["high","medium","low"], "effort_path":["reasoning_effort"],
            "default_effort":"medium", "default_enabled":true, "source":format!("{base}/v1/models"),
            "basis":"declared"
        })
    );
    let declared: aros_protocol::ModelCatalogEntryMetadata =
        serde_json::from_value(mandatory.clone()).unwrap();
    let selected = aros_protocol::ModelConfig {
        capabilities: declared.capabilities,
        reasoning_control: declared.reasoning_control,
        ..model.clone()
    };
    assert_eq!(selected.extra_body, before.extra_body);
    assert_eq!(
        serde_json::from_value::<aros_protocol::ModelConfig>(
            serde_json::to_value(&selected).unwrap()
        )
        .unwrap(),
        selected
    );
    let mut request = spec("openai_compatible", format!("{base}/v1"));
    request.model = selected;
    let body = ModelClient::request_body(&request, &request.messages).unwrap();
    assert!(body.get("reasoning_control").is_none());
    assert!(body.get("capabilities").is_none());
    assert_eq!(body["reasoning_effort"], "low");
    request.model.extra_body.remove("reasoning_effort");
    request
        .model
        .extra_body
        .insert("reasoning".into(), json!({"effort":"high"}));
    let body = ModelClient::request_body(&request, &request.messages).unwrap();
    assert_eq!(body["reasoning"]["effort"], "high");
    assert!(body.get("reasoning_effort").is_none());
    assert!(body.get("reasoning_control").is_none());
    assert!(models["lab/all"]["capabilities"]
        .get("reasoning_efforts")
        .is_none());
    assert!(models["lab/all"].get("reasoning_control").is_none());
    assert_eq!(models["lab/all"]["capabilities"]["reasoning_disable"], true);
    assert!(models["lab/budget"]["capabilities"]
        .get("reasoning_efforts")
        .is_none());
    assert_eq!(
        models["lab/budget"]["reasoning_control"]["default_enabled"],
        false
    );
    assert!(models["lab/budget"]["reasoning_control"]
        .get("effort_path")
        .is_none());
    assert!(models["lab/budget"]["reasoning_control"]
        .get("budget_path")
        .is_none());
    assert!(models["lab/budget"]["reasoning_control"]
        .get("enabled_path")
        .is_none());
    assert!(models["lab/unknown"]["capabilities"]
        .get("reasoning_efforts")
        .is_none());
    assert!(models["lab/unknown"].get("reasoning_control").is_none());
    assert!(models["lab/object"]["capabilities"]
        .get("reasoning_efforts")
        .is_none());
    assert!(models["lab/object"].get("reasoning_control").is_none());
    assert!(models["lab/explicit"].get("reasoning_control").is_none());
    assert!(models["lab/invalid"]["capabilities"]
        .get("reasoning_efforts")
        .is_none());
    assert_eq!(
        models["lab/native"]["reasoning_control"]["effort_path"],
        json!(["thinking", "effort"])
    );
    assert_eq!(
        models["lab/native"]["reasoning_control"]["default_effort"],
        "high"
    );
    let router = spec("openai_compatible", "https://openrouter.ai/api/v1".into()).model;
    let router_url = reqwest::Url::parse("https://openrouter.ai/api/v1/models").unwrap();
    let router_result = super::super::catalog_metadata::from_native(&router, &router_url, &raw);
    let router_models = &router_result["models"];
    assert_eq!(
        router_models["lab/all"]["capabilities"]["reasoning_efforts"],
        json!(["max", "xhigh", "high", "medium", "low", "minimal", "none"])
    );
    for id in ["lab/budget", "lab/object"] {
        assert_eq!(
            router_models[id]["capabilities"]["reasoning_efforts"],
            json!([])
        );
    }
    assert_eq!(
        router_models["lab/mandatory"]["reasoning_control"]["effort_path"],
        json!(["reasoning", "effort"])
    );
    assert_eq!(
        router_models["lab/mandatory"]["reasoning_control"]["enabled_path"],
        json!(["reasoning", "enabled"])
    );
    assert_eq!(
        router_models["lab/budget"]["reasoning_control"]["budget_path"],
        json!(["reasoning", "max_tokens"])
    );
    task.await.unwrap();
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].head.starts_with("GET /v1/models "));
    assert_eq!(requests[0].body, serde_json::Value::Null);
}

#[tokio::test]
async fn discovery_follows_native_cursors_with_an_unsaved_key() {
    let first = json!({"data":[{"id":"first","max_tokens":8192}],"has_more":true,"first_id":"first","last_id":"first","vendor":"kept"});
    let last = json!({"data":[{"id":"second","max_tokens":16384}],"has_more":false,"first_id":"second","last_id":"second"});
    let (base, requests, task) = server(vec![Plan::json(first), Plan::json(last)]).await;
    let client = ModelClient::new().unwrap();
    let mut model = spec("anthropic", format!("{base}/v1/messages?limit=1")).model;
    model.model.clear();
    model.api_key_env = Some("AROS_CATALOG_UNUSED_OLD_KEY".into());
    let before = serde_json::to_value(&model).unwrap();
    let result = client
        .discover_catalog(&model, Some("entered-key"))
        .await
        .unwrap();
    assert_eq!(result["data"].as_array().unwrap().len(), 2);
    assert_eq!(result["data"][1]["max_tokens"], 16384);
    assert_eq!(result["first_id"], "first");
    assert_eq!(result["last_id"], "second");
    assert_eq!(result["has_more"], false);
    assert_eq!(result["vendor"], "kept");
    assert_eq!(result["aros_catalog_pages"][0]["has_more"], true);
    assert_eq!(serde_json::to_value(&model).unwrap(), before);
    assert!(!result.to_string().contains("entered-key"));
    task.await.unwrap();
    let requests = requests.lock().unwrap();
    assert!(requests[0].head.starts_with("GET /v1/models?limit=1 "));
    assert!(requests[1]
        .head
        .starts_with("GET /v1/models?limit=1&after_id=first "));
    for request in requests.iter() {
        assert!(request.head.contains("x-api-key: entered-key"));
        assert!(request.head.contains("anthropic-version: 2023-06-01"));
        assert_eq!(request.body, serde_json::Value::Null);
    }
}

#[tokio::test]
async fn discovery_keeps_gemini_and_cohere_model_metadata_across_pages() {
    let plans = vec![
        Plan::json(
            json!({"models":[{"name":"models/one","inputTokenLimit":1000}],"nextPageToken":"next one"}),
        ),
        Plan::json(json!({"models":[{"name":"models/two","outputTokenLimit":500}]})),
        Plan::json(
            json!({"models":[{"name":"one","context_length":1000}],"next_page_token":"next-two"}),
        ),
        Plan::json(json!({"models":[{"name":"two","endpoints":["chat"]}]})),
        Plan::json(json!({"models":[{"name":"single-page"}],"next_page_token":"still-native"})),
    ];
    let (base, requests, task) = server(plans).await;
    let client = ModelClient::new().unwrap();
    let gemini = spec("gemini", format!("{base}/v1beta?pageSize=1")).model;
    let cohere = spec("cohere", format!("{base}/v2/chat?page_size=1")).model;
    let google = client
        .discover_catalog(&gemini, Some("google-key"))
        .await
        .unwrap();
    let co = client
        .discover_catalog(&cohere, Some("cohere-key"))
        .await
        .unwrap();
    assert_eq!(google["models"].as_array().unwrap().len(), 2);
    assert_eq!(google["models"][1]["outputTokenLimit"], 500);
    assert!(google.get("nextPageToken").is_none());
    assert_eq!(co["models"][1]["endpoints"], json!(["chat"]));
    assert!(co.get("next_page_token").is_none());
    let native = client.catalog(&cohere).await.unwrap();
    assert_eq!(native["next_page_token"], "still-native");
    task.await.unwrap();
    let requests = requests.lock().unwrap();
    assert!(requests[1]
        .head
        .starts_with("GET /v1beta/models?pageSize=1&pageToken=next+one "));
    assert!(requests[1].head.contains("x-goog-api-key: google-key"));
    assert!(requests[3]
        .head
        .starts_with("GET /v1/models?page_size=1&page_token=next-two "));
    assert!(requests[3]
        .head
        .contains("authorization: Bearer cohere-key"));
    assert!(!requests[4].head.contains("cohere-key"));
}

#[tokio::test]
async fn discovery_does_not_follow_cross_origin_or_repeated_continuations() {
    let (base, requests, task) = server(vec![Plan::json(json!({
        "data":[{"id":"first"}],"next":"http://127.0.0.1:1/other-models"
    }))])
    .await;
    let model = spec("openai_compatible", format!("{base}/v1")).model;
    let client = ModelClient::new().unwrap();
    let error = client
        .discover_catalog(&model, Some("local-key"))
        .await
        .unwrap_err();
    assert_eq!(error.info().code, "invalid_catalog_pagination");
    assert!(!error.to_string().contains("local-key"));
    task.await.unwrap();
    assert_eq!(requests.lock().unwrap().len(), 1);

    let repeat = json!({"models":[{"name":"first"}],"next_page_token":"unchanged"});
    let (base, requests, task) = server(vec![Plan::json(repeat.clone()), Plan::json(repeat)]).await;
    let model = spec("cohere", format!("{base}/v2")).model;
    let error = client.discover_catalog(&model, None).await.unwrap_err();
    assert_eq!(error.info().code, "invalid_catalog_pagination");
    task.await.unwrap();
    assert_eq!(requests.lock().unwrap().len(), 2);
}
