use super::{directory_queries, entry, POSTGRES_MODEL, SQLITE_MODEL};
use crate::{Harness, HarnessError, Result};
use aros_protocol::{ContentBlock, MessageRole, RunObservation, RunObservationMessage, RunObservationModel, ToolCall};
use aros_storage::{params, Connection, Sql};
use serde::Deserialize;
use std::collections::HashSet;

const MESSAGES: Sql<'static> = Sql::new(
    "Run observation messages",
    r#"SELECT json_extract(m.body,'$.message_id'),json_extract(m.body,'$.role'),
        (SELECT json_group_array(json(value)) FROM (
            SELECT p.value FROM json_each(m.body,'$.content') p
            WHERE json_extract(p.value,'$.type') NOT IN ('text','native') OR (
                json_extract(p.value,'$.type')='text' AND json_extract(m.body,'$.role')='assistant'
                AND json_extract(m.body,'$.message_id') NOT IN (SELECT value FROM json_each(?2)))
            ORDER BY CAST(p.key AS INTEGER))),
        json_extract(m.body,'$.tool_calls'),json_extract(m.body,'$.tool_call_id')
        FROM run_messages m WHERE m.run_id=?1 ORDER BY m.ordinal"#,
    r#"SELECT ordinal,body FROM run_messages
        WHERE run_id=$1 AND ordinal>$2 ORDER BY ordinal LIMIT 64"#,
);

#[derive(Deserialize)]
struct MessageIdentity {
    message_id: String,
}

#[derive(Deserialize)]
struct StoredObservationMessage {
    message_id: String,
    role: MessageRole,
    content: Vec<ContentBlock>,
    #[serde(default)]
    tool_calls: Vec<ToolCall>,
    #[serde(default)]
    tool_call_id: Option<String>,
}

fn postgres_messages(db: &Connection, id: &str, initial: &[String]) -> Result<Vec<RunObservationMessage>> {
    let initial: HashSet<&str> = initial.iter().map(String::as_str).collect();
    let mut after = -1_i64;
    let mut messages = Vec::new();
    loop {
        let rows = db.query(MESSAGES, params![id, after])?;
        if rows.is_empty() { break; }
        for row in rows {
            after = row.get(0)?;
            let mut message: StoredObservationMessage = serde_json::from_str(&row.get::<_, String>(1)?)?;
            let include_text = message.role == MessageRole::Assistant
                && !initial.contains(message.message_id.as_str());
            message.content.retain(|block| match block {
                ContentBlock::Native { .. } => false,
                ContentBlock::Text { .. } => include_text,
                _ => true,
            });
            messages.push(RunObservationMessage {
                message_id: message.message_id,
                role: message.role,
                content: message.content,
                tool_calls: message.tool_calls,
                tool_call_id: message.tool_call_id,
            });
        }
    }
    Ok(messages)
}

