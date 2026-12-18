//! Large Run context is independent of small control/configuration state.
//! Both remain in the same owning transaction; public snapshots join them in
//! one SQL read so status/revision, context and the durable cursor agree.
use super::{decode_snapshot, queries};
use crate::{HarnessError, Result};
use aros_protocol::{Message, RunResult, RunSnapshot, RunSpec};
use aros_storage::{params, Connection, Sql, Transaction};

#[derive(Clone, PartialEq)]
pub(crate) struct Context {
    initial: Vec<Message>,
    messages: Vec<Message>,
    result: Option<RunResult>,
}
impl Context {
    pub fn of(snapshot: &RunSnapshot) -> Self {
        Self {
            initial: snapshot.spec.messages.clone(),
            messages: snapshot.messages.clone(),
            result: snapshot.result.clone(),
        }
    }
}

// Exhaustive field patterns make new protocol fields an explicit storage choice.
// No large message/result is cloned or serialized into the state row.
pub(crate) fn state(snapshot: &RunSnapshot) -> RunSnapshot {
    let RunSnapshot {
        spec,
        status,
        waiting_reason,
        revision,
        turn_count,
        messages: _,
        result: _,
        error,
        created_at,
        updated_at,
        last_event_seq,
        model_index,
        context_version,
        context_source_ref,
        stream_after_seq,
        finalization,
        pending_model_update,
    } = snapshot;
    let RunSpec {
        run_id,
        scope,
        domain,
        model,
        messages: _,
        tools,
        allowed_tools,
        budget,
        workspace_root,
        external_tools,
        fallback_models,
        recovery,
        budget_group_id,
        working_directory,
        finalization: policy,
        context_policy,
        write_scope,
        execution_target,
    } = spec;
    RunSnapshot {
        spec: RunSpec {
            run_id: run_id.clone(),
            scope: scope.clone(),
            domain: domain.clone(),
            model: model.clone(),
            messages: vec![],
            tools: tools.clone(),
            allowed_tools: allowed_tools.clone(),
            budget: budget.clone(),
            workspace_root: workspace_root.clone(),
            external_tools: external_tools.clone(),
            fallback_models: fallback_models.clone(),
            recovery: recovery.clone(),
            budget_group_id: budget_group_id.clone(),
            working_directory: working_directory.clone(),
            finalization: policy.clone(),
            context_policy: context_policy.clone(),
            write_scope: write_scope.clone(),
            execution_target: execution_target.clone(),
        },
        status: *status,
        waiting_reason: waiting_reason.clone(),
        revision: *revision,
        turn_count: *turn_count,
        messages: vec![],
        result: None,
        error: error.clone(),
        created_at: created_at.clone(),
        updated_at: updated_at.clone(),
        last_event_seq: *last_event_seq,
        model_index: *model_index,
        context_version: *context_version,
        context_source_ref: context_source_ref.clone(),
        stream_after_seq: *stream_after_seq,
        finalization: finalization.clone(),
        pending_model_update: pending_model_update.clone(),
    }
}

pub(crate) type SnapshotRow = (
    String,
    u64,
    Option<u64>,
    Option<String>,
    Option<String>,
    Option<String>,
);
pub(crate) fn row(row: &aros_storage::Row) -> aros_storage::Result<SnapshotRow> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
    ))
}
pub(crate) fn decode(
    (body, seq, stream_after, initial, messages, result): SnapshotRow,
) -> Result<RunSnapshot> {
    let mut snapshot = decode_snapshot(&body, seq)?;
    let required = |value: Option<String>| {
        value.ok_or_else(|| {
            HarnessError::Configuration("Run context is missing from the owning ledger".into())
        })
    };
    snapshot.spec.messages = serde_json::from_str(&required(initial)?)?;
    snapshot.messages = serde_json::from_str(&required(messages)?)?;
    snapshot.result = serde_json::from_str(&required(result)?)?;
    snapshot.stream_after_seq = stream_after;
    Ok(snapshot)
}

pub(crate) fn save_state(tx: &Transaction<'_>, snapshot: &RunSnapshot) -> Result<Vec<String>> {
    tx.execute(
        queries::UPDATE_SNAPSHOT,
        params![
            snapshot.spec.run_id,
            serde_json::to_string(&state(snapshot))?
        ],
    )?;
    crate::budgets::terminal_reservation(tx, snapshot)
}

