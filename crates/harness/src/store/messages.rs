//! Ordered native messages share the owning Run transaction. Appending a tool
//! result or model reply never rewrites the preceding conversation.
use crate::Result;
use aros_protocol::Message;
use aros_storage::{params, Connection, OptionalExtension, Sql};

const INSERT: Sql<'static> = Sql::new(
    "append native message",
    "INSERT INTO run_messages(run_id,ordinal,body,index_data) VALUES(?1,?2,?3,?4)",
    "INSERT INTO run_messages(run_id,ordinal,body,index_data) VALUES($1,$2,$3,$4)",
);

pub(crate) struct PreparedMessage {
    ordinal: u64,
    body: String,
    index: String,
}

impl PreparedMessage {
    pub(crate) fn new(ordinal: usize, message: &Message) -> Result<Self> {
        Ok(Self {
            ordinal: ordinal as u64,
            body: serde_json::to_string(message)?,
            index: crate::store::content_index::message(message)?,
        })
    }
}

pub(crate) fn upsert(db: &Connection, id: &str, messages: &[PreparedMessage]) -> Result<()> {
    if messages.is_empty() { return Ok(()); }
    let mut statement = db.prepare(Sql::new("persist prepared native input",
        "INSERT INTO run_messages(run_id,ordinal,body,index_data) VALUES(?1,?2,?3,?4) ON CONFLICT(run_id,ordinal) DO UPDATE SET body=excluded.body,index_data=excluded.index_data",
        "INSERT INTO run_messages(run_id,ordinal,body,index_data) VALUES($1,$2,$3,$4) ON CONFLICT(run_id,ordinal) DO UPDATE SET body=excluded.body,index_data=excluded.index_data"))?;
    for message in messages {
        statement.execute(params![id, message.ordinal, message.body, message.index])?;
    }
    Ok(())
}

pub(crate) fn append(db: &Connection, id: &str, messages: &[Message]) -> Result<()> {
    if messages.is_empty() {
        return Ok(());
    }
    let next: u64 = db.query_row(
        Sql::new(
            "next native message ordinal",
            "SELECT COALESCE(MAX(ordinal)+1,0) FROM run_messages WHERE run_id=?1",
            "SELECT COALESCE(MAX(ordinal)+1,0) FROM run_messages WHERE run_id=$1",
        ),
        [id],
        |r| r.get(0),
    )?;
    let mut insert = db.prepare(INSERT)?;
    for (offset, message) in messages.iter().enumerate() {
        insert.execute(params![
            id,
            next + offset as u64,
            serde_json::to_string(message)?,
            crate::store::content_index::message(message)?
        ])?;
    }
    Ok(())
}

pub(crate) fn replace(db: &Connection, id: &str, messages: &[Message]) -> Result<()> {
    db.execute(
        Sql::new(
            "replace active native messages",
            "DELETE FROM run_messages WHERE run_id=?1",
            "DELETE FROM run_messages WHERE run_id=$1",
        ),
        [id],
    )?;
    append(db, id, messages)
}

