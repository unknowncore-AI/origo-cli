//! Official reference prices for model IDs and their configured endpoints.
use super::*;
use std::collections::BTreeSet;

fn model_name(id: &str) -> String {
    id.rsplit('/')
        .next()
        .unwrap_or(id)
        .trim()
        .to_ascii_lowercase()
}

fn source(id: &str) -> Option<&'static str> {
    let id = model_name(id);
    if id.starts_with("deepseek-") {
        Some(DEEPSEEK_CNY)
    } else if id.starts_with("claude-") {
        Some(ANTHROPIC_PRICING)
    } else if id.starts_with("gemini-") {
        Some(GEMINI_PRICING)
    } else if id.starts_with("qwen") || id.starts_with("qwq-") || id.starts_with("qvq-") {
        Some(ALIYUN_PRICING)
    } else if id.starts_with("kimi-") || id.starts_with("moonshot-") {
        Some(KIMI_PRICING)
    } else if id.starts_with("grok-") {
        Some(GROK_PRICING)
    } else if id.starts_with("minimax-") {
        Some(MINIMAX_PRICING)
    } else if id.starts_with("glm-") {
        Some(ZAI_PRICING)
    } else if id.starts_with("gpt-")
        || id.starts_with("chatgpt-")
        || id.starts_with("codex-")
        || id.starts_with("o1")
        || id.starts_with("o3")
        || id.starts_with("o4")
    {
        Some(OPENAI_PRICING)
    } else {
        None
    }
}

fn channel_source(model: &ModelConfig) -> Option<&'static str> {
    let url = reqwest::Url::parse(&model.base_url).ok()?;
    match url.host_str()? {
        "dashscope.aliyuncs.com" => Some(ALIYUN_PRICING),
        "api.siliconflow.cn" => Some(SILICONFLOW_PRICING),
        "openrouter.ai" => Some(OPENROUTER_CATALOG),
        _ => None,
    }
}

pub(in crate::model) async fn official_reference(
    client: &reqwest::Client,
    model: &ModelConfig,
    ids: &[String],
) -> Value {
    let sources: BTreeSet<_> = ids.iter().filter_map(|id| source(id)).collect();
    let mut pending = tokio::task::JoinSet::new();
    for source in sources {
        let client = client.clone();
        pending.spawn(async move { (source, catalogue(&client, source).await) });
    }
    let mut catalogues = BTreeMap::new();
    while let Some(result) = pending.join_next().await {
        if let Ok((source, items)) = result {
            catalogues.insert(source, items);
        }
    }
    let mut models = Map::new();
    for id in ids {
        if let Some(value) = source(id)
            .and_then(|source| catalogues.get(source))
            .and_then(|items| items.get(&model_name(id)))
        {
            models.insert(id.clone(), value.clone());
        }
    }
    if ids.iter().any(|id| !models.contains_key(id)) {
        if let Some(source) = channel_source(model) {
            let prices = source_catalogue(client, source).await;
            fill_channel_prices(&mut models, ids, &prices);
        }
    }
    for id in ids {
        models.entry(id.clone()).or_insert(json!({}));
    }
    let mut result = json!({"models": models});
    profiles::enrich(model, &mut result);
    if let Some(models) = result["models"].as_object_mut() {
        models.retain(|_, value| value.as_object().is_some_and(|entry| !entry.is_empty()));
    }
    result
}

fn fill_channel_prices(models: &mut Map<String, Value>, ids: &[String], prices: &Map<String, Value>) {
    for id in ids {
        if models.contains_key(id) {
            continue;
        }
        if let Some(price) = prices.get(id.trim()) {
            models.insert(id.clone(), price.clone());
        }
    }
}

async fn catalogue(client: &reqwest::Client, source: &'static str) -> Map<String, Value> {
    source_catalogue(client, source)
        .await
        .into_iter()
        .map(|(id, value)| (model_name(&id), value))
        .collect()
}

async fn source_catalogue(client: &reqwest::Client, source: &'static str) -> Map<String, Value> {
    with_published_prices(
        retrieved_catalogue(client, source).await,
        published_catalogue(source),
    )
}

