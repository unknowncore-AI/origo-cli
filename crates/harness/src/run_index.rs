//! A live directory of Runs. Context and native histories are loaded only when
//! opening a Run; creation order gives pagination a stable continuation point.
mod research_bindings;
mod history;
mod observation;
mod tool_history;
use crate::{Harness, HarnessError, Result};
use aros_protocol::*;
use aros_storage::{Cell, Sql};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde::{Deserialize, Serialize};

#[derive(Deserialize, Serialize)]
struct Cursor {
    created_at: String,
    run_id: String,
}

// These rows contain only directory fields. Tool schemas, credentials, native
// options and unused fallback models never leave the database for a list read.
fn entry(row: aros_storage::Row) -> Result<RunIndexEntry> {
    let domain: Option<String> = row.get(2)?;
    let mut domain: DomainRef = domain
        .map(|body| serde_json::from_str(&body))
        .transpose()?
        .unwrap_or_default();
    if row.get::<_, Option<String>>(15)?.is_some() {
        domain.kind = DomainKind::ResearchTask;
    }
    let title = if domain.kind == DomainKind::ResearchTask {
        None
    } else {
        row.get(14)?
    };
    let error: Option<String> = row.get(5)?;
    let model: Option<String> = row.get(13)?;
    Ok(RunIndexEntry {
        run_id: row.get(0)?,
        scope: serde_json::from_str(&row.get::<_, String>(1)?)?,
        domain,
        status: serde_json::from_value(serde_json::Value::String(row.get(3)?))?,
        waiting_reason: row.get(4)?,
        error: error.map(|body| serde_json::from_str(&body)).transpose()?,
        revision: row.get(6)?,
        turn_count: row.get(7)?,
        created_at: row.get(8)?,
        updated_at: row.get(9)?,
        last_event_seq: row.get(10)?,
        context_version: row.get(11)?,
        model: RunIndexModel {
            provider: row.get::<_, Option<String>>(12)?.unwrap_or_else(|| ModelConfig::default().provider),
            model: model.ok_or_else(|| HarnessError::Configuration("selected model route is absent".into()))?,
        },
        title,
    })
}

const SQLITE_MODEL: &str = "CASE WHEN COALESCE(json_extract(r.snapshot,'$.model_index'),0)=0 THEN '$.spec.model' ELSE '$.spec.fallback_models['||(json_extract(r.snapshot,'$.model_index')-1)||']' END";
const POSTGRES_MODEL: &str = "CASE WHEN COALESCE((r.snapshot::jsonb->>'model_index')::integer,0)=0 THEN r.snapshot::jsonb#>'{spec,model}' ELSE (r.snapshot::jsonb#>'{spec,fallback_models}')->((r.snapshot::jsonb->>'model_index')::integer-1) END";

fn directory_queries() -> (String, String) {
    let sqlite = format!("SELECT r.run_id,json_extract(r.snapshot,'$.spec.scope'),json_extract(r.snapshot,'$.spec.domain'),\
        json_extract(r.snapshot,'$.status'),json_extract(r.snapshot,'$.waiting_reason'),json_extract(r.snapshot,'$.error'),\
        json_extract(r.snapshot,'$.revision'),json_extract(r.snapshot,'$.turn_count'),json_extract(r.snapshot,'$.created_at'),\
        json_extract(r.snapshot,'$.updated_at'),(SELECT COALESCE(MAX(seq),0) FROM events WHERE run_id=r.run_id),\
        COALESCE(json_extract(r.snapshot,'$.context_version'),0),json_extract(r.snapshot,({SQLITE_MODEL})||'.provider'),\
        json_extract(r.snapshot,({SQLITE_MODEL})||'.model'),d.title,b.owner \
        FROM runs r LEFT JOIN run_directory d ON d.run_id=r.run_id LEFT JOIN research_run_bindings b ON b.run_id=r.run_id WHERE 1=1");
    let postgres = format!("SELECT r.run_id,(r.snapshot::jsonb->'spec'->'scope')::text,(r.snapshot::jsonb->'spec'->'domain')::text,\
        r.snapshot::jsonb->>'status',r.snapshot::jsonb->>'waiting_reason',r.snapshot::jsonb->>'error',\
        (r.snapshot::jsonb->>'revision')::bigint,(r.snapshot::jsonb->>'turn_count')::bigint,r.snapshot::jsonb->>'created_at',\
        r.snapshot::jsonb->>'updated_at',(SELECT COALESCE(MAX(seq),0) FROM events WHERE run_id=r.run_id),\
        COALESCE((r.snapshot::jsonb->>'context_version')::bigint,0),({POSTGRES_MODEL})->>'provider',\
        ({POSTGRES_MODEL})->>'model',d.title,b.owner \
        FROM runs r LEFT JOIN run_directory d ON d.run_id=r.run_id LEFT JOIN research_run_bindings b ON b.run_id=r.run_id WHERE 1=1");
    (sqlite, postgres)
}

