//! Source-backed directory metadata. Native provider pages remain untouched.
//! Public pricing documents use a separate, unauthenticated HTTP request.

use std::{
    collections::BTreeMap,
    future::Future,
    sync::OnceLock,
    time::{Duration, Instant},
};

use aros_protocol::ModelConfig;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;

#[path = "catalog_metadata_deepseek.rs"]
mod deepseek;
const DEEPSEEK_CNY: &str = "https://api-docs.deepseek.com/zh-cn/quick_start/pricing/";
const DEEPSEEK_PRICING: &str = "https://api-docs.deepseek.com/quick_start/pricing/";
const DEEPSEEK_MODELS: &str = "https://api-docs.deepseek.com/api/list-models/";
const SILICONFLOW_PRICING: &str = "https://www.siliconflow.cn/pricing";
const OPENROUTER_CATALOG: &str = "https://openrouter.ai/api/v1/models";
const OPENAI_PRICING: &str = "https://developers.openai.com/api/docs/pricing.md";
#[path = "catalog_metadata_official.rs"]
mod official;
#[path = "catalog_metadata_reference.rs"]
mod reference;
pub(super) use reference::official_reference;
#[path = "catalog_metadata_kimi.rs"]
mod kimi;
#[path = "catalog_reasoning.rs"]
mod profiles;
#[path = "catalog_metadata_reasoning.rs"]
mod reasoning;
const ANTHROPIC_PRICING: &str = "https://platform.claude.com/docs/en/about-claude/pricing.md";
const ANTHROPIC_MODELS: &str = "https://platform.claude.com/docs/en/models/overview.md";
const GEMINI_PRICING: &str = "https://aistudio.google.com/docs/pricing";
const ALIYUN_PRICING: &str = "https://help.aliyun.com/zh/model-studio/model-pricing";
const ALIYUN_CACHE: &str = "https://help.aliyun.com/zh/model-studio/context-cache";
const KIMI_PRICING: &str = "https://platform.kimi.ai/docs/pricing/chat";
const GROK_PRICING: &str = "https://docs.x.ai/developers/models.md";
const MINIMAX_PRICING: &str = "https://platform.minimax.io/docs/pricing/overview.md";
const ZAI_PRICING: &str = "https://docs.z.ai/guides/overview/pricing.md";
const DOCUMENT_LIMIT: usize = 2 * 1024 * 1024;
const CACHE_LIFETIME: Duration = Duration::from_secs(300);

struct RetrievedDocument {
    body: String,
    retrieved_at: String,
}

struct DocumentState {
    checked_at: Instant,
    document: Option<RetrievedDocument>,
}

type CachedDocument = Option<DocumentState>;
type DocumentCache = BTreeMap<&'static str, Mutex<CachedDocument>>;
static DOCUMENTS: OnceLock<DocumentCache> = OnceLock::new();

/// Immediate metadata from the already-fetched provider directory. It never
/// requests pricing pages or reads account credentials.
pub(super) fn from_native(model: &ModelConfig, catalog_url: &reqwest::Url, raw: &Value) -> Value {
    let source = public_url(catalog_url);
    let endpoint = reqwest::Url::parse(&model.base_url).ok();
    let endpoint_host = endpoint.as_ref().and_then(|url| url.host_str());
    let pricing_origin = catalog_url
        .host_str()
        .filter(|host| Some(*host) == endpoint_host);
    let mut result = native_metadata(raw, &source, pricing_origin);
    for item in native_items(raw) {
        let Some(id) = model_id(item) else {
            continue;
        };
        let entry = &mut result["models"][id];
        if let Some(control) =
            reasoning::control(model, item, &entry["capabilities"], &source, pricing_origin)
        {
            entry["reasoning_control"] = control;
        }
    }
    profiles::enrich(model, &mut result);
    result
}

