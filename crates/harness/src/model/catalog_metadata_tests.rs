use super::*;

#[test]
fn openai_tables_keep_processing_context_and_cache_write_rates() {
    let doc="### Standard pricing data\n| Model | Short context input | Short context output | Short context cached input | Short context 30m write | Short context 12h write | Long context input | Long context output | Long context cached input | Long context 30m write | Long context 12h write |\n| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |\n| exact-model | $10 | $50 | $1 | $12.5 | $25 | $20 | $75 | $2 | $25 | $50 |\nShort context: ≤272K input tokens. Long context: >272K input tokens.\n| Model | Input | Output |\n| unrelated-model | $1 | $2 |";
    let data = openai_metadata(doc);
    assert_eq!(data.len(), 1);
    let prices = &data["exact-model"]["pricing_options"];
    assert_eq!(prices[0]["conditions"]["max_prompt_tokens"], 272000);
    assert_eq!(prices[1]["conditions"]["min_prompt_tokens"], 272001);
    assert_eq!(prices[0]["pricing"]["cache_write_12h_per_million"], 25.0);
    assert_eq!(prices[1]["pricing"]["input_per_million"], 20.0);
}

#[test]
fn native_limits_keep_input_capacity_separate_and_do_not_infer_prices() {
    let raw =
        json!({"models":[{"name":"models/example","inputTokenLimit":4096,"outputTokenLimit":512}]});
    let metadata = native_metadata(&raw, "https://example.test/models", Some("example.test"));
    let model = &metadata["models"]["models/example"];
    assert_eq!(model["input_token_limit"], 4096);
    assert_eq!(model["max_output_tokens"], 512);
    assert!(model.get("context_window").is_none());
    assert!(model.get("pricing").is_none());
    let raw = json!({"data":[{"id":"example","context_window":1048576,"max_output_tokens":393216,
        "pricing":{"prompt":"0.1","completion":"0.5"}}]});
    let metadata = native_metadata(&raw, "https://gateway.test/models", Some("gateway.test"));
    assert_eq!(metadata["models"]["example"]["context_window"], 1048576);
    assert!(metadata["models"]["example"].get("pricing").is_none());
}

#[test]
fn openrouter_prices_use_official_units_and_preserve_conditional_tariffs() {
    let raw = json!({"data":[{"id":"lab/example","context_length":123456,
        "top_provider":{"max_completion_tokens":8192},
        "pricing":{"prompt":"0.0000003","completion":"0.0000012","input_cache_read":"0.000000006"}},
        {"id":"lab/tiered","pricing":{"prompt":"0.000001","completion":"0.000005",
            "overrides":[{"min_prompt_tokens":272000,"prompt":"0.000002"}]}}]});
    let original = raw.clone();
    let metadata = native_metadata(
        &raw,
        "https://openrouter.ai/api/v1/models",
        Some("openrouter.ai"),
    );
    assert_eq!(raw, original);
    let model = &metadata["models"]["lab/example"];
    assert_eq!(model["max_output_tokens"], 8192);
    let price = &model["pricing"];
    assert_eq!(price["currency"], "USD");
    assert_eq!(price["input_per_million"], 0.3);
    assert_eq!(price["output_per_million"], 1.2);
    assert_eq!(price["cached_input_per_million"], 0.006);
    assert!(metadata["models"]["lab/tiered"].get("pricing").is_none());
    assert_eq!(
        metadata["models"]["lab/tiered"]["pricing_options"][1]["conditions"]["min_prompt_tokens"],
        272000
    );
}

