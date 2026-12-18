//! Per-attempt configured price estimates over the original usage and route.
//! These are projections, never a provider invoice or a second spending limit.
pub(crate) mod cache;
mod exchange;
mod input;
mod meters;
pub(crate) mod reference;
mod tariffs;
#[cfg(test)]
mod tests;
use crate::{Harness, HarnessError, Result};
use aros_protocol::*;
use aros_storage::{params, Connection};
use serde_json::{json, Value};
use std::collections::BTreeMap;

pub(crate) fn validate(pricing: Option<&ModelPricing>) -> Result<()> {
    let Some(p) = pricing else { return Ok(()) };
    if p.currency.trim().is_empty()
        || p.version.trim().is_empty()
        || p.source.trim().is_empty()
        || [
            Some(p.input_per_million),
            Some(p.output_per_million),
            p.cached_input_per_million,
            p.cache_write_per_million,
            p.cache_write_1h_per_million,
            p.cache_write_12h_per_million,
        ]
        .into_iter()
        .flatten()
        .any(|v| !v.is_finite() || v < 0.0)
    {
        return Err(HarnessError::Configuration(
            "pricing needs a currency, version, source and finite nonnegative rates".into(),
        ));
    }
    Ok(())
}
pub(crate) fn initialize(db: &Connection) -> Result<()> {
    db.execute_batch(crate::store::queries::COST_SCHEMA)?;
    if !db.query_row(crate::store::queries::HAS_REFERENCE_USAGE, [], |row| {
        row.get::<_, bool>(0)
    })? {
        db.execute_batch(crate::store::queries::ADD_REFERENCE_USAGE)?;
    }
    let pending = db
        .prepare(crate::store::queries::UNPROJECTED_COSTS)?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    for id in pending {
        record(db, &id)?;
    }
    Ok(())
}
pub(crate) fn record(db: &Connection, id: &str) -> Result<()> {
    let input = input::read(db, &[id])?
        .pop()
        .ok_or(aros_storage::Error::NoRows)?;
    let cost = estimate_at(
        id,
        input.model.as_ref(),
        &input.raw,
        input.usage,
        Some(&input.started_at),
    );
    db.execute(
        crate::store::queries::UPSERT_COST,
        params![
            id,
            input.run_id,
            serde_json::to_string(&cost)?,
            serde_json::to_string(&input.raw)?
        ],
    )?;
    Ok(())
}
// Only called after the common usage owner has established a terminal report.
// Fetch metadata, not the model's possibly very large text/image stream.
fn stream_counters(db: &Connection, run: &str, id: &str, provider: &str) -> Result<Value> {
    let mut query = db.prepare(crate::store::queries::STREAM_COUNTERS)?;
    let mut merged = json!({});
    for value in query.query_map(params![run, id], |r| r.get::<_, Option<String>>(0))? {
        if let Some(value) = value? {
            merge(&mut merged, &serde_json::from_str(&value)?);
        }
    }
    Ok(if matches!(provider, "gemini" | "vertex_gemini") {
        json!({"usageMetadata":merged})
    } else {
        json!({"usage":merged})
    })
}
fn merge(target: &mut Value, value: &Value) {
    if let (Some(target), Some(value)) = (target.as_object_mut(), value.as_object()) {
        for (k, v) in value {
            let old = target.entry(k).or_insert(Value::Null);
            if old.is_object() && v.is_object() {
                merge(old, v)
            } else {
                *old = v.clone()
            }
        }
    }
}
#[cfg(test)]
fn estimate(id: &str, model: Option<&ModelConfig>, raw: &Value, usage: Usage) -> AttemptCost {
    estimate_at(id, model, raw, usage, None)
}
fn estimate_at(
    id: &str,
    model: Option<&ModelConfig>,
    raw: &Value,
    usage: Usage,
    started_at: Option<&str>,
) -> AttemptCost {
    let mut result = AttemptCost {
        attempt_id: id.into(),
        provider: model.map_or("", |v| v.provider.as_str()).into(),
        model: model.map_or("", |v| v.model.as_str()).into(),
        pricing: model.and_then(|v| match v.pricing_options.as_deref() {
            Some(options) if !options.is_empty() => {
                tariffs::select(options, v, raw, &usage, started_at)
            }
            _ => v.pricing.clone(),
        }),
        cache: Some(meters::reported_cache(
            model.map_or("", |v| v.provider.as_str()),
            raw,
        )),
        ..Default::default()
    };
    let Some(pricing) = result.pricing.as_ref() else {
        result.reason = Some("price_not_configured".into());
        return result;
    };
    if validate(Some(pricing)).is_err() {
        result.reason = Some("invalid_historical_price".into());
        return result;
    }
    let mut total = Some(0.0);
    for (meter, tokens) in meters::read(&result.provider, raw, &usage) {
        let rate = match meter {
            "input" => Some(pricing.input_per_million),
            "output" => Some(pricing.output_per_million),
            "cache_read" => pricing.cached_input_per_million,
            "cache_write" => pricing.cache_write_per_million,
            "cache_write_1h" => pricing.cache_write_1h_per_million,
            "cache_write_12h" => pricing.cache_write_12h_per_million,
            _ => None,
        };
        // A known unused meter costs zero even when no price was configured.
        let estimate = if tokens == Some(0) {
            Some(0.0)
        } else {
            tokens
                .zip(rate)
                .map(|(n, r)| n as f64 * r / 1_000_000.0)
                .filter(|v| v.is_finite())
        };
        total = total
            .zip(estimate)
            .map(|(a, b)| a + b)
            .filter(|v| v.is_finite());
        result.components.push(CostComponent {
            meter: meter.into(),
            tokens,
            per_million: rate,
            estimate,
        });
    }
    result.estimate = total;
    if total.is_none() {
        result.reason = Some("usage_or_meter_price_unknown".into());
    }
    result
}
pub(crate) fn summary(db: &Connection, scope: crate::usage_scope::UsageScope, id: &str) -> Result<CostSummary> {
    use crate::usage_scope::UsageScope;
    let mut result = CostSummary::default();
    let mut currencies: BTreeMap<String, (f64, bool)> = BTreeMap::new();
    let mut unpriced_count = 0_u64;
    let mut incomplete_count = 0_u64;
    for sql in scope.cost_queries() {
        let mut query = db.prepare(sql)?;
        let mut rows = query.query([id])?;
        while let Some(row) = rows.next()? {
            let attempt: String = row.get(0)?;
            let status: String = row.get(1)?;
            let model: Option<ModelConfig> = row
                .get::<_, Option<String>>(2)?
                .map(|v| serde_json::from_str(&v))
                .transpose()?;
            let projection: Option<AttemptCost> = row
                .get::<_, Option<String>>(3)?
                .map(|v| serde_json::from_str(&v))
                .transpose()?;
            let Some(p) = projection
                .as_ref()
                .map(|v| v.pricing.clone())
                .unwrap_or_else(|| model.and_then(|v| v.pricing))
            else {
                unpriced_count = unpriced_count.saturating_add(1);
                if scope != UsageScope::Account {
                    result.unpriced_attempt_ids.push(attempt);
                }
                continue;
            };
            let currency = currencies.entry(p.currency).or_insert((0.0, true));
            if status == "requesting" {
                currency.1 = false;
                continue;
            }
            if let Some(value) = projection.and_then(|v| v.estimate) {
                currency.0 += value;
            } else {
                currency.1 = false;
                incomplete_count = incomplete_count.saturating_add(1);
                if scope != UsageScope::Account {
                    result.incomplete_attempt_ids.push(attempt);
                }
            }
        }
    }
    if scope != UsageScope::Run {
        for costs in crate::purge::retired_costs(db, scope, id)? {
            unpriced_count = unpriced_count.saturating_add(
                costs.unpriced_attempt_count.unwrap_or(costs.unpriced_attempt_ids.len() as u64));
            incomplete_count = incomplete_count.saturating_add(
                costs.incomplete_attempt_count.unwrap_or(costs.incomplete_attempt_ids.len() as u64));
            if scope != UsageScope::Account {
                result.unpriced_attempt_ids.extend(costs.unpriced_attempt_ids);
                result.incomplete_attempt_ids.extend(costs.incomplete_attempt_ids);
            }
            for entry in costs.currencies {
                let current = currencies.entry(entry.currency).or_insert((0.0, true));
                current.0 += entry.known_estimate;
                current.1 &= entry.estimate.is_some();
            }
        }
    }
    if scope == UsageScope::Account {
        result.unpriced_attempt_count = Some(unpriced_count);
        result.incomplete_attempt_count = Some(incomplete_count);
    }
    result.currencies = currencies
        .into_iter()
        .map(|(currency, (known_estimate, complete))| CurrencyEstimate {
            currency,
            known_estimate,
            estimate: (complete && unpriced_count == 0)
                .then_some(known_estimate),
        })
        .collect();
    Ok(result)
}
impl Harness {
    pub fn attempt_costs(&self, run: &str, offset: u64, limit: u64) -> Result<Vec<AttemptCost>> {
        self.run_identity(run)?;
        let db = self.inner.store.reader()?;
        let mut query = db.prepare(crate::store::queries::RUN_COSTS)?;
        let values = query
            .query_map(
                params![run, limit.min(1000), offset.min(i64::MAX as u64)],
                |r| r.get::<_, String>(0),
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        drop(query);
        drop(db);
        values
            .into_iter()
            .map(|v| serde_json::from_str(&v).map_err(Into::into))
            .collect()
    }
}