/// Returns metadata for exactly the model IDs in the supplied native directory.
/// Optional document errors never turn successful model discovery into failure.
#[cfg(test)]
pub(super) async fn enrich(
    client: &reqwest::Client,
    model: &ModelConfig,
    catalog_url: &reqwest::Url,
    raw: &Value,
) -> Value {
    let mut result = from_native(model, catalog_url, raw);
    let endpoint = reqwest::Url::parse(&model.base_url).ok();
    let document = match (
        endpoint.as_ref().and_then(|u| u.host_str()),
        catalog_url.host_str(),
    ) {
        (Some("api.deepseek.com"), Some("api.deepseek.com")) => Some(DEEPSEEK_CNY),
        (Some("api.siliconflow.cn"), Some("api.siliconflow.cn")) => Some(SILICONFLOW_PRICING),
        (Some("openrouter.ai"), Some("openrouter.ai")) => Some(OPENROUTER_CATALOG),
        (Some("api.openai.com"), Some("api.openai.com")) => Some(OPENAI_PRICING),
        (Some("api.anthropic.com"), Some("api.anthropic.com")) => Some(ANTHROPIC_PRICING),
        (Some("generativelanguage.googleapis.com"), Some("generativelanguage.googleapis.com")) => {
            Some(GEMINI_PRICING)
        }
        // This published tariff is for China (Beijing), not international routes.
        (Some("dashscope.aliyuncs.com"), Some("dashscope.aliyuncs.com")) => Some(ALIYUN_PRICING),
        _ => None,
    };
    if let Some(url) = document {
        let loaded = if url == ALIYUN_PRICING {
            aliyun_catalogue(
                public_document(client, ALIYUN_PRICING),
                public_document(client, ALIYUN_CACHE),
            )
            .await
        } else if let Some(body) = public_document(client, url).await {
            let metadata = if url == DEEPSEEK_CNY {
                deepseek::deepseek_chinese_metadata(&body)
            } else if url == DEEPSEEK_PRICING {
                deepseek_metadata(&body)
            } else if url == SILICONFLOW_PRICING {
                siliconflow_metadata(&body)
            } else if url == OPENAI_PRICING {
                openai_metadata(&body)
            } else if url == ANTHROPIC_PRICING {
                let titles = official::anthropic_metadata(&body);
                let mut ids = public_document(client, ANTHROPIC_MODELS)
                    .await
                    .map(|text| official::anthropic_model_ids(&text))
                    .unwrap_or_default();
                for item in native_items(raw) {
                    if let Some((title, id)) = item
                        .get("display_name")
                        .and_then(Value::as_str)
                        .zip(model_id(item))
                    {
                        ids.insert(title.into(), id.into());
                    }
                }
                ids.into_iter()
                    .filter_map(|(title, id)| titles.get(&title).cloned().map(|value| (id, value)))
                    .collect()
            } else if url == GEMINI_PRICING {
                official::gemini_metadata(&body)
            } else {
                serde_json::from_str::<Value>(&body)
                    .ok()
                    .map(|raw| native_metadata(&raw, url, Some("openrouter.ai")))
                    .and_then(|value| value.get("models").and_then(Value::as_object).cloned())
                    .unwrap_or_default()
            };
            Some((body, metadata))
        } else {
            None
        };
        if let Some((body, metadata)) = loaded {
            merge_document(&mut result, metadata);
            result["pricing_document"] =
                json!({"source": url, "status": "read", "version": version(body.as_bytes())});
        } else {
            result["pricing_document"] = json!({"source": url, "status": "unavailable"});
        }
    }
    result
}

async fn aliyun_catalogue(
    pricing: impl Future<Output = Option<String>>,
    cache: impl Future<Output = Option<String>>,
) -> Option<(String, Map<String, Value>)> {
    let (body, cache) = tokio::join!(pricing, cache);
    let body = body?;
    let mut values = official::aliyun_metadata(&body);
    if let Some(cache) = cache {
        official::aliyun_apply_cache(&cache, &mut values);
    }
    Some((body, values))
}

fn public_url(url: &reqwest::Url) -> String {
    let mut public = url.clone();
    public.set_query(None);
    public.set_fragment(None);
    public.to_string()
}

async fn public_document(client: &reqwest::Client, url: &'static str) -> Option<String> {
    let documents = DOCUMENTS.get_or_init(|| {
        BTreeMap::from([
            (DEEPSEEK_PRICING, Mutex::new(None)),
            (DEEPSEEK_CNY, Mutex::new(None)),
            (DEEPSEEK_MODELS, Mutex::new(None)),
            (SILICONFLOW_PRICING, Mutex::new(None)),
            (OPENROUTER_CATALOG, Mutex::new(None)),
            (OPENAI_PRICING, Mutex::new(None)),
            (ANTHROPIC_PRICING, Mutex::new(None)),
            (ANTHROPIC_MODELS, Mutex::new(None)),
            (GEMINI_PRICING, Mutex::new(None)),
            (ALIYUN_PRICING, Mutex::new(None)),
            (ALIYUN_CACHE, Mutex::new(None)),
            (KIMI_PRICING, Mutex::new(None)),
            (GROK_PRICING, Mutex::new(None)),
            (MINIMAX_PRICING, Mutex::new(None)),
            (ZAI_PRICING, Mutex::new(None)),
        ])
    });
    cached_document(client, documents.get(url)?, url).await
}