#[test]
fn deepseek_table_spans_prices_and_explicit_aliases_are_source_bound() {
    let html = r#"<table><tr><td colspan="3">MODEL</td><td>model-current<sup>(1)</sup></td><td>model-other</td></tr>
<tr><td colspan="3">CONTEXT LENGTH</td><td colspan="2">1M</td></tr>
<tr><td colspan="3">MAX OUTPUT</td><td colspan="2">MAXIMUM: 384K</td></tr>
<tr><td rowspan="6">PRICING</td><td rowspan="2">1M INPUT TOKENS<br>(CACHE HIT)</td><td>OFF-PEAK</td><td>$0.003</td><td>$0.022</td></tr>
<tr><td>PEAK</td><td>$0.006</td><td>$0.044</td></tr>
<tr><td rowspan="2">1M INPUT TOKENS<br>(CACHE MISS)</td><td>OFF-PEAK</td><td>$0.15</td><td>$0.66</td></tr>
<tr><td>PEAK</td><td>$0.3</td><td>$1.32</td></tr>
<tr><td rowspan="2">1M OUTPUT TOKENS</td><td>OFF-PEAK</td><td>$0.6</td><td>$1.98</td></tr>
<tr><td>PEAK</td><td>$1.2</td><td>$3.96</td></tr></table>
<p>Peak hours use the published UTC schedule, excluding Chinese public holidays.</p>
<p>Use <code>model-current</code>. The legacy names <code>model-old</code> are billed at the current price.</p>"#;
    let values = deepseek_metadata(html);
    assert_eq!(values["model-current"], values["model-old"]);
    assert!(values["model-current"].get("pricing").is_none());
    assert!(values["model-current"].get("context_window").is_none());
    assert_eq!(
        values["model-current"]["pricing_options"][0]["pricing"]["input_per_million"],
        0.15
    );
    assert_eq!(
        values["model-other"]["pricing_options"][1]["pricing"]["output_per_million"],
        3.96
    );
    let mut result = json!({"models":{"model-current":{"context_window":1048576},"unlisted":{}}});
    merge_document(&mut result, values);
    assert_eq!(result["models"]["model-current"]["context_window"], 1048576);
    assert!(result["models"].get("model-old").is_none());
    assert!(result["models"]["unlisted"]
        .get("pricing_options")
        .is_none());
    assert!(deepseek_metadata("<html>Pricing unavailable</html>").is_empty());
}

#[test]
fn siliconflow_resolves_split_flight_records_with_explicit_currency_and_units() {
    let payload = concat!(
        "1:{\"modelName\":\"lab/exact-id\",\"contextLen\":262144,\"currency\":\"¥\",\"pricing\":\"$2\"}\n",
        "2:[\"$3\",\"$4\"]\n",
        "3:{\"price\":\"6.5\",\"specification\":\"prompt\",\"unitOfGood\":\"/ M Tokens\"}\n",
        "4:{\"price\":\"27\",\"specification\":\"completion\",\"unitOfGood\":\"/ M Tokens\"}\n");
    let cut = payload.find("contextLen").unwrap();
    let html = format!(
        "<script>self.__next_f.push({})</script><script>self.__next_f.push({})</script>",
        json!([1, &payload[..cut]]),
        json!([1, &payload[cut..]])
    );
    let data = siliconflow_metadata(&html);
    let model = &data["lab/exact-id"];
    assert_eq!(model["context_window"], 262144);
    assert_eq!(model["pricing"]["currency"], "CNY");
    assert_eq!(model["pricing"]["input_per_million"], 6.5);
    assert_eq!(model["pricing"]["output_per_million"], 27.0);
}

#[tokio::test]
async fn custom_catalog_never_fetches_public_metadata_for_a_different_origin() {
    let model = ModelConfig {
        base_url: "https://api.deepseek.com".into(),
        ..Default::default()
    };
    let url = reqwest::Url::parse("https://gateway.test/models?key=private-value").unwrap();
    let raw = json!({"data":[{"id":"deepseek-flash"}]});
    let metadata = enrich(&reqwest::Client::new(), &model, &url, &raw).await;
    assert!(metadata.get("pricing_document").is_none());
    assert!(!metadata.to_string().contains("private-value"));
    let gateway = ModelConfig {
        base_url: "https://gateway.test".into(),
        ..Default::default()
    };
    let router = reqwest::Url::parse("https://openrouter.ai/api/v1/models").unwrap();
    let raw = json!({"data":[{"id":"lab/model","pricing":{"prompt":"0.000001","completion":"0.000002"}}]});
    let metadata = enrich(&reqwest::Client::new(), &gateway, &router, &raw).await;
    assert!(metadata["models"]["lab/model"].get("pricing").is_none());
}

