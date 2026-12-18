//! Recent authored work, separate from full context and provider stream reads.
use super::{directory_queries, entry};
use crate::{Harness, HarnessError, Result};
use aros_protocol::{RunEvent, RunEventKind, RunHistoryPage};
use aros_storage::{params, OptionalExtension, Sql};

// Each kind seeks through the existing events_by_kind index. Limiting each
// branch before merging avoids walking older work or a long model_delta tail.
const KINDS: &[RunEventKind] = &[
    RunEventKind::StatusChanged, RunEventKind::InputReceived,
    RunEventKind::TurnStarted, RunEventKind::MessageAdded,
    RunEventKind::ToolStarted, RunEventKind::ToolCompleted,
    RunEventKind::UsageRecorded, RunEventKind::Completed, RunEventKind::Failed,
    RunEventKind::ModelAttemptFailed, RunEventKind::ModelChanged,
    RunEventKind::ToolRequested, RunEventKind::BudgetChanged,
    RunEventKind::ContextPolicyChanged, RunEventKind::BudgetGroupChanged,
    RunEventKind::ExecutionAdmitted, RunEventKind::ModelUpdateRequested,
];

fn candidates(postgres: bool) -> String {
    let (run, before, count, kind) = if postgres {
        ("$1", "$2", "$3", "index_data::jsonb->>'kind'")
    } else {
        ("?1", "?2", "?3", "json_extract(event,'$.kind')")
    };
    let branches = KINDS.iter().map(|value| format!(
        "SELECT seq FROM (SELECT seq FROM events WHERE run_id={run} AND {kind}='{}' AND seq<{before} ORDER BY seq DESC LIMIT {count}) k",
        value.as_str(),
    )).collect::<Vec<_>>().join(" UNION ALL ");
    let bytes = if postgres { "octet_length(e.event)" } else { "length(CAST(e.event AS BLOB))" };
    format!("SELECT page.seq,{bytes} FROM (SELECT seq FROM ({branches}) kinds ORDER BY seq DESC LIMIT {count}) page JOIN events e ON e.run_id={run} AND e.seq=page.seq ORDER BY page.seq DESC")
}

impl Harness {
    /// Newest page first; complete events within a page remain chronological.
    /// One snapshot binds directory metadata, event sizes and payloads together.
    pub fn read_history(&self, id: &str, before_seq: Option<u64>, limit: u32) -> Result<RunHistoryPage> {
        if !(1..=200).contains(&limit) || before_seq == Some(0) {
            return Err(HarnessError::InvalidRequest("history limit must be 1..200 and before_seq positive".into()));
        }
        let mut connection = self.inner.store.reader()?;
        let db = connection.snapshot_transaction()?;
        let (mut sqlite, mut postgres) = directory_queries();
        sqlite.push_str(" AND r.run_id=?1");
        postgres.push_str(" AND r.run_id=$1");
        let mut rows = db.query(Sql::new("history Run metadata", &sqlite, &postgres), [id])?;
        let run = entry(rows.pop().ok_or_else(|| HarnessError::NotFound(id.into()))?)?;
        let working_directory = db.query_row(Sql::new("history working directory",
            "SELECT json_extract(snapshot,'$.spec.working_directory') FROM runs WHERE run_id=?1",
            "SELECT snapshot::jsonb#>>'{spec,working_directory}' FROM runs WHERE run_id=$1"), [id], |row| row.get(0))?;
        let result = if before_seq.is_none() {
            let body: Option<String> = db.query_row(Sql::new("history legacy saved result",
                "SELECT body FROM run_contexts WHERE run_id=?1 AND kind='result' AND NOT EXISTS(SELECT 1 FROM events WHERE run_id=?1 AND json_extract(event,'$.kind') IN ('message_added','completed'))",
                "SELECT body FROM run_contexts WHERE run_id=$1 AND kind='result' AND NOT EXISTS(SELECT 1 FROM events WHERE run_id=$1 AND index_data::jsonb->>'kind' IN ('message_added','completed'))"),
                [id], |row| row.get(0)).optional()?;
            body.map(|value| serde_json::from_str(&value)).transpose()?.flatten()
        } else { None };
        let before = before_seq.unwrap_or(u64::MAX).min(run.last_event_seq.saturating_add(1));
        let sizes = db.query(Sql::new("recent history candidates", &candidates(false), &candidates(true)),
            params![id, before, i64::from(limit) + 1])?;
        let mut sequences = Vec::new();
        let mut bytes = 0_u64;
        for row in &sizes {
            let size: u64 = row.get(1)?;
            if sequences.len() == limit as usize || (!sequences.is_empty() && bytes.saturating_add(size) > 1024 * 1024) { break; }
            sequences.push(row.get::<_, u64>(0)?);
            bytes = bytes.saturating_add(size);
        }
        let next_before_seq = (sequences.len() < sizes.len()).then(|| *sequences.last().expect("nonempty history page"));
        let mut events = Vec::<RunEvent>::with_capacity(sequences.len());
        if !sequences.is_empty() {
            // Sequences came from the database, not from user-provided SQL.
            let keys = sequences.iter().map(u64::to_string).collect::<Vec<_>>().join(",");
            let sqlite = format!("SELECT event FROM events WHERE run_id=?1 AND seq IN ({keys}) ORDER BY seq");
            let postgres = format!("SELECT event FROM events WHERE run_id=$1 AND seq IN ({keys}) ORDER BY seq");
            for row in db.query(Sql::new("history page payloads", &sqlite, &postgres), [id])? {
                events.push(serde_json::from_str(&row.get::<_, String>(0)?)?);
            }
        }
        let leading_turn = if let Some(first) = events.first().filter(|e| e.kind != RunEventKind::TurnStarted) {
            db.query_row(Sql::new("history leading turn",
                "SELECT event FROM events WHERE run_id=?1 AND json_extract(event,'$.kind')='turn_started' AND seq<?2 ORDER BY seq DESC LIMIT 1",
                "SELECT event FROM events WHERE run_id=$1 AND index_data::jsonb->>'kind'='turn_started' AND seq<$2 ORDER BY seq DESC LIMIT 1"),
                params![id, first.seq], |row| row.get::<_, String>(0))
                .optional()?.map(|value| serde_json::from_str(&value)).transpose()?
        } else { None };
        let tools = super::tool_history::page_tools(&db, id, &events)?;
        db.commit()?;
        Ok(RunHistoryPage { run, events, next_before_seq, leading_turn, working_directory, result,
            tools: (!tools.is_empty()).then_some(tools) })
    }
}