async fn retrieved_catalogue(client: &reqwest::Client, source: &'static str) -> Map<String, Value> {
    let mut prices = fetched_catalogue(client, source).await;
    let mut retrieved_at = document_retrieved_at(source).await;
    let related = match source {
        DEEPSEEK_CNY => Some(DEEPSEEK_MODELS),
        ANTHROPIC_PRICING => Some(ANTHROPIC_MODELS),
        ALIYUN_PRICING => Some(ALIYUN_CACHE),
        _ => None,
    };
    if let Some(related) = related {
        if let Some(at) = document_retrieved_at(related).await {
            retrieved_at = Some(retrieved_at.map_or(at.clone(), |current| current.min(at)));
        }
    }
    if let Some(retrieved_at) = retrieved_at {
        for metadata in prices.values_mut() {
            metadata["retrieved_at"] = json!(retrieved_at);
        }
    }
    prices
}

fn published_catalogue(source: &str) -> Map<String, Value> {
    static PUBLISHED: OnceLock<Value> = OnceLock::new();
    PUBLISHED.get_or_init(|| {
        serde_json::from_str(include_str!("catalog_reference_prices.json"))
            .expect("bundled reference prices must be valid JSON")
    })["sources"][source]
        .as_object()
        .cloned()
        .unwrap_or_default()
}

fn with_published_prices(
    prices: Map<String, Value>,
    mut published: Map<String, Value>,
) -> Map<String, Value> {
    published.extend(prices);
    published
}

async fn fetched_catalogue(client: &reqwest::Client, source: &'static str) -> Map<String, Value> {
    if source == ALIYUN_PRICING {
        return aliyun_catalogue(
            public_document(client, ALIYUN_PRICING),
            public_document(client, ALIYUN_CACHE),
        )
        .await
        .map(|(_, values)| values)
        .unwrap_or_default();
    }
    let (body, model_names) = if source == DEEPSEEK_CNY {
        tokio::join!(
            public_document(client, source),
            public_document(client, DEEPSEEK_MODELS)
        )
    } else {
        (public_document(client, source).await, None)
    };
    let Some(body) = body else {
        return Map::new();
    };
    let values = match source {
        DEEPSEEK_CNY => {
            let mut values = deepseek::deepseek_chinese_metadata(&body);
            if let Some(model_names) = model_names {
                deepseek::apply_model_names(&model_names, &mut values);
            }
            // Reference estimates use the published standard price. Time-of-day
            // promotions and a channel's own discounts do not change this basis.
            for value in values.values_mut() {
                if let Some(standard) = value["pricing_options"].as_array().and_then(|options| {
                    options.iter().find(|v| v["conditions"]["period"] == "peak")
                }) {
                    *value = json!({"pricing": standard["pricing"]});
                }
            }
            values
        }
        OPENAI_PRICING => openai_metadata(&body),
        ANTHROPIC_PRICING => {
            let titles = official::anthropic_metadata(&body);
            let overview = public_document(client, ANTHROPIC_MODELS)
                .await
                .unwrap_or_default();
            let mut prices: Map<_, _> = official::anthropic_model_ids(&overview)
                .into_iter()
                .filter_map(|(title, id)| titles.get(&title).cloned().map(|v| (id, v)))
                .collect();
            // The latest-model table omits earlier models still in the tariff.
            // Match their published names for pricing without adding API models.
            for (title, value) in titles {
                let key = title.to_ascii_lowercase().replace([' ', '.'], "-");
                prices.entry(key).or_insert(value);
            }
            prices
        }
        GEMINI_PRICING => official::gemini_metadata(&body),
        KIMI_PRICING => kimi::kimi_metadata(&body),
        GROK_PRICING | ZAI_PRICING | MINIMAX_PRICING => markdown_prices(&body, source),
        SILICONFLOW_PRICING => siliconflow_metadata(&body),
        OPENROUTER_CATALOG => serde_json::from_str::<Value>(&body)
            .ok()
            .map(|raw| native_metadata(&raw, source, Some("openrouter.ai")))
            .and_then(|value| value.get("models").and_then(Value::as_object).cloned())
            .unwrap_or_default(),
        _ => Map::new(),
    };
    values
}

fn dollars(cell: &str) -> Option<f64> {
    if cell.trim().eq_ignore_ascii_case("free") {
        return Some(0.0);
    }
    // A struck-through rate is followed by the currently published price.
    let value = cell.rsplit('$').next()?.trim_start();
    let end = value
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(value.len());
    value[..end]
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v >= 0.0)
}