#[tokio::test]
#[ignore = "explicit public-document check; no key or model inference"]
async fn live_official_documents_parse_without_model_credentials() {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let sources = [
        ("https://api.deepseek.com", DEEPSEEK_CNY),
        ("https://api.openai.com", OPENAI_PRICING),
        ("https://api.anthropic.com", ANTHROPIC_PRICING),
        ("https://generativelanguage.googleapis.com", GEMINI_PRICING),
        ("https://dashscope.aliyuncs.com", ALIYUN_PRICING),
    ];
    for (endpoint, source) in sources {
        let body = public_document(&client, source).await.expect(source);
        let metadata = match source {
            DEEPSEEK_CNY => deepseek::deepseek_chinese_metadata(&body),
            OPENAI_PRICING => openai_metadata(&body),
            ANTHROPIC_PRICING => {
                let overview = public_document(&client, ANTHROPIC_MODELS)
                    .await
                    .expect(ANTHROPIC_MODELS);
                let prices = official::anthropic_metadata(&body);
                official::anthropic_model_ids(&overview)
                    .into_iter()
                    .filter_map(|(title, id)| prices.get(&title).cloned().map(|v| (id, v)))
                    .collect()
            }
            GEMINI_PRICING => official::gemini_metadata(&body),
            _ => official::aliyun_metadata(&body),
        };
        assert!(!metadata.is_empty(), "{source}");
        let ids: Vec<_> = metadata.keys().map(|id| json!({"id":id})).collect();
        let model = ModelConfig {
            base_url: endpoint.into(),
            ..Default::default()
        };
        let enriched = enrich(
            &client,
            &model,
            &reqwest::Url::parse(endpoint).unwrap(),
            &json!({"data":ids}),
        )
        .await;
        assert_eq!(
            enriched["models"].as_object().unwrap().len(),
            metadata.len()
        );
        assert!(
            enriched["models"]
                .as_object()
                .unwrap()
                .values()
                .all(|m| m.get("pricing").is_some() || m.get("pricing_options").is_some()),
            "{source}"
        );
        println!(
            "official tariffs {source}: {} exact model IDs",
            metadata.len()
        );
    }
}

#[test]
fn aliyun_native_directory_keeps_exact_ids_limits_and_unpriced_tariffs() {
    let raw = json!({"output":{"total":1,"models":[{
        "model":"qwen-exact-id","name":"Readable name",
        "model_info":{"context_window":131072,"max_input_tokens":130048,"max_output_tokens":16384},
        "prices":[{"range_name":"Default","prices":[
            {"type":"input_token","price":"2","price_unit":"每百万tokens"}]}]
    }]}});
    let model = ModelConfig {
        base_url: "https://dashscope-intl.aliyuncs.com/compatible-mode/v1".into(),
        ..Default::default()
    };
    let url = reqwest::Url::parse("https://dashscope-intl.aliyuncs.com/api/v1/models").unwrap();
    let metadata = from_native(&model, &url, &raw);
    let entry = &metadata["models"]["qwen-exact-id"];
    assert_eq!(entry["context_window"], 131072);
    assert_eq!(entry["input_token_limit"], 130048);
    assert_eq!(entry["max_output_tokens"], 16384);
    assert!(metadata["models"].get("Readable name").is_none());
    assert!(entry.get("pricing").is_none());
    assert!(entry["pricing_notes"][0]
        .as_str()
        .unwrap()
        .contains(url.as_str()));
}