async fn cached_document(
    client: &reqwest::Client,
    cache: &Mutex<CachedDocument>,
    url: &str,
) -> Option<String> {
    // Requests for one source share its in-flight fetch; independent sources
    // have independent locks and successful document lifetimes.
    let mut document = cache.lock().await;
    if let Some(state) = &*document {
        if state.checked_at.elapsed() < CACHE_LIFETIME {
            return state.document.as_ref().map(|value| value.body.clone());
        }
    }
    let body = fetch_document(client, url).await;
    let retrieved = body
        .map(|body| RetrievedDocument {
            body,
            retrieved_at: crate::store::now(),
        })
        .or_else(|| document.take().and_then(|state| state.document));
    let body = retrieved.as_ref().map(|value| value.body.clone());
    *document = Some(DocumentState {
        checked_at: Instant::now(),
        document: retrieved,
    });
    body
}

async fn document_retrieved_at(source: &'static str) -> Option<String> {
    DOCUMENTS
        .get()?
        .get(source)?
        .lock()
        .await
        .as_ref()?
        .document
        .as_ref()
        .map(|document| document.retrieved_at.clone())
}

async fn fetch_document(client: &reqwest::Client, url: &str) -> Option<String> {
    let mut response = client
        .get(url)
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .ok()?;
    if !response.status().is_success()
        || response
            .content_length()
            .is_some_and(|n| n > DOCUMENT_LIMIT as u64)
    {
        return None;
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if bytes.len().checked_add(chunk.len())? > DOCUMENT_LIMIT {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    String::from_utf8(bytes).ok()
}

fn version(bytes: &[u8]) -> String {
    format!("sha256:{:x}", Sha256::digest(bytes))
}

fn number(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str()?.parse().ok())
        .filter(|n| n.is_finite() && *n >= 0.0)
}

fn integer(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_str()?.parse().ok())
        .filter(|n| *n > 0)
}

fn first_integer(item: &Value, fields: &[&str]) -> Option<u64> {
    fields
        .iter()
        .find_map(|field| item.pointer(field).and_then(integer))
}

fn native_items(raw: &Value) -> &[Value] {
    ["/data", "/models", "/modelSummaries", "/output/models"]
        .iter()
        .find_map(|key| raw.pointer(key).and_then(Value::as_array))
        .map(Vec::as_slice)
        .unwrap_or_default()
}

fn model_id(item: &Value) -> Option<&str> {
    ["id", "model", "modelId", "name"]
        .iter()
        .find_map(|key| item.get(key).and_then(Value::as_str))
}