fn prompt_bounds(text: &str) -> Map<String, Value> {
    let mut conditions = Map::new();
    for (marker, key, adjustment) in [
        ("≤", "max_prompt_tokens", 0_i64),
        ("< ", "max_prompt_tokens", -1),
        ("≥", "min_prompt_tokens", 0),
        ("> ", "min_prompt_tokens", 1),
    ] {
        let Some((_, tail)) = text.split_once(marker) else {
            continue;
        };
        let token: String = tail
            .trim_start()
            .chars()
            .take_while(|c| c.is_ascii_digit() || matches!(c, '.' | 'k' | 'K' | 'm' | 'M'))
            .collect();
        let (digits, scale) = match token.chars().last() {
            Some('k' | 'K') => (&token[..token.len() - 1], 1000.0),
            Some('m' | 'M') => (&token[..token.len() - 1], 1000000.0),
            _ => (token.as_str(), 1.0),
        };
        if let Ok(value) = digits.parse::<f64>() {
            conditions.insert(
                key.into(),
                json!(((value * scale) as i64 + adjustment).max(0)),
            );
        }
    }
    conditions
}

fn markdown_prices(body: &str, source: &str) -> Map<String, Value> {
    let mut result = Map::new();
    let mut header: Vec<String> = Vec::new();
    let mut tier = "standard";
    let rev = version(body.as_bytes());
    for line in body.lines() {
        let line = line.trim().trim_start_matches('>').trim();
        if line.starts_with("[tab]") {
            tier = if line.contains("Priority") {
                "priority"
            } else {
                "standard"
            };
        }
        if line.starts_with('#') {
            header.clear();
            tier = "standard";
        }
        let Some(row) = line.strip_prefix('|').and_then(|s| s.strip_suffix('|')) else {
            continue;
        };
        let cells: Vec<_> = row.split('|').map(|s| s.trim().replace("**", "")).collect();
        if cells.first().is_some_and(|v| v == "Model") {
            header = cells;
            continue;
        }
        if cells.len() != header.len()
            || cells
                .first()
                .is_none_or(|s| s.starts_with(':') || s.starts_with('-'))
        {
            continue;
        }
        let column = |needle: &str| {
            header
                .iter()
                .position(|s| s.to_ascii_lowercase().starts_with(needle))
        };
        let Some(input) = column("input").and_then(|i| dollars(&cells[i])) else {
            continue;
        };
        let Some(output) = column("output").and_then(|i| dollars(&cells[i])) else {
            continue;
        };
        let cache = header
            .iter()
            .position(|s| {
                let s = s.to_ascii_lowercase();
                s.starts_with("cached input") && !s.contains("storage")
                    || s.contains("caching read")
            })
            .and_then(|i| dollars(&cells[i]));
        let Some(id) = cells[0].split_whitespace().next() else {
            continue;
        };
        let mut conditions = prompt_bounds(&cells[0]);
        conditions.insert("service_tier".into(), json!(tier));
        let pricing = json!({"currency":"USD","source":source,"version":rev,
            "input_per_million":input,"output_per_million":output,"cached_input_per_million":cache});
        let item = result
            .entry(id.to_owned())
            .or_insert_with(|| json!({"pricing_options":[]}));
        item["pricing_options"]
            .as_array_mut()
            .unwrap()
            .push(json!({"label":tier,"pricing":pricing,"conditions":conditions}));
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "refreshes bundled public reference prices at AROS_REFERENCE_CATALOGUE_OUTPUT; no model calls"]
    async fn refresh_bundled_official_reference_prices() {
        let path = std::env::var("AROS_REFERENCE_CATALOGUE_OUTPUT")
            .expect("set an explicit output path for the generated price catalogue");
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let mut tasks = tokio::task::JoinSet::new();
        for source in [
            DEEPSEEK_CNY,
            OPENAI_PRICING,
            ANTHROPIC_PRICING,
            GEMINI_PRICING,
            ALIYUN_PRICING,
            KIMI_PRICING,
            GROK_PRICING,
            MINIMAX_PRICING,
            ZAI_PRICING,
            SILICONFLOW_PRICING,
            OPENROUTER_CATALOG,
        ] {
            let client = client.clone();
            tasks.spawn(async move { (source, retrieved_catalogue(&client, source).await) });
        }
        let mut sources = Map::new();
        while let Some(result) = tasks.join_next().await {
            let (source, mut prices) = result.unwrap();
            assert!(!prices.is_empty(), "No public tariffs parsed from {source}");
            for metadata in prices.values_mut().filter_map(Value::as_object_mut) {
                metadata.retain(|key, _| {
                    matches!(
                        key.as_str(),
                        "pricing"
                            | "pricing_options"
                            | "pricing_notes"
                            | "source"
                            | "version"
                            | "retrieved_at"
                    )
                });
            }
            println!("{source}: {} model entries", prices.len());
            sources.insert(source.into(), json!(prices));
        }
        let snapshot = json!({"captured_at":crate::store::now(),"sources":sources});
        std::fs::write(path, serde_json::to_vec_pretty(&snapshot).unwrap()).unwrap();
    }

    #[test]
    fn published_reference_survives_source_failure_and_yields_to_new_prices() {
        let old = json!({"retrieved_at":"2026-11-26T00:00:00Z","pricing":{"source":OPENAI_PRICING,"version":"old","currency":"USD","input_per_million":2,"output_per_million":10}});
        let new = json!({"retrieved_at":"2026-11-27T00:00:00Z","pricing":{"source":OPENAI_PRICING,"version":"new","currency":"USD","input_per_million":1,"output_per_million":5}});
        let published = Map::from_iter([
            ("known".into(), old.clone()),
            ("retained".into(), old.clone()),
        ]);
        let unavailable = with_published_prices(Map::new(), published.clone());
        assert_eq!(unavailable, published);
        assert!(!unavailable.contains_key("unknown"));
        let available =
            with_published_prices(Map::from_iter([("known".into(), new.clone())]), published);
        assert_eq!(available["known"], new);
        assert_eq!(available["retained"], old);
        let source: aros_protocol::ModelCatalogEntryMetadata =
            serde_json::from_value(available["known"].clone()).unwrap();
        assert_eq!(source.retrieved_at.as_deref(), Some("2026-11-27T00:00:00Z"));
    }

    #[tokio::test]
    async fn unavailable_public_sources_keep_prices_and_reasoning_for_only_requested_models() {
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let mut destinations = Vec::new();
            for _ in 0..3 {
                let (mut socket, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
                    .await.unwrap().unwrap();
                let mut request = [0_u8; 1024];
                let count = socket.read(&mut request).await.unwrap();
                destinations.push(String::from_utf8_lossy(&request[..count])
                    .lines().next().unwrap().to_owned());
                socket.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 9\r\nConnection: close\r\n\r\nForbidden")
                    .await.unwrap();
            }
            destinations.sort();
            assert_eq!(destinations, [
                "CONNECT api-docs.deepseek.com:443 HTTP/1.1",
                "CONNECT api-docs.deepseek.com:443 HTTP/1.1",
                "CONNECT developers.openai.com:443 HTTP/1.1",
            ]);
        });
        let mut client = crate::model::ModelClient::new().unwrap();
        client.client = reqwest::Client::builder()
            .no_proxy()
            .proxy(reqwest::Proxy::all(proxy).unwrap())
            .build()
            .unwrap();
        let model = ModelConfig {
            provider: "openai_compatible".into(),
            base_url: "https://gateway.example/v1".into(),
            ..Default::default()
        };
        let ids = ["openai/gpt-6.2-sol", "gpt-6-astra", "deepseek-flash", "gpt-unknown", "lab/unknown"]
            .map(String::from);
        let prices = client.public_metadata(&model, &ids).await.unwrap();
        server.await.unwrap();
        let mut checked_at = Vec::new();
        for source in [OPENAI_PRICING, DEEPSEEK_CNY, DEEPSEEK_MODELS] {
            checked_at.push((source, DOCUMENTS.get().unwrap()[source]
                .lock().await.as_ref().unwrap().checked_at));
        }
        assert_eq!(client.public_metadata(&model, &ids).await.unwrap(), prices);
        for (source, checked_at) in checked_at {
            let cache = DOCUMENTS.get().unwrap()[source].lock().await;
            let cache = cache.as_ref().unwrap();
            assert_eq!(cache.checked_at, checked_at);
            assert!(cache.document.is_none());
        }
        let models = prices["models"].as_object().unwrap();
        assert_eq!(models.len(), 3);
        for (id, source) in ids.iter().zip([OPENAI_PRICING, OPENAI_PRICING, DEEPSEEK_CNY]) {
            let bundled = &published_catalogue(source)[&model_name(id)];
            for field in ["pricing", "pricing_options", "retrieved_at"] {
                assert_eq!(models[id][field], bundled[field]);
            }
            assert_eq!(models[id]["reasoning_control"]["basis"], "reference");
            assert!(models[id]["reasoning_control"]["efforts"].is_array());
            assert!(models[id]["reasoning_control"].get("default_effort").is_none());
            assert!(models[id].get("capabilities").is_none());
            assert!(bundled["retrieved_at"]
                .as_str()
                .is_some_and(|at| !at.is_empty()));
        }
        assert!(!models.contains_key("gpt-unknown"));
        assert!(!models.contains_key("lab/unknown"));
        for source in [OPENAI_PRICING, OPENROUTER_CATALOG, SILICONFLOW_PRICING] {
            assert!(published_catalogue(source).values().all(|metadata| metadata
                .as_object()
                .unwrap()
                .keys()
                .all(|key| matches!(
                    key.as_str(),
                    "pricing"
                        | "pricing_options"
                        | "pricing_notes"
                        | "source"
                        | "version"
                        | "retrieved_at"
                ))));
        }
    }

    #[test]
    fn channel_prices_fill_exact_missing_ids_without_replacing_owner_prices() {
        let model = |url: &str| ModelConfig {
            base_url: url.into(),
            ..Default::default()
        };
        assert_eq!(
            channel_source(&model("https://dashscope.aliyuncs.com/compatible-mode/v1")),
            Some(ALIYUN_PRICING)
        );
        assert_eq!(
            channel_source(&model("https://dashscope-intl.aliyuncs.com/compatible-mode/v1")),
            None
        );
        assert_eq!(channel_source(&model("https://gateway.test/v1")), None);
        let owner = json!({"pricing":{"source":"owner","input_per_million":1}});
        let channel = json!({"pricing":{"source":"channel","input_per_million":2}});
        let mut models = Map::from_iter([("vendor/model".into(), owner.clone())]);
        let prices = Map::from_iter([
            ("vendor/model".into(), channel.clone()),
            ("vendor/model-prime".into(), channel.clone()),
        ]);
        let ids = ["vendor/model", "vendor/model-prime", "model-prime", "vendor/model-unknown"]
            .map(String::from);
        fill_channel_prices(&mut models, &ids, &prices);
        assert_eq!(models.len(), 2);
        assert_eq!(models["vendor/model"], owner);
        assert_eq!(models["vendor/model-prime"], channel);
    }

    #[tokio::test]
    #[ignore = "public official tariff documents; no credentials or model calls"]
    async fn live_aliyun_reference_prices_include_independent_channel_models() {
        let client = reqwest::Client::new();
        let model = ModelConfig {
            provider: "openai_compatible".into(),
            base_url: "https://dashscope.aliyuncs.com/compatible-mode/v1".into(),
            ..Default::default()
        };
        let ids = ["kimi-k3.1-pro-prime", "glm-5.3-prime"].map(String::from);
        let prices = official_reference(&client, &model, &ids).await;
        let options = &prices["models"][&ids[0]]["pricing_options"];
        assert_eq!(options.as_array().map(Vec::len), Some(1));
        assert_eq!(options[0]["pricing"]["currency"], "CNY");
        assert_eq!(options[0]["pricing"]["input_per_million"], 26.0);
        assert_eq!(options[0]["pricing"]["cached_input_per_million"], 1.3);
        assert_eq!(options[0]["pricing"]["output_per_million"], 136.0);
        assert_eq!(options[0]["conditions"], json!({"service_tier":"standard"}));
        assert!(prices["models"].get(&ids[1]).is_some());
    }

    #[test]
    fn owners_are_independent_of_channel_names_and_transport() {
        assert_eq!(source("kimi/kimi-k3.1-pro"), Some(KIMI_PRICING));
        assert_eq!(
            source("DeepSeek/DeepSeek-V4.1-Flash-1017"),
            Some(DEEPSEEK_CNY)
        );
        assert_eq!(source("anthropic/claude-opus-5-5"), Some(ANTHROPIC_PRICING));
        assert_eq!(model_name("models/gemini-3.8-flash"), "gemini-3.8-flash");
    }
    #[test]
    fn markdown_tariffs_keep_prompt_boundaries_current_prices_and_cache() {
        let page = "| Model | Input | Cached Input | Output |\n|---|---|---|---|\n| grok-current (< 200k prompt tokens) | $2 | $0.5 | $6 |\n| grok-current (≥ 200k prompt tokens) | $4 | $1 | $12 |";
        let prices = markdown_prices(page, GROK_PRICING);
        let options = &prices["grok-current"]["pricing_options"];
        assert_eq!(options[0]["conditions"]["max_prompt_tokens"], 199999);
        assert_eq!(options[1]["conditions"]["min_prompt_tokens"], 200000);
        assert_eq!(options[1]["pricing"]["cached_input_per_million"], 1.0);
        assert_eq!(dollars("~~\\$0.60~~ \\$0.30"), Some(0.30));
    }
}