#[tokio::test]
async fn public_sources_do_not_block_each_other_and_success_is_reused() {
    use std::sync::Arc;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
        sync::oneshot,
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (arrived_tx, arrived_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut slow, _) = listener.accept().await.unwrap();
        let mut request = [0u8; 1024];
        slow.read(&mut request).await.unwrap();
        arrived_tx.send(()).unwrap();
        let (mut fast, _) = listener.accept().await.unwrap();
        fast.read(&mut request).await.unwrap();
        fast.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nfast")
            .await
            .unwrap();
        release_rx.await.unwrap();
        slow.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nslow")
            .await
            .unwrap();
    });
    let client = reqwest::Client::new();
    let slow_cache = Arc::new(Mutex::new(None));
    let fast_cache = Mutex::new(None);
    let task = {
        let client = client.clone();
        let cache = slow_cache.clone();
        let url = format!("{base}/slow");
        tokio::spawn(async move { cached_document(&client, &cache, &url).await })
    };
    arrived_rx.await.unwrap();
    let fast = tokio::time::timeout(
        Duration::from_secs(2),
        cached_document(&client, &fast_cache, &format!("{base}/fast")),
    )
    .await
    .expect("second source is independent");
    assert_eq!(fast.as_deref(), Some("fast"));
    release_tx.send(()).unwrap();
    assert_eq!(task.await.unwrap().as_deref(), Some("slow"));
    server.await.unwrap();
    assert_eq!(
        cached_document(&client, &slow_cache, &format!("{base}/slow"))
            .await
            .as_deref(),
        Some("slow")
    );
    let retrieved_at = {
        let mut value = slow_cache.lock().await;
        let state = value.as_mut().unwrap();
        state.checked_at = Instant::now() - CACHE_LIFETIME;
        state.document.as_ref().unwrap().retrieved_at.clone()
    };
    assert_eq!(
        cached_document(&client, &slow_cache, &format!("{base}/slow"))
            .await
            .as_deref(),
        Some("slow")
    );
    let retained = slow_cache.lock().await;
    let state = retained.as_ref().unwrap();
    assert_eq!(state.document.as_ref().unwrap().retrieved_at, retrieved_at);
}

#[test]
fn native_capabilities_preserve_declared_route_values_and_unknowns() {
    let raw = json!({"data":[
        {"id":"route/exact", "capabilities":{
            "tool_use":false, "reasoning":true, "reasoning_disable":false,
            "reasoning_efforts":["minimal", "HIGH"], "input_modalities":[],
            "max_output_tokens":4096}},
        {"id":"route/none", "reasoning_efforts":[], "reasoning":false},
        {"id":"route/unknown", "name":"Reasoning Pro Ultra"},
        {"id":"route/invalid", "capabilities":{
            "tool_use":"true", "reasoning_efforts":["high", 2],
            "input_modalities":[""], "max_output_tokens":0}}
    ]});
    let original = raw.clone();
    let metadata = native_metadata(&raw, "https://gateway.test/models", Some("gateway.test"));
    let entries = &metadata["models"];
    assert_eq!(
        entries["route/exact"]["capabilities"],
        raw["data"][0]["capabilities"]
    );
    assert_eq!(
        entries["route/none"]["capabilities"],
        json!({"reasoning":false,"reasoning_efforts":[]})
    );
    assert!(entries["route/unknown"].get("capabilities").is_none());
    assert!(entries["route/invalid"].get("capabilities").is_none());
    assert!(entries.get("Reasoning Pro Ultra").is_none());
    assert_eq!(raw, original);
}