/// Keep explicit route declarations. Names and a generic "reasoning supported"
/// flag do not identify native effort values or how the request controls them.
fn declared_capabilities(item: &Value, host: Option<&str>) -> Option<Value> {
    let explicit = item.get("capabilities");
    let field = |name: &str| {
        explicit
            .and_then(|v| v.get(name))
            .or_else(|| item.get(name))
    };
    let mut result = Map::new();
    for name in ["tool_use", "reasoning", "reasoning_disable"] {
        if let Some(value) = field(name).and_then(Value::as_bool) {
            result.insert(name.into(), json!(value));
        }
    }
    for name in ["input_modalities", "reasoning_efforts"] {
        if let Some(values) = field(name).and_then(Value::as_array) {
            if values
                .iter()
                .all(|v| v.as_str().is_some_and(|s| !s.trim().is_empty()))
            {
                result.insert(name.into(), json!(values));
            }
        }
    }
    // DeepSeek's directory declares native levels under effort.supported_levels;
    // Anthropic declares each level and thinking mode as a supported capability.
    // Keep a caller's explicit flat declaration when both forms are present.
    if !result.contains_key("reasoning_efforts") {
        if let Some(values) = item
            .pointer("/effort/supported_levels")
            .and_then(Value::as_array)
        {
            if values
                .iter()
                .all(|v| v.as_str().is_some_and(|s| !s.trim().is_empty()))
            {
                result.insert("reasoning_efforts".into(), json!(values));
            }
        } else if let Some(effort) = item.pointer("/capabilities/effort") {
            if effort.get("supported").and_then(Value::as_bool) == Some(false) {
                result.insert("reasoning_efforts".into(), json!([]));
            } else if let Some(fields) = effort.as_object() {
                let levels: Vec<_> = ["low", "medium", "high", "xhigh", "max"]
                    .into_iter()
                    .filter(|level| {
                        fields
                            .get(*level)
                            .and_then(|v| v.get("supported"))
                            .and_then(Value::as_bool)
                            == Some(true)
                    })
                    .collect();
                if !levels.is_empty() {
                    result.insert("reasoning_efforts".into(), json!(levels));
                }
            }
        }
    }
    if let Some(options) = item.get("reasoning").and_then(Value::as_object) {
        result.entry("reasoning").or_insert(json!(true));
        if let Some(mandatory) = options.get("mandatory").and_then(Value::as_bool) {
            result
                .entry("reasoning_disable")
                .or_insert(json!(!mandatory));
        }
        if !result.contains_key("reasoning_efforts") {
            if let Some(levels) = reasoning::declared_levels(item, host) {
                result.insert("reasoning_efforts".into(), json!(levels));
            }
        }
    }
    for (name, path) in [
        ("reasoning", "/capabilities/thinking/supported"),
        (
            "reasoning_disable",
            "/capabilities/thinking/types/disabled/supported",
        ),
    ] {
        if !result.contains_key(name) {
            if let Some(value) = item.pointer(path).and_then(Value::as_bool) {
                result.insert(name.into(), json!(value));
            }
        }
    }
    if let Some(value) = explicit
        .and_then(|v| v.get("max_output_tokens"))
        .and_then(integer)
    {
        result.insert("max_output_tokens".into(), json!(value));
    }
    (!result.is_empty()).then_some(Value::Object(result))
}

fn native_metadata(raw: &Value, source: &str, host: Option<&str>) -> Value {
    let mut models = Map::new();
    for item in native_items(raw) {
        let Some(id) = model_id(item) else {
            continue;
        };
        let mut metadata = Map::new();
        metadata.insert("source".into(), json!(source));
        metadata.insert(
            "version".into(),
            json!(version(&serde_json::to_vec(item).unwrap_or_default())),
        );
        if let Some(capabilities) = declared_capabilities(item, host) {
            metadata.insert("capabilities".into(), capabilities);
        }
        for (name, paths) in [
            (
                "context_window",
                vec![
                    "/context_window",
                    "/model_info/context_window",
                    "/context_length",
                    "/max_context_length",
                    "/top_provider/context_length",
                ],
            ),
            (
                "input_token_limit",
                vec![
                    "/inputTokenLimit",
                    "/max_input_tokens",
                    "/model_info/max_input_tokens",
                ],
            ),
            (
                "max_output_tokens",
                vec![
                    "/max_output_tokens",
                    "/model_info/max_output_tokens",
                    "/outputTokenLimit",
                    "/max_tokens",
                    "/top_provider/max_completion_tokens",
                ],
            ),
        ] {
            if let Some(value) = first_integer(item, &paths) {
                metadata.insert(name.into(), json!(value));
            }
        }
        if host == Some("openrouter.ai") {
            if let Some(prices) = item.get("pricing") {
                let price_version = version(&serde_json::to_vec(prices).unwrap_or_default());
                if let Some(pricing) =
                    token_pricing(prices, "USD", source, &price_version, 1_000_000.0)
                {
                    let overrides = prices.get("overrides").and_then(Value::as_array);
                    if overrides.is_none_or(Vec::is_empty) {
                        metadata.insert("pricing".into(), pricing);
                    } else {
                        let mut options = vec![json!({
                            "label": "Published base rate", "pricing": pricing,
                            "conditions": {"kind": "base"},
                        })];
                        for (index, rule) in overrides.unwrap().iter().enumerate() {
                            let Some(fields) = rule.as_object() else {
                                continue;
                            };
                            let mut rates = prices.clone();
                            let mut conditions = Map::new();
                            for (field, value) in fields {
                                if matches!(
                                    field.as_str(),
                                    "prompt"
                                        | "completion"
                                        | "input_cache_read"
                                        | "input_cache_write"
                                ) {
                                    rates[field] = value.clone();
                                } else {
                                    conditions.insert(field.clone(), value.clone());
                                }
                            }
                            if let Some(pricing) =
                                token_pricing(&rates, "USD", source, &price_version, 1_000_000.0)
                            {
                                options.push(
                                    json!({"label": format!("Conditional rate {}", index + 1),
                                    "pricing": pricing, "conditions": conditions}),
                                );
                            }
                        }
                        metadata.insert("pricing_options".into(), json!(options));
                        metadata.insert("pricing_notes".into(), json!(["Conditional prices are preserved from the provider. The published base is a reference, not an unconditional billing rate."]));
                    }
                }
            }
        }
        if item
            .get("prices")
            .and_then(Value::as_array)
            .is_some_and(|prices| !prices.is_empty())
            && !metadata.contains_key("pricing")
            && !metadata.contains_key("pricing_options")
        {
            metadata.insert("pricing_notes".into(), json!([
                format!("The native directory at {source} provides tariff rows and units without a normalized currency contract; those rows remain in the original model entry.")
            ]));
        }
        models.insert(id.into(), Value::Object(metadata));
    }
    json!({"fetched_at": chrono::Utc::now().to_rfc3339(), "models": models})
}

