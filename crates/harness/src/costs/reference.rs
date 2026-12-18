//! Current public tariffs over retained usage. Recorded costs are never rewritten.
use crate::{usage_scope::UsageScope, Harness, HarnessError, Result};
use aros_protocol::*;
use aros_storage::{params, Connection, Sql};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

type Route = (String, String); // Native provider and original endpoint.
type Meters = Vec<(&'static str, Option<u64>)>;
#[derive(Default)]
struct Attempt {
    route: Route,
    model: String,
    meters: Meters,
    input_tokens: Option<u64>,
    started_at: Option<String>,
    extra_body: BTreeMap<String, Value>,
    cache_mode: Option<String>,
}
#[derive(Default)]
struct ScopeUsage {
    attempts: Vec<Attempt>,
    retired: bool,
}
/// Small usage/route projection prepared in the same read snapshot as usage.
/// It contains neither credentials nor model messages and performs no writes.
#[derive(Default)]
pub struct ReferenceCostInput {
    scopes: BTreeMap<String, ScopeUsage>,
}

impl ReferenceCostInput {
    pub(crate) fn read(&mut self, db: &Connection, scope: UsageScope, id: &str) -> Result<()> {
        let (sqlite_owner, postgres_owner) = scope.attempts();
        let sqlite = format!("SELECT a.attempt_id,a.status,json_extract(m.config,'$.provider'),json_extract(m.config,'$.base_url'),json_extract(m.config,'$.model'),u.input_tokens,u.output_tokens,CASE WHEN a.status!='requesting' THEN c.reference_usage END,a.started_at,json_extract(m.config,'$.extra_body') FROM model_attempts a LEFT JOIN turns t ON t.turn_id=a.turn_id LEFT JOIN attempt_models m ON m.attempt_id=a.attempt_id LEFT JOIN attempt_usage u ON u.attempt_id=a.attempt_id LEFT JOIN attempt_costs c ON c.attempt_id=a.attempt_id WHERE {sqlite_owner}");
        let postgres = format!("SELECT a.attempt_id,a.status,m.config::jsonb->>'provider',m.config::jsonb->>'base_url',m.config::jsonb->>'model',u.input_tokens,u.output_tokens,CASE WHEN a.status!='requesting' THEN c.reference_usage END,a.started_at,(m.config::jsonb->'extra_body')::text FROM model_attempts a LEFT JOIN turns t ON t.turn_id=a.turn_id LEFT JOIN attempt_models m ON m.attempt_id=a.attempt_id LEFT JOIN attempt_usage u ON u.attempt_id=a.attempt_id LEFT JOIN attempt_costs c ON c.attempt_id=a.attempt_id WHERE {postgres_owner}");
        let mut result = ScopeUsage::default();
        let mut query = db.prepare(Sql::new("reference price usage", &sqlite, &postgres))?;
        let mut rows = query.query([id])?;
        while let Some(row) = rows.next()? {
            let status: String = row.get(1)?;
            let provider = row.get::<_, Option<String>>(2)?.unwrap_or_default();
            let endpoint = row.get::<_, Option<String>>(3)?.unwrap_or_default();
            let model = row.get::<_, Option<String>>(4)?.unwrap_or_default();
            let usage = Usage {
                input_tokens: row.get(5)?,
                output_tokens: row.get(6)?,
                ..Default::default()
            };
            let raw: Option<String> = row.get(7)?;
            let attempt = Attempt {
                route: (provider, endpoint),
                model,
                started_at: row.get(8)?,
                extra_body: row
                    .get::<_, Option<String>>(9)?
                    .map(|v| serde_json::from_str(&v))
                    .transpose()?
                    .unwrap_or_default(),
                ..Default::default()
            };
            let raw = raw
                .map(|v| serde_json::from_str(&v))
                .transpose()?
                .unwrap_or(Value::Null);
            result
                .attempts
                .push(with_meters(attempt, &raw, &usage, &status));
        }
        drop(rows);
        drop(query);
        let (sqlite_owner, postgres_owner) = scope.imported();
        let sqlite = format!("SELECT status,input_tokens,output_tokens,payload FROM imported_attempt_usage WHERE {sqlite_owner}");
        let postgres = format!("SELECT status,input_tokens,output_tokens,payload FROM imported_attempt_usage WHERE {postgres_owner}");
        let mut query = db.prepare(Sql::new("reference imported meters", &sqlite, &postgres))?;
        let mut rows = query.query([id])?;
        while let Some(row) = rows.next()? {
            let payload: Value = serde_json::from_str(&row.get::<_, String>(3)?)?;
            let model = &payload["model"];
            let attempt = Attempt {
                route: (
                    model["provider"].as_str().unwrap_or_default().to_owned(),
                    model["base_url"].as_str().unwrap_or_default().to_owned(),
                ),
                model: model["model"].as_str().unwrap_or_default().to_owned(),
                started_at: payload["started_at"].as_str().map(str::to_owned),
                extra_body: model.get("extra_body").filter(|value| !value.is_null())
                    .map(|value| serde_json::from_value(value.clone()))
                    .transpose()?
                    .unwrap_or_default(),
                ..Default::default()
            };
            let usage = Usage {
                input_tokens: row.get(1)?,
                output_tokens: row.get(2)?,
                ..Default::default()
            };
            result.attempts.push(with_meters(
                attempt,
                &payload["response"],
                &usage,
                &row.get::<_, String>(0)?,
            ));
        }
        if scope != UsageScope::Run {
            result.retired = crate::purge::retired_usage(db, scope, id)?.iter().any(|v| {
                v.known_total_tokens > 0
                    || !v.unknown_attempt_ids.is_empty()
                    || !v.in_flight_attempt_ids.is_empty()
            });
        }
        self.scopes.insert(id.to_owned(), result);
        Ok(())
    }
}

fn with_meters(mut attempt: Attempt, raw: &Value, usage: &Usage, status: &str) -> Attempt {
    attempt.cache_mode = raw["_request_cache_mode"].as_str().map(str::to_owned);
    attempt.meters = super::meters::read(&attempt.route.0, raw, usage);
    attempt.input_tokens = usage.input_tokens;
    // A requesting attempt, or an unreported cache split, is not a zero bill.
    let cache = super::meters::reported_cache(&attempt.route.0, raw);
    for (meter, tokens) in &mut attempt.meters {
        if status == "requesting" {
            *tokens = None;
        } else if matches!(
            attempt.route.0.as_str(),
            "openai"
                | "openai_compatible"
                | "openai-compatible"
                | "azure_openai"
                | "openai_responses"
                | "azure_responses"
                | "gemini"
                | "vertex_gemini"
        ) && matches!(*meter, "input" | "cache_read")
            && cache.read_tokens.is_none()
            && usage.input_tokens != Some(0)
        {
            *tokens = None;
        } else if matches!(attempt.route.0.as_str(), "anthropic" | "bedrock_converse") {
            if *meter == "cache_read" && cache.read_tokens.is_none()
                || matches!(*meter, "cache_write" | "cache_write_1h")
                    && cache.write_tokens.is_none()
            {
                *tokens = None;
            }
        }
    }
    attempt
}

impl Harness {
    pub(crate) fn prepare_reference_usage(&self, scope: UsageScope, id: &str) -> Result<()> {
        loop {
            let batch = {
                let mut db = self.inner.store.reader()?;
                let tx = db.snapshot_transaction()?;
                let batch = super::input::pending_reference(&tx, scope, id)?;
                tx.commit()?;
                batch
            };
            if batch.is_empty() {
                return Ok(());
            }
            let mut db = self
                .inner
                .store
                .connection
                .lock()
                .map_err(|_| HarnessError::LockPoisoned)?;
            let tx = db.transaction()?;
            for (attempt, usage) in batch {
                tx.execute(
                    crate::store::queries::FILL_REFERENCE_USAGE,
                    params![attempt, usage],
                )?;
            }
            tx.commit()?;
        }
    }

    pub async fn reference_costs(
        &self,
        input: ReferenceCostInput,
    ) -> BTreeMap<String, ReferenceCostSummary> {
        let mut routes: BTreeMap<Route, BTreeSet<String>> = BTreeMap::new();
        for attempt in input.scopes.values().flat_map(|scope| &scope.attempts) {
            routes
                .entry(attempt.route.clone())
                .or_default()
                .insert(attempt.model.clone());
        }
        let mut pending = tokio::task::JoinSet::new();
        for (route, models) in routes {
            let inner = self.inner.clone();
            pending.spawn(async move {
                let model = ModelConfig {
                    provider: route.0.clone(),
                    base_url: route.1.clone(),
                    ..Default::default()
                };
                let metadata = inner
                    .model
                    .public_metadata(&model, &models.into_iter().collect::<Vec<_>>())
                    .await
                    .unwrap_or(Value::Null);
                (route, metadata)
            });
        }
        let mut metadata = BTreeMap::new();
        while let Some(result) = pending.join_next().await {
            if let Ok((route, value)) = result {
                metadata.insert(route, value);
            }
        }
        let as_of = crate::store::now();
        input
            .scopes
            .into_iter()
            .map(|(id, usage)| (id, summarize(usage, &metadata, &as_of)))
            .collect()
    }
}

fn summarize(
    usage: ScopeUsage,
    metadata: &BTreeMap<Route, Value>,
    as_of: &str,
) -> ReferenceCostSummary {
    let mut result = ReferenceCostSummary {
        as_of: as_of.into(),
        basis: "current_official".into(),
        unpriced_attempt_count: (!usage.retired).then_some(0),
        ..Default::default()
    };
    let mut currencies: BTreeMap<String, (f64, f64)> = BTreeMap::new();
    let mut unbounded = 0;
    let mut sources = BTreeSet::new();
    for attempt in usage.attempts {
        let item = &metadata.get(&attempt.route).unwrap_or(&Value::Null)["models"][&attempt.model];
        let price: Option<ModelPricing> = if let Some(options) = item.get("pricing_options") {
            serde_json::from_value::<Vec<ModelPricingOption>>(options.clone())
                .ok()
                .and_then(|options| {
                    let model = ModelConfig {
                        provider: attempt.route.0.clone(),
                        base_url: attempt.route.1.clone(),
                        extra_body: attempt.extra_body,
                        ..Default::default()
                    };
                    super::tariffs::select(
                        &options,
                        &model,
                        &json!({"service_tier":"standard","_request_cache_mode":attempt.cache_mode.as_deref().unwrap_or("implicit")}),
                        &Usage {
                            input_tokens: attempt.input_tokens,
                            ..Default::default()
                        },
                        attempt.started_at.as_deref(),
                    )
                })
        } else {
            item.get("pricing")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
        };
        let Some(price) = price.filter(|p| super::validate(Some(p)).is_ok()) else {
            result.unpriced_attempt_count = result.unpriced_attempt_count.map(|v| v + 1);
            continue;
        };
        sources.insert((
            price.source.clone(),
            price.version.clone(),
            item.get("retrieved_at")
                .and_then(Value::as_str)
                .map(str::to_owned),
        ));
        let currency = currencies.entry(price.currency.clone()).or_default();
        let estimate = estimate_bounds(
            &attempt.route.0,
            &attempt.meters,
            attempt.input_tokens,
            &price,
        );
        if let Some((lower, upper)) = estimate {
            currency.0 += lower;
            currency.1 += upper;
        } else {
            unbounded += 1;
        }
        if estimate.is_none() || attempt.meters.iter().any(|(_, tokens)| tokens.is_none()) {
            result.incomplete_attempt_count += 1;
        }
    }
    let complete = result.unpriced_attempt_count == Some(0) && unbounded == 0;
    result.currencies = currencies
        .into_iter()
        .map(|(currency, (lower, upper))| ReferenceCurrencyEstimate {
            currency,
            known_estimate: (lower == upper).then_some(lower),
            estimate: (complete && lower == upper).then_some(lower),
            known_min_estimate: lower,
            known_max_estimate: upper,
            min_estimate: complete.then_some(lower),
            max_estimate: complete.then_some(upper),
        })
        .collect();
    result.sources = sources
        .into_iter()
        .map(|(url, version, retrieved_at)| ReferencePriceSource {
            url,
            version,
            retrieved_at,
        })
        .collect();
    result
}

fn estimate_bounds(
    provider: &str,
    meters: &Meters,
    input_tokens: Option<u64>,
    price: &ModelPricing,
) -> Option<(f64, f64)> {
    let unknown_cache = matches!(
        provider,
        "openai"
            | "openai_compatible"
            | "openai-compatible"
            | "azure_openai"
            | "openai_responses"
            | "azure_responses"
            | "gemini"
            | "vertex_gemini"
    ) && meters.contains(&("input", None))
        && meters.contains(&("cache_read", None));
    let cached_rate = price
        .cached_input_per_million
        .unwrap_or(price.input_per_million);
    let bounds = if unknown_cache {
        let writes = meters
            .iter()
            .filter(|(meter, _)| meter.starts_with("cache_write"))
            .try_fold(0_u64, |sum, (_, tokens)| sum.checked_add((*tokens)?))?;
        let input = input_tokens?.checked_sub(writes)? as f64 / 1_000_000.0;
        (
            input * price.input_per_million.min(cached_rate),
            input * price.input_per_million.max(cached_rate),
        )
    } else {
        (0.0, 0.0)
    };
    meters
        .iter()
        .try_fold(bounds, |(lower, upper), (meter, tokens)| {
            if unknown_cache && matches!(*meter, "input" | "cache_read") {
                return Some((lower, upper));
            }
            let rate = match *meter {
                "input" => Some(price.input_per_million),
                "output" => Some(price.output_per_million),
                "cache_read" => Some(cached_rate),
                "cache_write" => price.cache_write_per_million,
                "cache_write_1h" => price.cache_write_1h_per_million,
                "cache_write_12h" => price.cache_write_12h_per_million,
                _ => None,
            };
            let amount = if *tokens == Some(0) {
                0.0
            } else {
                let (tokens, rate) = tokens.zip(rate)?;
                tokens as f64 * rate / 1_000_000.0
            };
            let bounds = (lower + amount, upper + amount);
            (bounds.0.is_finite() && bounds.1.is_finite()).then_some(bounds)
        })
}

#[cfg(test)]
mod tests;