#[tokio::test]
async fn aliyun_fetches_cache_while_pricing_waits_and_keeps_prices_on_cache_failure() {
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
        sync::oneshot,
    };

    let pricing_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cache_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let pricing_url = format!("http://{}/pricing", pricing_listener.local_addr().unwrap());
    let cache_url = format!("http://{}/cache", cache_listener.local_addr().unwrap());
    let article = "<code>vendor/model-new</code><h2 id=\"pricing\">Pricing</h2><h4>China (Beijing)</h4><table><tr><th>Billing Item</th><th>Price (CNY)</th><th>Unit</th></tr><tr><td>Input</td><td>13</td><td>Per 1M tokens</td></tr><tr><td>Output</td><td>68</td><td>Per 1M tokens</td></tr></table>";
    let page = json!({"docDetailData":{"storeData":{"alias":"/model-studio/model-new", "data":{"title":"vendor/model-new", "content":article}}}});
    let body = format!("window.__ICE_PAGE_PROPS__={page};");
    let (arrived_tx, arrived_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut pricing, _) = pricing_listener.accept().await.unwrap();
        let mut request = [0u8; 1024];
        pricing.read(&mut request).await.unwrap();
        let (mut cache, _) = cache_listener.accept().await.unwrap();
        cache.read(&mut request).await.unwrap();
        cache
            .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        arrived_tx.send(()).unwrap();
        release_rx.await.unwrap();
        pricing
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
    });
    let task = tokio::spawn(async move {
        let client = reqwest::Client::new();
        let pricing_cache = Mutex::new(None);
        let cache_cache = Mutex::new(None);
        aliyun_catalogue(
            cached_document(&client, &pricing_cache, &pricing_url),
            cached_document(&client, &cache_cache, &cache_url),
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(2), arrived_rx)
        .await
        .expect("cache request must arrive before pricing is released")
        .unwrap();
    assert!(!task.is_finished());
    release_tx.send(()).unwrap();
    let (_, values) = task.await.unwrap().unwrap();
    server.await.unwrap();
    let pricing = &values["vendor/model-new"]["pricing"];
    assert_eq!(pricing["input_per_million"], 13.0);
    assert_eq!(pricing["output_per_million"], 68.0);
    assert!(pricing.get("cached_input_per_million").is_none());
}

#[test]
fn native_effort_metadata_reads_nested_provider_declarations() {
    let raw = json!({"data":[
        {"id":"deepseek-flash", "effort":{"supported_levels":["low","high","max"],"default_level":"high"}},
        {"id":"claude-opus-5-5", "capabilities":{
            "effort":{"supported":true,"low":{"supported":true},"medium":{"supported":true},
                "high":{"supported":true},"xhigh":{"supported":false},"max":{"supported":true}},
            "thinking":{"supported":true,"types":{"disabled":{"supported":false}}}}},
        {"id":"explicit", "capabilities":{"reasoning_efforts":[], "reasoning":false,
            "effort":{"supported":true,"high":{"supported":true}},"thinking":{"supported":true}}},
        {"id":"unavailable", "capabilities":{"effort":{"supported":false}}},
        {"id":"invalid", "effort":{"supported_levels":["high",3]}},
        {"id":"generic", "capabilities":{"effort":{"supported":true}}}
    ]});
    let original = raw.clone();
    let metadata = native_metadata(&raw, "https://provider.test/models", Some("provider.test"));
    let entries = &metadata["models"];
    assert_eq!(
        entries["deepseek-flash"]["capabilities"]["reasoning_efforts"],
        json!(["low", "high", "max"])
    );
    assert_eq!(
        entries["claude-opus-5-5"]["capabilities"],
        json!({
        "reasoning":true,"reasoning_disable":false,"reasoning_efforts":["low","medium","high","max"]})
    );
    assert_eq!(
        entries["explicit"]["capabilities"],
        json!({"reasoning":false,"reasoning_efforts":[]})
    );
    assert_eq!(
        entries["unavailable"]["capabilities"]["reasoning_efforts"],
        json!([])
    );
    assert!(entries["invalid"].get("capabilities").is_none());
    assert!(entries["generic"].get("capabilities").is_none());
    assert_eq!(raw, original);
    let model = ModelConfig {
        base_url: "https://provider.test/v1".into(),
        model: String::new(),
        ..Default::default()
    };
    let url = reqwest::Url::parse("https://provider.test/v1/models").unwrap();
    let metadata = from_native(&model, &url, &raw);
    assert_eq!(
        metadata["models"]["deepseek-flash"]["reasoning_control"]["default_effort"],
        "high"
    );
    assert_eq!(
        metadata["models"]["deepseek-flash"]["reasoning_control"]["effort_path"],
        json!(["reasoning_effort"])
    );
    assert!(model.reasoning_control.is_none());
}