fn token_pricing(
    prices: &Value,
    currency: &str,
    source: &str,
    rev: &str,
    multiplier: f64,
) -> Option<Value> {
    let input = number(prices.get("prompt")?)? * multiplier;
    let output = number(prices.get("completion")?)? * multiplier;
    if !input.is_finite() || !output.is_finite() {
        return None;
    }
    let mut value = json!({"currency": currency, "source": source, "version": rev,
        "input_per_million": input, "output_per_million": output});
    for (native, field) in [
        ("input_cache_read", "cached_input_per_million"),
        ("input_cache_write", "cache_write_per_million"),
    ] {
        if let Some(price) = prices
            .get(native)
            .and_then(number)
            .map(|p| p * multiplier)
            .filter(|p| p.is_finite())
        {
            value[field] = json!(price);
        }
    }
    Some(value)
}

/// The official Markdown page provides explicit columns for every processing
/// and input-length tier. Model IDs and prices are taken from those rows.
fn openai_metadata(markdown: &str) -> Map<String, Value> {
    let threshold = markdown.lines().find_map(|line| {
        let value = line
            .strip_prefix("Short context: ≤")?
            .split_whitespace()
            .next()?;
        value
            .strip_suffix('K')?
            .parse::<u64>()
            .ok()?
            .checked_mul(1000)
    });
    let rev = version(markdown.as_bytes());
    let mut result = Map::new();
    let mut tier = None;
    let mut header: Vec<&str> = vec![];
    for line in markdown.lines() {
        if line.starts_with("Short context: ") {
            tier = None;
            header.clear();
        }
        if let Some(heading) = line
            .strip_prefix("### ")
            .and_then(|v| v.strip_suffix(" pricing data"))
        {
            tier = match heading {
                "Standard" => Some("standard"),
                "Flex" => Some("flex"),
                "Batch" => Some("batch"),
                "Fast" => Some("fast"),
                "Ultrafast" => Some("ultrafast"),
                _ => None,
            };
            header.clear();
        }
        let Some(tier) = tier else { continue };
        if !line.starts_with('|') {
            continue;
        }
        let cells: Vec<_> = line.trim_matches('|').split('|').map(str::trim).collect();
        if cells.first() == Some(&"Model") {
            header = cells;
            continue;
        }
        if cells.first().is_none_or(|id| id.starts_with('-')) || cells.len() != header.len() {
            continue;
        }
        let id = cells[0].split_whitespace().next().unwrap_or("");
        if id.is_empty() {
            continue;
        }
        let column = |name: &str| {
            header
                .iter()
                .position(|v| *v == name)
                .and_then(|i| cells.get(i))
                .and_then(|v| v.strip_prefix('$'))
                .and_then(|v| v.replace(',', "").parse::<f64>().ok())
                .filter(|v| v.is_finite() && *v >= 0.0)
        };
        let long = header.contains(&"Long context input");
        for context in if long {
            vec!["Short context ", "Long context "]
        } else {
            vec![""]
        } {
            let name = |suffix: &str| format!("{context}{suffix}");
            let Some(input) = column(&name(if context.is_empty() { "Input" } else { "input" }))
            else {
                continue;
            };
            let Some(output) = column(&name(if context.is_empty() {
                "Output"
            } else {
                "output"
            })) else {
                continue;
            };
            let mut pricing = json!({"source":OPENAI_PRICING,"version":rev,"currency":"USD","input_per_million":input,"output_per_million":output});
            for (suffix, field) in [
                (
                    if context.is_empty() {
                        "Cached input"
                    } else {
                        "cached input"
                    },
                    "cached_input_per_million",
                ),
                ("30m write", "cache_write_per_million"),
                ("12h write", "cache_write_12h_per_million"),
            ] {
                if let Some(rate) = column(&name(suffix)) {
                    pricing[field] = json!(rate);
                }
            }
            let mut conditions = json!({"service_tier":tier});
            if long {
                let Some(threshold) = threshold else { continue };
                if context == "Short context " {
                    conditions["max_prompt_tokens"] = json!(threshold);
                } else {
                    conditions["min_prompt_tokens"] = json!(threshold + 1);
                }
            }
            let metadata = result.entry(id.to_owned()).or_insert_with(
                || json!({"source":OPENAI_PRICING,"version":rev,"pricing_options":[]}),
            );
            metadata["pricing_options"].as_array_mut().unwrap().push(json!({"label":format!("{tier} {}",context.trim()),"pricing":pricing,"conditions":conditions}));
        }
    }
    result
}