/// Append committed messages without decoding or copying the existing native
/// context in Rust. The caller owns the same transaction as the corresponding
/// turn/tool/input records, usage and durable events.
pub(crate) fn append(tx: &Transaction<'_>, id: &str, messages: &[Message]) -> Result<()> {
    if messages.is_empty() {
        return Ok(());
    }
    super::messages::append(tx, id, messages)?;
    if let Some(title) = super::directory::title(messages) {
        super::directory::save(tx, id, Some(title))?;
    }
    Ok(())
}
pub(crate) fn insert(tx: &Transaction<'_>, snapshot: &RunSnapshot) -> Result<()> {
    tx.execute(
        queries::INSERT_RUN,
        params![
            snapshot.spec.run_id,
            serde_json::to_string(&state(snapshot))?
        ],
    )?;
    save_changed(tx, snapshot, None)
}
pub(crate) fn save_changed(
    tx: &Transaction<'_>,
    snapshot: &RunSnapshot,
    before: Option<&Context>,
) -> Result<()> {
    let write = |kind: &str, body: String| -> Result<()> {
        tx.execute(
            queries::UPSERT_RUN_CONTEXT,
            params![snapshot.spec.run_id, kind, body],
        )?;
        Ok(())
    };
    if before.is_none_or(|old| old.initial != snapshot.spec.messages) {
        write("initial", serde_json::to_string(&snapshot.spec.messages)?)?;
    }
    if before.is_none_or(|old| old.messages != snapshot.messages) {
        super::messages::replace(tx, &snapshot.spec.run_id, &snapshot.messages)?;
    }
    if before.is_none_or(|old| old.result != snapshot.result) {
        write("result", serde_json::to_string(&snapshot.result)?)?;
    }
    if before.is_none_or(|old| super::directory::title(&old.initial)
        .or_else(|| super::directory::title(&old.messages)).is_none()) {
        super::directory::save(tx, &snapshot.spec.run_id,
            super::directory::title(&snapshot.spec.messages)
                .or_else(|| super::directory::title(&snapshot.messages)))?;
    }
    Ok(())
}

pub(crate) fn upgrade(db: &Connection) -> Result<()> {
    let version: String = db.query_row(queries::SCHEMA_VERSION, [], |r| r.get(0))?;
    match version.as_str() {
        "3" | "4" | "5" | "6" | "7" => {},
        "2" => db.execute_batch(super::messages::UPGRADE)?,
        "1" => {
            db.execute_batch(Sql::new("split Run context", SQLITE_UPGRADE, POSTGRES_UPGRADE))?;
            db.execute_batch(super::messages::UPGRADE)?;
        }
        _ => return Err(HarnessError::Configuration(format!("unsupported Harness database schema {version}"))),
    }
    db.execute_batch(super::messages::VIEW)?;
    Ok(())
}

const SQLITE_UPGRADE: &str = r#"
SAVEPOINT split_run_context;
INSERT INTO run_contexts(run_id,kind,body) SELECT run_id,'initial',json_extract(snapshot,'$.spec.messages') FROM runs;
INSERT INTO run_contexts(run_id,kind,body) SELECT run_id,'messages',json_extract(snapshot,'$.messages') FROM runs;
INSERT INTO run_contexts(run_id,kind,body) SELECT run_id,'result',COALESCE(snapshot->'$.result','null') FROM runs;
UPDATE runs SET snapshot=json_set(snapshot,'$.spec.messages',json('[]'),'$.messages',json('[]'),'$.result',json('null'));
UPDATE harness_meta SET value='2' WHERE key='schema_version';
RELEASE split_run_context;
"#;
const POSTGRES_UPGRADE: &str = r#"
SAVEPOINT split_run_context;
INSERT INTO run_contexts(run_id,kind,body) SELECT run_id,'initial',(snapshot::jsonb#>'{spec,messages}')::text FROM runs;
INSERT INTO run_contexts(run_id,kind,body) SELECT run_id,'messages',(snapshot::jsonb->'messages')::text FROM runs;
INSERT INTO run_contexts(run_id,kind,body) SELECT run_id,'result',COALESCE((snapshot::jsonb->'result')::text,'null') FROM runs;
UPDATE runs SET snapshot=jsonb_set(jsonb_set(jsonb_set(snapshot::jsonb,'{spec,messages}','[]'),'{messages}','[]'),'{result}','null')::text;
UPDATE harness_meta SET value='2' WHERE key='schema_version';
RELEASE split_run_context;
"#;