fn context_queries() -> (String, String) {
    let sqlite = format!(
        r#"SELECT json_extract(r.snapshot,'$.context_source_ref'),
        json_extract(r.snapshot,({SQLITE_MODEL})||'.base_url'),
        CASE WHEN i.body IS NOT NULL THEN
            (SELECT json_group_array(json_extract(value,'$.message_id')) FROM json_each(i.body)) END,
        f.body,
        (SELECT CASE WHEN a.status='requesting' OR (a.status IN ('failed','cancelled') AND EXISTS(
            SELECT 1 FROM events d WHERE d.run_id=e.run_id AND d.seq>e.seq
                AND json_extract(d.event,'$.kind')='model_delta'
                AND json_extract(d.event,'$.data.attempt_id')=a.attempt_id)) THEN e.seq-1 END
            FROM events e JOIN model_attempts a ON a.attempt_id=json_extract(e.event,'$.data.attempt_id')
            WHERE e.run_id=r.run_id AND json_extract(e.event,'$.kind')='turn_started'
            ORDER BY e.seq DESC LIMIT 1)
        FROM runs r LEFT JOIN run_contexts i ON i.run_id=r.run_id AND i.kind='initial'
            LEFT JOIN run_contexts f ON f.run_id=r.run_id AND f.kind='result' WHERE r.run_id=?1"#
    );
    let postgres = format!(
        r#"SELECT r.snapshot::jsonb->>'context_source_ref',
        ({POSTGRES_MODEL})->>'base_url',
        i.body,
        f.body,
        (SELECT CASE WHEN a.status='requesting' OR (a.status IN ('failed','cancelled') AND EXISTS(
            SELECT 1 FROM events d WHERE d.run_id=e.run_id AND d.seq>e.seq
                AND d.index_data::jsonb->>'kind'='model_delta'
                AND d.index_data::jsonb#>>'{{data,attempt_id}}'=a.attempt_id)) THEN e.seq-1 END
            FROM events e JOIN model_attempts a ON a.attempt_id=e.index_data::jsonb#>>'{{data,attempt_id}}'
            WHERE e.run_id=r.run_id AND e.index_data::jsonb->>'kind'='turn_started'
            ORDER BY e.seq DESC LIMIT 1)
        FROM runs r LEFT JOIN run_contexts i ON i.run_id=r.run_id AND i.kind='initial'
            LEFT JOIN run_contexts f ON f.run_id=r.run_id AND f.kind='result' WHERE r.run_id=$1"#
    );
    (sqlite, postgres)
}

impl Harness {
    pub fn read_observation(&self, id: &str) -> Result<RunObservation> {
        let mut connection = self.inner.store.reader()?;
        let postgres_backend = connection.is_postgres();
        let db = connection.snapshot_transaction()?;
        let (mut sqlite, mut postgres) = directory_queries();
        sqlite.push_str(" AND r.run_id=?1");
        postgres.push_str(" AND r.run_id=$1");
        let mut rows = db.query(
            Sql::new("Run observation metadata", &sqlite, &postgres),
            [id],
        )?;
        let run = entry(
            rows.pop()
                .ok_or_else(|| HarnessError::NotFound(id.into()))?,
        )?;
        let (sqlite, postgres) = context_queries();
        let (context_source_ref, base_url, initial, result, stream_after_seq): (
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<u64>,
        ) = db.query_row(
            Sql::new("Run observation context", &sqlite, &postgres),
            [id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )?;
        let required = |value: Option<String>| {
            value.ok_or_else(|| {
                HarnessError::Configuration("Run context is missing from storage".into())
            })
        };
        let initial = required(initial)?;
        let result = required(result)?;
        let initial_message_ids = if postgres_backend {
            serde_json::from_str::<Vec<MessageIdentity>>(&initial)?
                .into_iter().map(|message| message.message_id).collect()
        } else {
            serde_json::from_str::<Vec<String>>(&initial)?
        };
        let messages = if postgres_backend {
            let messages = postgres_messages(&db, id, &initial_message_ids)?;
            db.commit()?;
            drop(connection);
            messages
        } else {
            let rows = db.query(MESSAGES, params![id, initial])?;
            db.commit()?;
            drop(connection);
            rows.into_iter().map(|row| {
                let calls: Option<String> = row.get(3)?;
                Ok(RunObservationMessage {
                    message_id: row.get(0)?,
                    role: serde_json::from_value(serde_json::Value::String(row.get(1)?))?,
                    content: serde_json::from_str(&row.get::<_, String>(2)?)?,
                    tool_calls: calls.map(|body| serde_json::from_str(&body))
                        .transpose()?.unwrap_or_default(),
                    tool_call_id: row.get(4)?,
                })
            }).collect::<Result<_>>()?
        };
        Ok(RunObservation {
            run_id: run.run_id,
            scope: run.scope,
            status: run.status,
            waiting_reason: run.waiting_reason,
            revision: run.revision,
            turn_count: run.turn_count,
            created_at: run.created_at,
            updated_at: run.updated_at,
            last_event_seq: run.last_event_seq,
            context_version: run.context_version,
            context_source_ref,
            stream_after_seq,
            model: RunObservationModel {
                provider: run.model.provider,
                model: run.model.model,
                base_url,
            },
            initial_message_ids,
            messages,
            result: serde_json::from_str(&result)?,
            error: run.error,
        })
    }
}