#[cfg(test)]
fn merge_document(result: &mut Value, documents: Map<String, Value>) {
    let Some(models) = result.get_mut("models").and_then(Value::as_object_mut) else {
        return;
    };
    for (id, document) in documents {
        if let Some(target) = models.get_mut(&id).and_then(Value::as_object_mut) {
            if let Some(fields) = document.as_object() {
                let supplements_capacity =
                    !target.contains_key("context_window") && fields.contains_key("context_window");
                for (field, value) in fields {
                    // Numeric limits from the actual connection directory win.
                    // A capacity supplied by the pricing document records that
                    // document as its source; every price has its own source.
                    if supplements_capacity && matches!(field.as_str(), "source" | "version") {
                        target.insert(field.clone(), value.clone());
                    } else {
                        target.entry(field.clone()).or_insert_with(|| value.clone());
                    }
                }
            }
        }
    }
}

/// SiliconFlow's public page embeds explicit currency, units and price records
/// in Next flight JSON. Resolve only those records, not model-name heuristics.
fn siliconflow_metadata(html: &str) -> Map<String, Value> {
    let mut flight = String::new();
    for part in html.split("self.__next_f.push(").skip(1) {
        if let Some(Ok(value)) = serde_json::Deserializer::from_str(part)
            .into_iter::<Value>()
            .next()
        {
            if value.get(0).and_then(Value::as_u64) == Some(1) {
                if let Some(text) = value.get(1).and_then(Value::as_str) {
                    flight.push_str(text);
                }
            }
        }
    }
    let records: BTreeMap<_, Value> = flight
        .lines()
        .filter_map(|line| {
            let (id, value) = line.split_once(':')?;
            Some((id, serde_json::from_str(value).ok()?))
        })
        .collect();
    let rev = version(html.as_bytes());
    let mut result = Map::new();
    for record in records.values() {
        let Some(id) = record.get("modelName").and_then(Value::as_str) else {
            continue;
        };
        let mut metadata = json!({"source": SILICONFLOW_PRICING, "version": rev});
        if let Some(context) = record.get("contextLen").and_then(integer) {
            metadata["context_window"] = json!(context);
        }
        let currency = match record.get("currency").and_then(Value::as_str) {
            Some("¥" | "CNY" | "RMB") => Some("CNY"),
            Some("$" | "USD") => Some("USD"),
            _ => None,
        };
        if let (Some(currency), Some(pricing)) = (currency, record.get("pricing")) {
            let resolved = flight_value(pricing, &records, 0);
            let mut rates = Map::new();
            let mut conditional = false;
            if let Some(prices) = resolved.as_array() {
                for price in prices {
                    if price.get("unitOfGood").and_then(Value::as_str) == Some("/ M Tokens") {
                        if let (Some(kind), Some(amount)) = (
                            price.get("specification").and_then(Value::as_str),
                            price.get("price").and_then(number),
                        ) {
                            conditional |= price.as_object().is_some_and(|fields| {
                                fields.keys().any(|field| {
                                    !matches!(
                                        field.as_str(),
                                        "price" | "specification" | "unitOfGood"
                                    )
                                })
                            });
                            conditional |= rates.insert(kind.into(), json!(amount)).is_some();
                        }
                    }
                }
            }
            if conditional {
                metadata["pricing_notes"] = json!(["The source includes additional tariff conditions; its rates are not treated as one unconditional price."]);
            } else if let Some(pricing) = token_pricing(
                &Value::Object(rates),
                currency,
                SILICONFLOW_PRICING,
                &rev,
                1.0,
            ) {
                metadata["pricing"] = pricing;
            }
        }
        result.insert(id.into(), metadata);
    }
    result
}

