use crate::{store::queries, usage_scope::UsageScope, Result};
use aros_protocol::{ModelConfig, Usage};
use aros_storage::{Connection, Sql};
use serde_json::{json, Value};

pub(super) struct CostInput {
    pub attempt_id: String,
    pub run_id: Option<String>,
    pub model: Option<ModelConfig>,
    pub raw: Value,
    pub usage: Usage,
    pub started_at: String,
}

pub(super) fn read(db: &Connection, ids: &[&str]) -> Result<Vec<CostInput>> {
    let mut query = db.prepare(queries::COST_CONTEXT)?;
    let mut rows = query.query([serde_json::to_string(ids)?])?;
    let mut inputs = Vec::with_capacity(ids.len());
    while let Some(row) = rows.next()? {
        let attempt_id: String = row.get(0)?;
        let run_id: Option<String> = row.get(1)?;
        let model: Option<ModelConfig> = row
            .get::<_, Option<String>>(2)?
            .map(|value| serde_json::from_str(&value))
            .transpose()?;
        let raw: Option<String> = row.get(3)?;
        let source: Option<String> = row.get(6)?;
        let mut raw = match raw {
            Some(value) => {
                let response: Value = serde_json::from_str(&value)?;
                json!({"usage":response["usage"], "usageMetadata":response["usageMetadata"], "service_tier":response["service_tier"]})
            }
            None if source.as_deref() == Some("stream") && run_id.is_some() => {
                super::stream_counters(
                    db,
                    run_id.as_deref().unwrap(),
                    &attempt_id,
                    model.as_ref().map_or("", |value| value.provider.as_str()),
                )?
            }
            None => Value::Null,
        };
        if let Some(request) = row.get::<_, Option<String>>(8)? {
            if raw.is_null() {
                raw = json!({});
            }
            raw["_request_cache_mode"] = json!(if has_cache_control(&serde_json::from_str(&request)?) { "explicit" } else { "implicit" });
        }
        inputs.push(CostInput {
            attempt_id,
            run_id,
            model,
            raw,
            usage: Usage {
                input_tokens: row.get(4)?,
                output_tokens: row.get(5)?,
                ..Default::default()
            },
            started_at: row.get(7)?,
        });
    }
    Ok(inputs)
}

fn has_cache_control(value: &Value) -> bool {
    match value {
        Value::Object(value) => value.contains_key("cache_control") || value.values().any(has_cache_control),
        Value::Array(value) => value.iter().any(has_cache_control),
        _ => false,
    }
}

pub(super) fn pending_reference(
    db: &Connection,
    scope: UsageScope,
    id: &str,
) -> Result<Vec<(String, String)>> {
    let (sqlite_owner, postgres_owner) = scope.attempts();
    let sqlite = format!("SELECT a.attempt_id FROM attempt_costs c JOIN model_attempts a ON a.attempt_id=c.attempt_id LEFT JOIN turns t ON t.turn_id=a.turn_id WHERE c.reference_usage IS NULL AND a.status!='requesting' AND {sqlite_owner} LIMIT 64");
    let postgres = format!("SELECT a.attempt_id FROM attempt_costs c JOIN model_attempts a ON a.attempt_id=c.attempt_id LEFT JOIN turns t ON t.turn_id=a.turn_id WHERE c.reference_usage IS NULL AND a.status!='requesting' AND {postgres_owner} LIMIT 64");
    let ids = db
        .prepare(Sql::new("pending reference usage", &sqlite, &postgres))?
        .query_map([id], |row| row.get::<_, String>(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    read(db, &ids.iter().map(String::as_str).collect::<Vec<_>>())?
        .into_iter()
        .map(|input| Ok((input.attempt_id, serde_json::to_string(&input.raw)?)))
        .collect()
}