/// Return only this answer's final message and contiguous native partials. Raw
/// JSON is decoded after the shared connection lock has been released.
pub(crate) fn completion_tail(db: &Connection, id: &str) -> Result<Vec<String>> {
    let last: Option<(u64, String)> = db.query_row(Sql::new("latest native message",
        "SELECT ordinal,body FROM run_messages WHERE run_id=?1 ORDER BY ordinal DESC LIMIT 1",
        "SELECT ordinal,body FROM run_messages WHERE run_id=$1 ORDER BY ordinal DESC LIMIT 1"),
        [id], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
    let Some((mut before, last)) = last else {
        return Ok(vec![]);
    };
    let mut messages = vec![last];
    while let Some((ordinal, _, Some(body))) = prior_partial(db, id, before)? {
        let message: Message = serde_json::from_str(&body)?;
        if !crate::output_continuation::runtime_instruction(&message) {
            messages.push(body);
        }
        before = ordinal;
    }
    messages.reverse();
    Ok(messages)
}

// Inspect one preceding message by its indexed ordinal. Unrelated tool/user or
// complete assistant bodies never leave SQL simply to find the answer boundary.
fn prior_partial(
    db: &Connection,
    id: &str,
    before: u64,
) -> Result<Option<(u64, String, Option<String>)>> {
    Ok(db.query_row(Sql::new("previous partial native message",
        "SELECT ordinal,json_extract(body,'$.role'),CASE WHEN (json_extract(body,'$.role')='assistant' AND json_type(body,'$.provider_extensions._aros_output_continuation') IS NOT NULL) OR (json_extract(body,'$.role')='user' AND json_extract(body,'$.provider_extensions.aros.observation') IN ('output_continuation','run_finalization')) THEN body END FROM run_messages WHERE run_id=?1 AND ordinal<?2 ORDER BY ordinal DESC LIMIT 1",
        "SELECT ordinal,index_data::jsonb->>'role',CASE WHEN (index_data::jsonb->>'role'='assistant' AND index_data::jsonb#>'{provider_extensions,_aros_output_continuation}' IS NOT NULL) OR (index_data::jsonb->>'role'='user' AND index_data::jsonb#>>'{provider_extensions,aros,observation}' IN ('output_continuation','run_finalization')) THEN body END FROM run_messages WHERE run_id=$1 AND ordinal<$2 ORDER BY ordinal DESC LIMIT 1"),
        params![id,before], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?)
}

pub(crate) fn partial_tail(db: &Connection, id: &str) -> Result<Vec<Message>> {
    let mut before: u64 = db.query_row(
        Sql::new(
            "native message end",
            "SELECT COALESCE(MAX(ordinal)+1,0) FROM run_messages WHERE run_id=?1",
            "SELECT COALESCE(MAX(ordinal)+1,0) FROM run_messages WHERE run_id=$1",
        ),
        [id],
        |r| r.get(0),
    )?;
    let mut trailing_tools = true;
    let mut messages = Vec::new();
    while let Some((ordinal, role, body)) = prior_partial(db, id, before)? {
        before = ordinal;
        if trailing_tools && role == "tool" {
            continue;
        }
        let Some(body) = body else {
            break;
        };
        let message: Message = serde_json::from_str(&body)?;
        if crate::output_continuation::runtime_instruction(&message) {
            continue;
        }
        trailing_tools = false;
        messages.push(message);
    }
    messages.reverse();
    Ok(messages)
}

pub(crate) const UPGRADE: Sql<'static> = Sql::new(
    "normalize native messages",
    r#"INSERT INTO run_messages(run_id,ordinal,body)
         SELECT c.run_id,j.key,j.value FROM run_contexts c,json_each(c.body) j WHERE c.kind='messages';
       DELETE FROM run_contexts WHERE kind='messages';
       UPDATE harness_meta SET value='3' WHERE key='schema_version';"#,
    r#"INSERT INTO run_messages(run_id,ordinal,body)
         SELECT c.run_id,j.ordinal-1,j.body::text FROM run_contexts c,
           jsonb_array_elements(c.body::jsonb) WITH ORDINALITY j(body,ordinal) WHERE c.kind='messages';
       DELETE FROM run_contexts WHERE kind='messages';
       UPDATE harness_meta SET value='3' WHERE key='schema_version';"#,
);

// Concatenate already valid message JSON, preserving the ordered representation
// without parsing the entire conversation inside the shared connection lock.
pub(crate) const VIEW: Sql<'static> = Sql::new(
    "native context snapshot view",
    r#"DROP VIEW IF EXISTS run_snapshot_parts;
       CREATE VIEW run_snapshot_parts AS SELECT r.run_id,r.snapshot,r.rowid AS row_order,
         i.body AS initial_messages,
         COALESCE((SELECT '['||group_concat(body,',')||']' FROM
           (SELECT body FROM run_messages WHERE run_id=r.run_id ORDER BY ordinal)), '[]') AS messages,
         f.body AS result FROM runs r
         LEFT JOIN run_contexts i ON i.run_id=r.run_id AND i.kind='initial'
         LEFT JOIN run_contexts f ON f.run_id=r.run_id AND f.kind='result';"#,
    r#"CREATE OR REPLACE VIEW run_snapshot_parts AS SELECT r.run_id,r.snapshot,r.row_order,
         i.body AS initial_messages,
         COALESCE((SELECT '['||string_agg(body,',' ORDER BY ordinal)||']' FROM run_messages WHERE run_id=r.run_id),'[]') AS messages,
         f.body AS result FROM runs r
         LEFT JOIN run_contexts i ON i.run_id=r.run_id AND i.kind='initial'
         LEFT JOIN run_contexts f ON f.run_id=r.run_id AND f.kind='result';"#,
);