fn flight_value(value: &Value, records: &BTreeMap<&str, Value>, depth: usize) -> Value {
    if depth > 4 {
        return value.clone();
    }
    if let Some(record) = value
        .as_str()
        .and_then(|s| s.strip_prefix('$'))
        .and_then(|id| records.get(id))
    {
        return flight_value(record, records, depth + 1);
    }
    if let Some(items) = value.as_array() {
        return Value::Array(
            items
                .iter()
                .map(|item| flight_value(item, records, depth + 1))
                .collect(),
        );
    }
    value.clone()
}

#[cfg(test)]
fn deepseek_metadata(html: &str) -> Map<String, Value> {
    let rows = table_rows(html);
    let Some(header) = rows
        .iter()
        .find(|row| row.first().is_some_and(|cell| cell == "MODEL"))
    else {
        return Map::new();
    };
    let Some(model_start) = header.iter().position(|cell| cell != "MODEL") else {
        return Map::new();
    };
    let ids = &header[model_start..];
    let rev = version(html.as_bytes());
    let notes: Vec<_> = html
        .split("<p>")
        .skip(1)
        .filter_map(|p| p.split_once("</p>").map(|(p, _)| html_text(p)))
        .filter(|text| text.contains("rates") || text.contains("Peak hours"))
        .collect();
    let mut result = Map::new();
    for (offset, id) in ids.iter().enumerate() {
        let index = model_start + offset;
        let mut schedules: BTreeMap<String, Map<String, Value>> = BTreeMap::new();
        let mut metadata = json!({"source": DEEPSEEK_PRICING, "version": rev});
        for row in &rows {
            let Some(cell) = row.get(index) else {
                continue;
            };
            let labels = row[..model_start.min(row.len())].join(" ");
            if !labels.contains("1M") {
                continue;
            }
            let Some(amount) = cell
                .strip_prefix('$')
                .and_then(|value| value.parse::<f64>().ok())
                .filter(|n| n.is_finite() && *n >= 0.0)
            else {
                continue;
            };
            let field = if labels.contains("CACHE HIT") {
                "input_cache_read"
            } else if labels.contains("INPUT TOKENS") {
                "prompt"
            } else if labels.contains("OUTPUT TOKENS") {
                "completion"
            } else {
                continue;
            };
            let label = if labels.contains("OFF-PEAK") {
                "Off-peak"
            } else if labels.contains("PEAK") {
                "Peak"
            } else {
                "Published rate"
            };
            schedules
                .entry(label.into())
                .or_default()
                .insert(field.into(), json!(amount));
        }
        let mut options = Vec::new();
        for (label, values) in schedules {
            if let Some(pricing) =
                token_pricing(&Value::Object(values), "USD", DEEPSEEK_PRICING, &rev, 1.0)
            {
                let mut conditions = json!({"source_text":notes});
                if let Some(windows) = deepseek_peak_windows(&notes) {
                    conditions["period"] = json!(if label == "Peak" { "peak" } else { "off_peak" });
                    conditions["utc_peak_windows"] = json!(windows);
                    if notes
                        .iter()
                        .any(|v| v.contains("excluding Chinese public holidays"))
                    {
                        conditions["excludes_public_holidays"] = json!("CN");
                    }
                }
                options.push(json!({"label":label,"pricing":pricing,"conditions":conditions}));
            }
        }
        if options.len() == 1 && options[0]["label"] == "Published rate" && notes.is_empty() {
            metadata["pricing"] = options[0]["pricing"].clone();
        } else if !options.is_empty() {
            metadata["pricing_options"] = json!(options);
            metadata["pricing_notes"] = json!(notes);
        }
        result.insert(id.clone(), metadata);
    }
    // Aliases are accepted only when the official page explicitly identifies
    // them as retired names now served and billed as the named current model.
    for paragraph in html
        .split("<p>")
        .skip(1)
        .filter_map(|p| p.split_once("</p>").map(|(p, _)| p))
    {
        let text = html_text(paragraph);
        if text.contains("legacy names") && text.contains("billed") {
            let ids: Vec<_> = paragraph
                .split("<code>")
                .skip(1)
                .filter_map(|part| part.split_once("</code>").map(|(id, _)| html_text(id)))
                .collect();
            if let Some(value) = ids.first().and_then(|id| result.get(id)).cloned() {
                for alias in ids.iter().skip(1) {
                    result.insert(alias.clone(), value.clone());
                }
            }
        }
    }
    result
}