const CREATED_SQLITE: &str = "json_extract(r.snapshot,'$.created_at')";
const CREATED_POSTGRES: &str = "(r.snapshot::jsonb->>'created_at')";

impl Harness {
    /// Continue after a visible directory item without loading its history.
    /// Project views reuse this cursor after checking current Session ownership.
    pub fn run_index_cursor(entry: &RunIndexEntry) -> Result<String> {
        Ok(URL_SAFE_NO_PAD.encode(serde_json::to_vec(&Cursor {
            created_at: entry.created_at.clone(), run_id: entry.run_id.clone(),
        })?))
    }

    /// Newest-created first, with run_id breaking ties. Status changes do not
    /// move an existing Run between pages. Filters describe current state, not
    /// an immutable snapshot of every Run at the first request's time.
    pub fn run_index(&self, query: &RunIndexQuery) -> Result<RunIndexPage> {
        let limit = query.limit.unwrap_or(100);
        if !(1..=1000).contains(&limit) {
            return Err(HarnessError::InvalidRequest("Run page limit must be between 1 and 1000".into()));
        }
        let cursor = query.cursor.as_ref().map(|encoded| {
            URL_SAFE_NO_PAD.decode(encoded)
                .ok().and_then(|bytes| serde_json::from_slice::<Cursor>(&bytes).ok())
                .ok_or_else(|| HarnessError::InvalidRequest("invalid Run page cursor".into()))
        }).transpose()?;
        let (mut sqlite, mut postgres) = directory_queries();
        let mut parameters = Vec::new();
        if let Some(cursor) = cursor {
            parameters.push(Cell::Text(cursor.created_at));
            parameters.push(Cell::Text(cursor.run_id));
            sqlite.push_str(&format!(" AND ({CREATED_SQLITE},r.run_id)<(?1,?2)"));
            postgres.push_str(&format!(" AND ({CREATED_POSTGRES},r.run_id)<($1,$2)"));
        }
        let status = query.status.map(|value| value.as_str().to_owned());
        let domain_kind = query.domain_kind.map(|value| value.as_str().to_owned());
        for (value, sqlite_field, postgres_field) in [
            (query.session_id.as_ref(), "json_extract(r.snapshot,'$.spec.domain.session_id')", "(r.snapshot::jsonb#>>'{spec,domain,session_id}')"),
            (query.project_id.as_ref(), "json_extract(r.snapshot,'$.spec.scope.project_id')", "(r.snapshot::jsonb#>>'{spec,scope,project_id}')"),
            (status.as_ref(), "json_extract(r.snapshot,'$.status')", "(r.snapshot::jsonb->>'status')"),
            (domain_kind.as_ref(), "CASE WHEN b.run_id IS NOT NULL THEN 'research_task' ELSE COALESCE(json_extract(r.snapshot,'$.spec.domain.kind'),'standalone') END", "CASE WHEN b.run_id IS NOT NULL THEN 'research_task' ELSE COALESCE(r.snapshot::jsonb#>>'{spec,domain,kind}','standalone') END"),
        ] {
            if let Some(value) = value {
                parameters.push(Cell::Text(value.clone()));
                sqlite.push_str(&format!(" AND {sqlite_field}=?{}", parameters.len()));
                postgres.push_str(&format!(" AND {postgres_field}=${}", parameters.len()));
            }
        }
        parameters.push(Cell::Integer(i64::from(limit) + 1));
        sqlite.push_str(&format!(" ORDER BY {CREATED_SQLITE} DESC,r.run_id DESC LIMIT ?{}", parameters.len()));
        postgres.push_str(&format!(" ORDER BY {CREATED_POSTGRES} DESC,r.run_id DESC LIMIT ${}", parameters.len()));
        let rows = {
            let db = self.inner.store.reader()?;
            db.query(Sql::new("Run directory page", &sqlite, &postgres), parameters)?
        };
        let has_more = rows.len() > limit as usize;
        let items = rows.into_iter().take(limit as usize).map(entry).collect::<Result<Vec<_>>>()?;
        let next_cursor = if has_more {
            let last = items.last().expect("a nonempty page precedes more results");
            Some(Self::run_index_cursor(last)?)
        } else { None };
        Ok(RunIndexPage { items, next_cursor })
    }
}
