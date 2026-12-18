//! Provider-reported cache meters for usage reads. Admission stays on token totals.
use crate::{usage_scope::UsageScope, Result};
use aros_protocol::{ReportedCacheUsage, UsageSummary};
use aros_storage::{Connection, Sql};
use serde_json::Value;
use std::collections::BTreeMap;

pub(crate) fn reported(provider: &str, raw: &Value) -> ReportedCacheUsage {
    super::meters::reported_cache(provider, raw)
}

pub(crate) fn project(
    db: &Connection,
    scope: UsageScope,
    id: &str,
    usage: &mut UsageSummary,
) -> Result<()> {
    let (sqlite_owner, postgres_owner) = scope.attempts();
    let sqlite = format!("SELECT a.attempt_id,a.status,json_extract(m.config,'$.provider'),json_extract(c.projection,'$.cache'),CASE WHEN json_extract(c.projection,'$.cache') IS NULL AND a.response IS NOT NULL THEN json_object('usage',json_extract(a.response,'$.usage'),'usageMetadata',json_extract(a.response,'$.usageMetadata')) END,u.usage_source FROM model_attempts a LEFT JOIN turns t ON t.turn_id=a.turn_id LEFT JOIN attempt_models m ON m.attempt_id=a.attempt_id LEFT JOIN attempt_costs c ON c.attempt_id=a.attempt_id LEFT JOIN attempt_usage u ON u.attempt_id=a.attempt_id WHERE {sqlite_owner}");
    let postgres = format!("SELECT a.attempt_id,a.status,CASE WHEN c.projection::jsonb->'cache' IS NULL THEN m.config END,(c.projection::jsonb->'cache')::text,CASE WHEN c.projection::jsonb->'cache' IS NULL AND a.response IS NOT NULL THEN a.response END,u.usage_source FROM model_attempts a LEFT JOIN turns t ON t.turn_id=a.turn_id LEFT JOIN attempt_models m ON m.attempt_id=a.attempt_id LEFT JOIN attempt_costs c ON c.attempt_id=a.attempt_id LEFT JOIN attempt_usage u ON u.attempt_id=a.attempt_id WHERE {postgres_owner}");
    let mut query = db.prepare(Sql::new("reported cache meters", &sqlite, &postgres))?;
    let mut rows = query.query([id])?;
    usage.known_cache_read_tokens = None;
    usage.known_cache_write_tokens = None;
    usage.cache_read_unknown_attempt_count = Some(0);
    usage.cache_write_unknown_attempt_count = Some(0);
    let mut streams = BTreeMap::new();
    while let Some(row) = rows.next()? {
        let attempt: String = row.get(0)?;
        let status: String = row.get(1)?;
        let provider: Option<String> = row.get(2)?;
        let provider = if db.is_postgres() {
            provider.map(|value| serde_json::from_str::<Value>(&value)).transpose()?
                .and_then(|model| model["provider"].as_str().map(str::to_owned))
        } else { provider };
        let cache: Option<String> = row.get(3)?;
        let raw: Option<String> = row.get(4)?;
        let source: Option<String> = row.get(5)?;
        let value = if status == "requesting" {
            ReportedCacheUsage::default()
        } else if let Some(cache) = cache {
            serde_json::from_str(&cache)?
        } else if let Some(raw) = raw {
            reported(
                provider.as_deref().unwrap_or(""),
                &serde_json::from_str(&raw)?,
            )
        } else {
            if source.as_deref() == Some("stream") {
                streams.insert(
                    attempt,
                    (provider.unwrap_or_default(), serde_json::json!({})),
                );
                continue;
            }
            ReportedCacheUsage::default()
        };
        add(usage, &value);
    }
    drop(rows);
    drop(query);
    if !streams.is_empty() {
        // One scoped event query for historical stream-only attempts, not a
        // request (or database query) per attempt. Current projections skip it.
        let sqlite = format!("SELECT a.attempt_id,COALESCE(json_extract(e.event,'$.data.data.usage'),json_extract(e.event,'$.data.data.usageMetadata'),json_extract(e.event,'$.data.data.message.usage'),json_extract(e.event,'$.data.data.delta.usage'),json_extract(e.event,'$.data.data.response.usage'),json_extract(e.event,'$.data.data.metadata.usage')) FROM model_attempts a LEFT JOIN turns t ON t.turn_id=a.turn_id JOIN attempt_usage u ON u.attempt_id=a.attempt_id LEFT JOIN attempt_costs c ON c.attempt_id=a.attempt_id JOIN events e ON e.run_id=t.run_id AND json_extract(e.event,'$.data.attempt_id')=a.attempt_id WHERE {sqlite_owner} AND a.status!='requesting' AND a.response IS NULL AND u.usage_source='stream' AND json_extract(c.projection,'$.cache') IS NULL AND json_extract(e.event,'$.kind')='model_delta' ORDER BY e.seq");
        let postgres = format!("SELECT a.attempt_id,e.index_data::jsonb->>'usage_json' FROM model_attempts a LEFT JOIN turns t ON t.turn_id=a.turn_id JOIN attempt_usage u ON u.attempt_id=a.attempt_id LEFT JOIN attempt_costs c ON c.attempt_id=a.attempt_id JOIN events e ON e.run_id=t.run_id AND e.index_data::jsonb#>>'{{data,attempt_id}}'=a.attempt_id WHERE {postgres_owner} AND a.status!='requesting' AND a.response IS NULL AND u.usage_source='stream' AND c.projection::jsonb->'cache' IS NULL AND e.index_data::jsonb->>'kind'='model_delta' ORDER BY e.seq");
        let mut query = db.prepare(Sql::new(
            "historical stream cache meters",
            &sqlite,
            &postgres,
        ))?;
        let mut rows = query.query([id])?;
        while let Some(row) = rows.next()? {
            let attempt: String = row.get(0)?;
            let raw: Option<String> = row.get(1)?;
            if let (Some((_, merged)), Some(raw)) = (streams.get_mut(&attempt), raw) {
                super::merge(merged, &serde_json::from_str(&raw)?);
            }
        }
        for (_, (provider, merged)) in streams {
            let raw = if matches!(provider.as_str(), "gemini" | "vertex_gemini") {
                serde_json::json!({"usageMetadata": merged})
            } else {
                serde_json::json!({"usage": merged})
            };
            add(usage, &reported(&provider, &raw));
        }
    }
    let (sqlite_owner, postgres_owner) = scope.imported();
    let sqlite = format!("SELECT status,json_extract(projection,'$.cache'),json_extract(payload,'$.model.provider'),CASE WHEN json_extract(projection,'$.cache') IS NULL THEN json_object('usage',json_extract(payload,'$.response.usage'),'usageMetadata',json_extract(payload,'$.response.usageMetadata')) END FROM imported_attempt_usage WHERE {sqlite_owner}");
    let postgres = format!("SELECT status,(projection::jsonb->'cache')::text,NULL::text,CASE WHEN projection::jsonb->'cache' IS NULL THEN payload END FROM imported_attempt_usage WHERE {postgres_owner}");
    let mut query = db.prepare(Sql::new("imported cache meters", &sqlite, &postgres))?;
    let mut rows = query.query([id])?;
    while let Some(row) = rows.next()? {
        let status: String = row.get(0)?;
        let cache: Option<String> = row.get(1)?;
        let provider: Option<String> = row.get(2)?;
        let raw: Option<String> = row.get(3)?;
        let cache = if status == "requesting" {
            ReportedCacheUsage::default()
        } else if let Some(cache) = cache {
            serde_json::from_str(&cache)?
        } else {
            let raw: Value = raw.map(|value| serde_json::from_str(&value))
                .transpose()?.unwrap_or(Value::Null);
            if db.is_postgres() {
                reported(raw["model"]["provider"].as_str().unwrap_or(""), &raw["response"])
            } else {
                reported(provider.as_deref().unwrap_or(""), &raw)
            }
        };
        add(usage, &cache);
    }
    if scope != UsageScope::Run {
        for retired in crate::purge::retired_usage(db, scope, id)? {
            sum(
                &mut usage.known_cache_read_tokens,
                retired.known_cache_read_tokens,
            );
            sum(
                &mut usage.known_cache_write_tokens,
                retired.known_cache_write_tokens,
            );
            // Legacy retired receipts have no remaining attempt ledger. Preserve
            // that missing coverage rather than assigning a fabricated count.
            usage.cache_read_unknown_attempt_count = usage
                .cache_read_unknown_attempt_count
                .zip(retired.cache_read_unknown_attempt_count)
                .map(|(a, b)| a.saturating_add(b));
            usage.cache_write_unknown_attempt_count = usage
                .cache_write_unknown_attempt_count
                .zip(retired.cache_write_unknown_attempt_count)
                .map(|(a, b)| a.saturating_add(b));
        }
    }
    Ok(())
}
fn sum(target: &mut Option<u64>, value: Option<u64>) {
    if let Some(value) = value {
        *target = Some(target.unwrap_or(0).saturating_add(value));
    }
}
fn add(usage: &mut UsageSummary, cache: &ReportedCacheUsage) {
    sum(&mut usage.known_cache_read_tokens, cache.read_tokens);
    sum(&mut usage.known_cache_write_tokens, cache.write_tokens);
    if cache.read_tokens.is_none() {
        usage.cache_read_unknown_attempt_count = usage
            .cache_read_unknown_attempt_count
            .map(|v| v.saturating_add(1));
    }
    if cache.write_tokens.is_none() {
        usage.cache_write_unknown_attempt_count = usage
            .cache_write_unknown_attempt_count
            .map(|v| v.saturating_add(1));
    }
}