#[cfg(test)]
fn deepseek_peak_windows(notes: &[String]) -> Option<Vec<Value>> {
    let note = notes.iter().find(|s| s.contains("Monday through Friday"))?;
    let times = note.split_once("Peak hours are ")?.1.split_once(" UTC")?.0;
    let minutes = |value: &str| -> Option<u32> {
        let (hour, minute) = value.trim().split_once(':')?;
        let hour = hour.parse::<u32>().ok()?;
        let minute = minute.parse::<u32>().ok()?;
        (hour < 24 && minute < 60).then_some(hour * 60 + minute)
    };
    times.split(" and ").map(|span| {
        let (start,end)=span.split_once(" - ")?;
        Some(json!({"weekdays":[1,2,3,4,5],"start_minute":minutes(start)?,"end_minute":minutes(end)?}))
    }).collect()
}

/// The provider's static pricing table uses ordinary td/th spans. This small
/// reader handles those spans and ignores markup; it does not execute HTML.
fn table_rows(html: &str) -> Vec<Vec<String>> {
    let Some(table) = html
        .split_once("<table")
        .and_then(|(_, s)| s.split_once('>'))
        .map(|(_, s)| s)
    else {
        return Vec::new();
    };
    let Some((table, _)) = table.split_once("</table>") else {
        return Vec::new();
    };
    let mut spans: BTreeMap<usize, (usize, String)> = BTreeMap::new();
    let mut rows = Vec::new();
    for part in table.split("<tr").skip(1) {
        let Some((_, row)) = part.split_once('>') else {
            continue;
        };
        let mut cells = BTreeMap::new();
        spans.retain(|column, (remaining, text)| {
            cells.insert(*column, text.clone());
            *remaining -= 1;
            *remaining > 0
        });
        let mut column = 0;
        let mut cursor = row;
        loop {
            let next = [cursor.find("<td"), cursor.find("<th")]
                .into_iter()
                .flatten()
                .min();
            let Some(next) = next else {
                break;
            };
            cursor = &cursor[next + 3..];
            let Some((attributes, rest)) = cursor.split_once('>') else {
                break;
            };
            let Some(end) = rest.find("</t") else {
                break;
            };
            let text = html_text(&rest[..end]);
            let columns = span(attributes, "colspan");
            let row_count = span(attributes, "rowspan");
            while cells.contains_key(&column) {
                column += 1;
            }
            for col in column..column + columns {
                cells.insert(col, text.clone());
                if row_count > 1 {
                    spans.insert(col, (row_count - 1, text.clone()));
                }
            }
            column += columns;
            cursor = &rest[end + 3..];
        }
        let size = cells.keys().max().map_or(0, |n| n + 1);
        rows.push(
            (0..size)
                .map(|i| cells.remove(&i).unwrap_or_default())
                .collect(),
        );
    }
    rows
}

fn span(attributes: &str, name: &str) -> usize {
    attributes
        .split_once(name)
        .and_then(|(_, s)| s.trim_start().strip_prefix('='))
        .and_then(|s| {
            s.trim_start_matches([' ', '\'', '"'])
                .split(|c: char| !c.is_ascii_digit())
                .next()
        })
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|n| (1..=64).contains(n))
        .unwrap_or(1)
}

fn html_text(html: &str) -> String {
    let mut text = String::new();
    let mut rest = html;
    while let Some(start) = rest.find('<') {
        text.push_str(&rest[..start]);
        let Some(end) = rest[start..].find('>') else {
            rest = "";
            break;
        };
        let tag = &rest[start..start + end + 1];
        rest = &rest[start + end + 1..];
        if tag.starts_with("<sup") {
            if let Some((_, after)) = rest.split_once("</sup>") {
                rest = after;
            }
        } else if tag.starts_with("<br") {
            text.push(' ');
        }
    }
    text.push_str(rest);
    for (entity, value) in [
        ("&nbsp;", " "),
        ("&amp;", "&"),
        ("&quot;", "\""),
        ("&#39;", "'"),
        ("&lt;", "<"),
        ("&gt;", ">"),
    ] {
        text = text.replace(entity, value);
    }
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
#[path = "catalog_metadata_tests.rs"]
mod tests;
