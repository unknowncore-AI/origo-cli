use super::group_configuration;
use crate::{context_pressure, store::{emit, save_state}, Result};
use aros_protocol::*;
use aros_storage::{params, Connection, OptionalExtension, Sql, Transaction};
use serde_json::{json, Value};

#[cfg(all(test, unix))]
#[path = "../../../storage/tests/support/postgres.rs"]
mod postgres;

#[derive(Clone, Debug, Default)]
pub(crate) struct RequestForecast {
    pub request_tokens: Option<u64>,
    pub input_only: bool,
    pub remaining_closing_tokens: Option<u64>,
    pub closing_tokens: Option<u64>,
    pub last_work_and_answer_tokens: Option<u64>,
}

pub(crate) fn request_forecast(
    snapshot: &RunSnapshot,
    model: &ModelConfig,
    estimate: Option<&context_pressure::ContextEstimate>,
    retry: bool,
    unfinished: bool,
) -> RequestForecast {
    let Some(estimate) = estimate else { return RequestForecast::default() };
    let Some(output) = estimate.observed_output else { return RequestForecast::default() };
    let input = estimate.estimated_input;
    let working = input.saturating_add(output);
    let Some(policy) = snapshot.spec.finalization.as_ref() else {
        return RequestForecast { request_tokens: Some(working), remaining_closing_tokens: Some(0), ..Default::default() };
    };
    let reserve = context_pressure::output_reserve(model, Some(output)).map(|(tokens, _)| tokens);
    let final_output = output.max(reserve.map(|tokens| tokens.min(policy.context_reserve_tokens)).unwrap_or(output));
    let final_cost = |input: u64, turns: u64| input.saturating_add(final_output).saturating_mul(turns)
        .saturating_add(final_output.saturating_mul(turns).saturating_mul(turns.saturating_sub(1)) / 2);
    let full_closing = |input: u64| input.saturating_add(output)
        .saturating_add(final_cost(input.saturating_add(output), u64::from(policy.final_turns)));
    let (request, remaining, closing) = match snapshot.finalization.as_ref() {
        Some(state) if state.stage == RunFinalizationStage::Finalizing => {
            let turns = policy.final_turns.saturating_sub(state.final_turns_started)
                .saturating_add(u32::from(retry || unfinished));
            let request = input.saturating_add(final_output);
            let closing = final_cost(input, u64::from(turns));
            (request, closing.saturating_sub(request), closing)
        }
        Some(_) => (working, final_cost(input.saturating_add(output), u64::from(policy.final_turns)), full_closing(input)),
        None => (working, full_closing(input.saturating_add(output)), full_closing(input)),
    };
    RequestForecast { request_tokens: Some(request), input_only: false, remaining_closing_tokens: Some(remaining), closing_tokens: Some(closing),
        last_work_and_answer_tokens: Some(working.saturating_add(final_cost(input.saturating_add(output), 1))) }
}

pub(crate) fn initialize(db: &Connection) -> Result<()> {
    let columns = db.prepare(crate::store::queries::USAGE_COLUMNS)?
        .query_map([], |row| row.get::<_, String>(1))?.collect::<std::result::Result<Vec<_>, _>>()?;
    if !columns.iter().any(|name| name == "estimated_total_tokens") {
        db.execute_batch(Sql::new("attempt budget estimate migration",
            "ALTER TABLE attempt_usage ADD COLUMN estimated_total_tokens INTEGER",
            "ALTER TABLE attempt_usage ADD COLUMN estimated_total_tokens BIGINT"))?;
    }
    db.execute_batch(Sql::new("run closing reservations",
        "CREATE TABLE IF NOT EXISTS run_closing_reservations(run_id TEXT PRIMARY KEY REFERENCES runs(run_id) ON DELETE CASCADE,context_version INTEGER NOT NULL,model TEXT NOT NULL,remaining_tokens INTEGER)",
        "CREATE TABLE IF NOT EXISTS run_closing_reservations(run_id TEXT PRIMARY KEY REFERENCES runs(run_id) ON DELETE CASCADE,context_version BIGINT NOT NULL,model TEXT NOT NULL,remaining_tokens BIGINT)"))?;
    Ok(())
}

fn attempt_selection(group: bool) -> &'static str {
    if group {
        "u.attempt_id IN (SELECT attempt_id FROM attempt_usage WHERE run_id IN (SELECT run_id FROM run_budget_groups WHERE group_id=?1) UNION SELECT attempt_id FROM model_attempts WHERE operation_key IN (SELECT operation_key FROM model_operations WHERE budget_group_id=?1))"
    } else { "u.run_id=?1" }
}

fn imported_selection(group: bool) -> &'static str {
    if group { "run_id IN (SELECT run_id FROM run_budget_groups WHERE group_id=?1)" } else { "run_id=?1" }
}

fn known_usage(db: &Connection, id: &str, group: bool) -> Result<(u64, u64, u64)> {
    let imported = imported_selection(group);
    let selection = attempt_selection(group);
    let sql = format!("WITH meters AS (SELECT a.status,u.total_tokens,u.input_tokens,u.output_tokens FROM attempt_usage u JOIN model_attempts a ON a.attempt_id=u.attempt_id WHERE {selection} UNION ALL SELECT status,total_tokens,input_tokens,output_tokens FROM imported_attempt_usage WHERE {imported}) SELECT CAST(COALESCE(SUM(CASE WHEN status!='requesting' THEN COALESCE(total_tokens,COALESCE(input_tokens,0)+COALESCE(output_tokens,0)) ELSE 0 END),0) AS BIGINT),CAST(COALESCE(SUM(CASE WHEN status!='requesting' AND total_tokens IS NULL THEN 1 ELSE 0 END),0) AS BIGINT),CAST(COALESCE(SUM(CASE WHEN status='requesting' THEN 1 ELSE 0 END),0) AS BIGINT) FROM meters");
    let (mut known, mut unknown, mut in_flight): (u64,u64,u64) = db.query_row(Sql::new("budget usage counts", &sql, &sql.replace("?1", "$1")), [id],
        |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?)))?;
    if group {
        let retired: (u64,u64,u64) = db.query_row(Sql::new("retired budget usage counts",
            "SELECT CAST(COALESCE(SUM(json_extract(usage,'$.known_total_tokens')),0) AS BIGINT),CAST(COALESCE(SUM(json_array_length(json_extract(usage,'$.unknown_attempt_ids'))),0) AS BIGINT),CAST(COALESCE(SUM(json_array_length(json_extract(usage,'$.in_flight_attempt_ids'))),0) AS BIGINT) FROM retired_run_usage WHERE group_id=?1 AND usage IS NOT NULL",
            "SELECT CAST(COALESCE(SUM((usage::jsonb->>'known_total_tokens')::bigint),0) AS BIGINT),CAST(COALESCE(SUM(jsonb_array_length(usage::jsonb->'unknown_attempt_ids')),0) AS BIGINT),CAST(COALESCE(SUM(jsonb_array_length(usage::jsonb->'in_flight_attempt_ids')),0) AS BIGINT) FROM retired_run_usage WHERE group_id=$1 AND usage IS NOT NULL"),
            [id], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?)))?;
        known = known.saturating_add(retired.0);
        unknown = unknown.saturating_add(retired.1);
        in_flight = in_flight.saturating_add(retired.2);
    }
    Ok((known,unknown,in_flight))
}

pub(crate) fn provisional(db: &Connection, id: &str, group: bool) -> Result<u64> {
    let (live, retained) = estimates(db, id, group)?;
    Ok(live.saturating_add(retained))
}

// Only the live portion can be released by waiting for a reply.
fn estimates(db: &Connection, id: &str, group: bool) -> Result<(u64, u64)> {
    let selection = attempt_selection(group);
    let imported = imported_selection(group);
    let sql = format!("WITH amounts AS (SELECT a.status,u.total_tokens,u.estimated_total_tokens,COALESCE(u.total_tokens,COALESCE(u.input_tokens,0)+COALESCE(u.output_tokens,0)) AS known FROM attempt_usage u JOIN model_attempts a ON a.attempt_id=u.attempt_id WHERE {selection}
        UNION ALL SELECT status,total_tokens,NULL,COALESCE(total_tokens,COALESCE(input_tokens,0)+COALESCE(output_tokens,0))
        FROM imported_attempt_usage WHERE status='requesting' AND {imported})
        SELECT CAST(COALESCE(SUM(CASE WHEN COALESCE(estimated_total_tokens,0)>known THEN estimated_total_tokens
                   ELSE known END) FILTER (WHERE status='requesting'),0) AS BIGINT),
               CAST(COALESCE(SUM(estimated_total_tokens-known) FILTER (
                   WHERE status!='requesting' AND total_tokens IS NULL AND estimated_total_tokens>known),0) AS BIGINT)
        FROM amounts");
    let (live, finished): (u64, u64) = db.query_row(
        Sql::new("provisional attempt occupancy", &sql, &sql.replace("?1", "$1")),
        [id], |row| Ok((row.get(0)?, row.get(1)?)))?;
    let retired: u64 = if group { db.query_row(Sql::new("retired provisional occupancy",
        "SELECT CAST(COALESCE(SUM(provisional_tokens),0) AS BIGINT) FROM retired_run_usage WHERE group_id=?1",
        "SELECT CAST(COALESCE(SUM(provisional_tokens),0) AS BIGINT) FROM retired_run_usage WHERE group_id=$1"), [id], |row| row.get(0))? } else { 0 };
    Ok((live, finished.saturating_add(retired)))
}

fn other_closing(db: &Connection, group: &str, run: &str) -> Result<(u64, u64)> {
    Ok(db.query_row(Sql::new("other member closing reservations",
        "SELECT CAST(COALESCE(SUM(c.remaining_tokens),0) AS BIGINT),CAST(COALESCE(SUM(CASE WHEN c.remaining_tokens IS NULL THEN 1 ELSE 0 END),0) AS BIGINT) FROM run_closing_reservations c JOIN run_budget_groups b ON b.run_id=c.run_id JOIN runs r ON r.run_id=c.run_id WHERE b.group_id=?1 AND c.run_id!=?2 AND json_extract(r.snapshot,'$.status') NOT IN ('completed','failed','cancelled','cancelling')",
        "SELECT CAST(COALESCE(SUM(c.remaining_tokens),0) AS BIGINT),CAST(COALESCE(SUM(CASE WHEN c.remaining_tokens IS NULL THEN 1 ELSE 0 END),0) AS BIGINT) FROM run_closing_reservations c JOIN run_budget_groups b ON b.run_id=c.run_id JOIN runs r ON r.run_id=c.run_id WHERE b.group_id=$1 AND c.run_id!=$2 AND r.snapshot::jsonb->>'status' NOT IN ('completed','failed','cancelled','cancelling')"),
        params![group,run], |row| Ok((row.get(0)?, row.get(1)?)))?)
}

fn observe(
    db: &Connection,
    run: &str,
    group: Option<&str>,
    limit: u64,
    required: Option<u64>,
    competing_only: bool,
) -> Result<Option<Value>> {
    let id = group.unwrap_or(run);
    let (live, retained) = estimates(db, id, group.is_some())?;
    let provisional = live.saturating_add(retained);
    let (reserved, unknown_reservations) = match group {
        Some(group) => other_closing(db, group, run)?,
        None => (0, 0),
    };
    if (competing_only || required.is_none()) && provisional == 0 && reserved == 0 {
        return Ok(None);
    }
    let (known, unknown, in_flight) = known_usage(db, id, group.is_some())?;
    let occupied = known.saturating_add(provisional).saturating_add(reserved);
    let remaining = limit.saturating_sub(occupied);
    let fits = match required {
        Some(tokens) => occupied <= limit && tokens <= remaining,
        None => remaining > 0,
    };
    if fits {
        return Ok(None);
    }
    Ok(Some(json!({
        "scope": if group.is_some() { "budget_group" } else { "run" },
        "budget_group_id": group, "max_total_tokens": limit,
        "known_total_tokens": known, "provisional_attempt_tokens": provisional,
        "other_closing_tokens": reserved, "unknown_closing_reservations": unknown_reservations,
        "remaining_tokens_upper_bound": remaining, "requested_tokens": required,
        "remaining_before_reservations": limit.saturating_sub(known.saturating_add(retained)),
        "retained_estimate_tokens": retained,
        "unknown_attempts": unknown, "in_flight_attempts": in_flight
    })))
}

pub(crate) fn group_pressure(db: &Connection, group: &str, limit: u64, required: Option<u64>) -> Result<Option<Value>> {
    observe(db, "", Some(group), limit, required, false)
}

pub(crate) fn admission_pressure(
    db: &Connection, snapshot: &RunSnapshot, group_limit: Option<u64>, required: Option<u64>, input_only: bool,
) -> Result<Vec<Value>> {
    let mut pressure = Vec::new();
    let run = &snapshot.spec.run_id;
    if let Some(limit) = snapshot.spec.budget.max_total_tokens {
        pressure.extend(observe(db, run, None, limit, required, !input_only)?);
    }
    if let Some(limit) = group_limit {
        pressure.extend(observe(db, run, snapshot.spec.budget_group_id.as_deref(), limit, required, !input_only)?);
    }
    Ok(pressure)
}

pub(crate) fn wait_error(pressure: Vec<Value>, input: Option<u64>) -> ErrorInfo {
    wait_decision(pressure, input).1
}

pub(crate) fn wait_decision(pressure: Vec<Value>, input: Option<u64>) -> (&'static str, ErrorInfo) {
    // A live hold in the group cannot fix a shortfall in the Run itself.
    let blocked = input.and_then(|tokens| pressure.iter().find_map(|item| {
        let left = item["remaining_before_reservations"].as_u64()?;
        (tokens > left).then_some((tokens, left, item["scope"] == "budget_group"))
    }));
    let (shared, code, message) = match blocked {
        Some((tokens, left, shared)) => {
            let scope = if shared { "shared" } else { "Run" };
            (shared, "budget_input_too_large",
             format!("The estimated input needs {tokens} tokens. The {scope} allowance has {left} left after reported and estimated usage. Reduce the input or increase the limit."))
        }
        None => (
            pressure.iter().any(|row| row["scope"] == "budget_group"),
            "budget_headroom_reserved",
            "Available model allowance is reserved for in-flight requests and retained closing work.".into(),
        ),
    };
    let reason = if shared { "budget_group" } else { "budget" };
    (reason, ErrorInfo { code: code.into(), message, retryable: true,
        details: [("token_budgets".into(), Value::Array(pressure))].into() })
}

// Refused before generation. Keep the unknown usage and original forecast
// visible, but release its hold. A disconnect or an incomplete stream is ambiguous.
pub(crate) fn release_rejected(db: &Transaction, attempt: &str, error: &ErrorInfo) -> Result<bool> {
    if error.details.get("generation_rejected") != Some(&Value::Bool(true)) {
        return Ok(false);
    }
    Ok(db.execute(Sql::new("release rejected request",
        "UPDATE attempt_usage SET estimated_total_tokens=NULL WHERE attempt_id=?1 AND total_tokens IS NULL AND estimated_total_tokens IS NOT NULL",
        "UPDATE attempt_usage SET estimated_total_tokens=NULL WHERE attempt_id=$1 AND total_tokens IS NULL AND estimated_total_tokens IS NOT NULL"),
        [attempt])? > 0)
}

pub(crate) fn pressure(db: &Connection, snapshot: &RunSnapshot, required: u64) -> Result<Vec<Value>> {
    let mut result = Vec::new();
    let run = &snapshot.spec.run_id;
    if let Some(limit) = snapshot.spec.budget.max_total_tokens {
        result.extend(observe(db, run, None, limit, Some(required), false)?);
    }
    if let Some(group) = &snapshot.spec.budget_group_id {
        if let Some(limit) = group_configuration(db, group)?.max_total_tokens {
            result.extend(observe(db, run, Some(group), limit, Some(required), false)?);
        }
    }
    Ok(result)
}

pub(crate) fn retain(
    db: &Transaction, snapshot: &RunSnapshot, model: &ModelConfig,
    attempt: &str, forecast: &RequestForecast, group_limit: Option<u64>,
) -> Result<Option<u64>> {
    if snapshot.spec.budget.max_total_tokens.is_none() && group_limit.is_none() {
        return Ok(None);
    }
    if let Some(request) = forecast.request_tokens {
        db.execute(Sql::new("reserve physical attempt",
            "UPDATE attempt_usage SET estimated_total_tokens=?2 WHERE attempt_id=?1",
            "UPDATE attempt_usage SET estimated_total_tokens=$2 WHERE attempt_id=$1"), params![attempt,request])?;
    }
    if let Some(limit) = group_limit.filter(|_| snapshot.spec.finalization.is_some()) {
        let mut remaining = forecast.remaining_closing_tokens;
        if let Some(tokens) = remaining.filter(|&tokens| tokens > 0) {
            let group = snapshot.spec.budget_group_id.as_deref().unwrap();
            let occupied = known_usage(db, group, true)?.0.saturating_add(provisional(db, group, true)?)
                .saturating_add(other_closing(db, group, &snapshot.spec.run_id)?.0);
            remaining = Some(tokens.min(limit.saturating_sub(occupied)));
        }
        db.execute(Sql::new("retain run closing reservation",
            "INSERT INTO run_closing_reservations(run_id,context_version,model,remaining_tokens) VALUES(?1,?2,?3,?4) ON CONFLICT(run_id) DO UPDATE SET context_version=CASE WHEN excluded.remaining_tokens IS NULL THEN run_closing_reservations.context_version ELSE excluded.context_version END,model=CASE WHEN excluded.remaining_tokens IS NULL THEN run_closing_reservations.model ELSE excluded.model END,remaining_tokens=COALESCE(excluded.remaining_tokens,run_closing_reservations.remaining_tokens)",
            "INSERT INTO run_closing_reservations(run_id,context_version,model,remaining_tokens) VALUES($1,$2,$3,$4) ON CONFLICT(run_id) DO UPDATE SET context_version=CASE WHEN excluded.remaining_tokens IS NULL THEN run_closing_reservations.context_version ELSE excluded.context_version END,model=CASE WHEN excluded.remaining_tokens IS NULL THEN run_closing_reservations.model ELSE excluded.model END,remaining_tokens=COALESCE(excluded.remaining_tokens,run_closing_reservations.remaining_tokens)"),
            params![snapshot.spec.run_id,snapshot.context_version,serde_json::to_string(model)?,remaining])?;
        return Ok(db.query_row(Sql::new("allocated closing allowance", "SELECT remaining_tokens FROM run_closing_reservations WHERE run_id=?1",
            "SELECT remaining_tokens FROM run_closing_reservations WHERE run_id=$1"), [&snapshot.spec.run_id], |row| row.get(0))?);
    }
    Ok(None)
}

pub(crate) fn released(db: &Transaction, snapshot: &RunSnapshot) -> Result<Vec<String>> {
    let Some(group) = snapshot.spec.budget_group_id.as_deref() else { return Ok(Vec::new()) };
    group_released(db, group, Some(&snapshot.spec.run_id))
}

const RESERVATION_WAITERS: Sql<'static> = Sql::new("budget reservation waiters",
    "SELECT b.run_id FROM run_budget_groups b CROSS JOIN runs r INDEXED BY runs_recovery_state ON r.run_id=b.run_id WHERE b.group_id=?1 AND (json_extract(r.snapshot,'$.status')='running' OR (json_extract(r.snapshot,'$.status')='waiting' AND json_extract(r.snapshot,'$.waiting_reason') IN ('budget','budget_group'))) AND json_extract(r.snapshot,'$.status')='waiting' AND json_extract(r.snapshot,'$.waiting_reason')='budget_group' AND json_extract(r.snapshot,'$.error.code')='budget_headroom_reserved'",
    r#"SELECT r.run_id
FROM run_budget_groups b
CROSS JOIN LATERAL (
    SELECT r.run_id
    FROM runs r
    WHERE r.run_id=b.run_id
      AND (r.snapshot::jsonb->>'status'='running'
        OR (r.snapshot::jsonb->>'status'='waiting'
          AND r.snapshot::jsonb->>'waiting_reason' IN ('budget','budget_group')))
      AND r.snapshot::jsonb->>'status'='waiting'
      AND r.snapshot::jsonb->>'waiting_reason'='budget_group'
      AND r.snapshot::jsonb#>>'{error,code}'='budget_headroom_reserved'
    OFFSET 0
) r
WHERE b.group_id=$1"#);

pub(crate) fn group_released(db: &Transaction, group: &str, exclude: Option<&str>) -> Result<Vec<String>> {
    let mut query = db.prepare(RESERVATION_WAITERS)?;
    let ids = query.query_map([group], |row| row.get::<_, String>(0))?.collect::<std::result::Result<Vec<_>, _>>()?;
    drop(query);
    let mut ready = Vec::new();
    for id in ids {
        if Some(id.as_str()) == exclude { continue; }
        let mut current = crate::store::get_state(db, &id)?;
        if current.status == RunStatus::Waiting && current.waiting_reason.as_deref() == Some("budget_group")
            && current.error.as_ref().is_some_and(|error| error.code == "budget_headroom_reserved")
        {
            current.status = RunStatus::Ready;
            current.waiting_reason = None;
            current.error = None;
            emit(db, &mut current, RunEventKind::StatusChanged, json!({"status":"ready","reason":"budget_reservation_released"}))?;
            save_state(db, &current)?;
            ready.push(id);
        }
    }
    Ok(ready)
}

pub(crate) fn terminal(db: &Transaction, snapshot: &RunSnapshot) -> Result<Vec<String>> {
    if crate::store::terminal(&snapshot.status) || snapshot.status == RunStatus::Cancelling {
        let removed = db.execute(Sql::new("release terminal closing reservation",
            "DELETE FROM run_closing_reservations WHERE run_id=?1",
            "DELETE FROM run_closing_reservations WHERE run_id=$1"), [&snapshot.spec.run_id])?;
        if removed > 0 { return released(db, snapshot); }
    }
    Ok(Vec::new())
}

pub(crate) fn operation_estimate(db: &Connection, group: &str, model: &ModelConfig, request: &Value) -> Result<Option<u64>> {
    let observation: Option<(u64, String)> = db.query_row(Sql::new("observed operation budget estimate",
        "SELECT u.total_tokens,a.request FROM attempt_usage u JOIN model_attempts a ON a.attempt_id=u.attempt_id JOIN attempt_models m ON m.attempt_id=a.attempt_id JOIN model_operations o ON o.operation_key=a.operation_key WHERE o.budget_group_id=?1 AND m.config=?2 AND a.status='completed' AND u.total_tokens IS NOT NULL AND a.request IS NOT NULL ORDER BY a.finished_at DESC LIMIT 1",
        "SELECT u.total_tokens,a.request FROM attempt_usage u JOIN model_attempts a ON a.attempt_id=u.attempt_id JOIN attempt_models m ON m.attempt_id=a.attempt_id JOIN model_operations o ON o.operation_key=a.operation_key WHERE o.budget_group_id=$1 AND m.config=$2 AND a.status='completed' AND u.total_tokens IS NOT NULL AND a.request IS NOT NULL ORDER BY a.finished_at DESC LIMIT 1"),
        params![group,serde_json::to_string(model)?], |row| Ok((row.get(0)?,row.get(1)?))).optional()?;
    let Some((tokens, previous)) = observation else { return Ok(None) };
    let previous: Value = serde_json::from_str(&previous)?;
    let previous_bytes = serde_json::to_vec(&previous["input"])?.len();
    if previous_bytes == 0 { return Ok(None); }
    let bytes = serde_json::to_vec(&request["input"])?.len();
    Ok(Some((u128::from(tokens) * bytes as u128).div_ceil(previous_bytes as u128).min(u128::from(u64::MAX)) as u64))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{model::{ModelClient, ModelReply}, Harness, HarnessError};
    use aros_execution::LocalExecutor;
    use std::sync::Arc;

    struct Fixture {
        root: tempfile::TempDir,
        executor: Arc<LocalExecutor>,
        harness: Harness,
    }

    impl Fixture {
        fn new(limit: Option<u64>) -> Self {
            Self::with_storage(limit, aros_storage::StoreConfig::default())
        }

        fn with_storage(limit: Option<u64>, storage: aros_storage::StoreConfig) -> Self {
            let root = tempfile::tempdir().unwrap();
            let executor = Arc::new(LocalExecutor::open(root.path().join("workspace"), root.path().join("execution")).unwrap());
            let harness = Harness::open_with_storage(root.path().join("harness.sqlite"), executor.clone(),
                crate::HarnessOptions::default(), storage).unwrap();
            harness.write_budget_group("group", BudgetGroupWrite { command_id: "group".into(),
                scope: Scope { user_id: "owner".into(), workspace_id: "workspace".into(), ..Default::default() },
                max_total_tokens: limit, ..Default::default() }).unwrap();
            Self { root, executor, harness }
        }

        fn run(&self, id: &str) {
            self.harness.submit_run(RunSpec { run_id: id.into(),
                scope: Scope { user_id: "owner".into(), workspace_id: "workspace".into(), ..Default::default() },
                budget_group_id: Some("group".into()),
                workspace_root: self.executor.workspace().root().to_string_lossy().into(),
                model: ModelConfig { model: "fixture".into(), base_url: "http://127.0.0.1:9/v1".into(), ..Default::default() },
                messages: vec![Message::text("goal", MessageRole::User, "Retain partial findings and unresolved work.")],
                finalization: Some(RunFinalizationPolicy { last_work_instructions: "Finish the current contribution.".into(),
                    final_response_instructions: "Return the partial contribution and unresolved question.".into(), ..Default::default() }),
                ..Default::default() }).unwrap();
            assert!(!self.harness.should_stop(id).unwrap());
        }

        fn admit(&self, id: &str, pending: Option<String>, forecast: &RequestForecast) -> Option<(String, String)> {
            let snapshot = self.harness.get_run(id).unwrap();
            let body = pending.as_ref().map(|_| self.harness.pending_turn(id).unwrap().unwrap().1)
                .unwrap_or_else(|| ModelClient::request_body(&snapshot.spec, &snapshot.messages).unwrap());
            self.harness.begin_attempt_prepared(id, snapshot.revision, pending, &body, &snapshot.spec.model, &[], forecast).unwrap()
        }

        fn settle(&self, id: &str, turn: &str, attempt: &str, tokens: Option<u64>) {
            self.harness.commit_reply(id, turn, attempt, &ModelReply { raw: json!({"fixture":true}),
                message: Message::text(attempt, MessageRole::Assistant, "The result is conditional."),
                usage: Usage { input_tokens: tokens, total_tokens: tokens, output_tokens: tokens.map(|_| 0), ..Default::default() },
                finish_reason: "stop".into() }).unwrap();
        }
    }

    fn forecast(request: u64, remaining: u64, closing: u64) -> RequestForecast {
        RequestForecast { request_tokens: Some(request), input_only: false, remaining_closing_tokens: Some(remaining), closing_tokens: Some(closing),
            last_work_and_answer_tokens: Some(closing) }
    }

    #[test]
    fn concurrent_children_cannot_spend_the_waiting_parents_closing_allowance() {
        let fixture = Fixture::new(Some(10_000));
        for (id, spent, remaining) in [("parent", 1_000, 2_000), ("a", 1_500, 1_500), ("b", 1_500, 1_500)] {
            fixture.run(id);
            let (turn, attempt) = fixture.admit(id, None, &forecast(spent, remaining, spent + remaining)).unwrap();
            fixture.settle(id, &turn, &attempt, Some(spent));
        }
        fixture.harness.inner.store.mutate_state("parent", |_, state| {
            state.status = RunStatus::Waiting;
            state.waiting_reason = Some("external_tools".into());
            Ok(())
        }).unwrap();
        let first = fixture.admit("a", None, &forecast(800, 1_500, 1_500)).unwrap();
        assert!(fixture.admit("b", None, &forecast(800, 1_500, 1_500)).is_none());
        let closing = fixture.harness.get_run("b").unwrap();
        assert_eq!(closing.turn_count, 1);
        assert_eq!(closing.finalization.as_ref().unwrap().stage, RunFinalizationStage::LastWork);
        assert_eq!(fixture.harness.budget_group("group").unwrap().usage.known_total_tokens, 4_000);
        let second = fixture.admit("b", None, &forecast(800, 700, 1_500)).unwrap();
        let db = fixture.harness.inner.store.reader().unwrap();
        assert_eq!(provisional(&db, "group", true).unwrap(), 1_600);
        assert_eq!(other_closing(&db, "group", "").unwrap(), (4_200, 0));
        drop(db);
        fixture.settle("b", &second.0, &second.1, Some(800));
        fixture.harness.finish_completed("b").unwrap();
        fixture.settle("a", &first.0, &first.1, Some(800));
        let db = fixture.harness.inner.store.reader().unwrap();
        assert_eq!(other_closing(&db, "group", "a").unwrap(), (2_000, 0));
        assert_eq!(fixture.harness.get_run("parent").unwrap().waiting_reason.as_deref(), Some("external_tools"));
    }

    #[test]
    fn shared_allowance_closes_directly_when_a_last_batch_would_spend_the_answer() {
        for turn_limited in [false, true] {
            let fixture = Fixture::new(Some(10_000));
            for (id, spent, remaining) in [("parent", 1_000, 2_000), ("a", 1_500, 1_500), ("b", 1_500, 1_500)] {
                fixture.run(id);
                let (turn, attempt) = fixture.admit(id, None, &forecast(spent, remaining, spent + remaining)).unwrap();
                fixture.settle(id, &turn, &attempt, Some(spent));
            }
            if turn_limited {
                fixture.harness.inner.store.mutate_state("b", |_, state| {
                    state.spec.budget.max_turns = Some(4);
                    Ok(())
                }).unwrap();
                let state = fixture.harness.inner.store.get_state("b").unwrap();
                fixture.harness.finalization_boundary(state).unwrap();
            }
            let _in_flight = fixture.admit("a", None, &forecast(800, 1_500, 1_500)).unwrap();
            assert!(fixture.admit("b", None, &forecast(800, 1_500, 1_800)).is_none());
            let closing = fixture.harness.get_run("b").unwrap();
            assert_eq!(closing.turn_count, 1);
            assert_eq!(closing.finalization.as_ref().unwrap().stage, RunFinalizationStage::Finalizing);
            assert_eq!(closing.finalization.as_ref().unwrap().last_work_turn, 1);
            let _answer = fixture.admit("b", None, &forecast(800, 0, 800)).unwrap();
            let closing = fixture.harness.get_run("b").unwrap();
            assert_eq!(closing.finalization.as_ref().unwrap().final_turns_started, 1);
            let db = fixture.harness.inner.store.reader().unwrap();
            assert_eq!(provisional(&db, "group", true).unwrap(), 1_600);
            assert_eq!(other_closing(&db, "group", "b").unwrap().0, 3_500);
        }
    }

    #[test]
    fn missing_usage_blocks_input_only_after_the_outstanding_call_finishes() {
        let fixture = Fixture::new(Some(1_000));
        fixture.run("holder");
        fixture.run("next");
        let (turn, attempt) = fixture.admit("holder", None, &forecast(700, 0, 0)).unwrap();
        let next = RequestForecast { request_tokens: Some(400), input_only: true, ..Default::default() };
        assert!(fixture.admit("next", None, &next).is_none());
        let waiting = fixture.harness.get_run("next").unwrap();
        assert_eq!(waiting.error.unwrap().code, "budget_headroom_reserved");

        fixture.settle("holder", &turn, &attempt, None);
        let db = fixture.harness.inner.store.reader().unwrap();
        let pressure = group_pressure(&db, "group", 1_000, Some(400)).unwrap().unwrap();
        assert_eq!(pressure["unknown_attempts"], 1);
        assert_eq!(pressure["known_total_tokens"], 0);
        assert_eq!(pressure["in_flight_attempts"], 0);
        assert_eq!(pressure["remaining_before_reservations"], 300);
        let error = wait_error(vec![pressure], Some(400));
        assert_eq!(error.code, "budget_input_too_large");
        assert!(error.message.contains("300"));
        assert!(group_pressure(&db, "group", 1_000, Some(300)).unwrap().is_none());
    }

    #[test]
    fn first_request_waits_only_while_all_headroom_is_reserved() {
        let fixture = Fixture::new(Some(1_000));
        fixture.run("holder");
        fixture.run("first");
        let (turn, attempt) = fixture.admit("holder", None, &forecast(700, 300, 300)).unwrap();
        let unknown = RequestForecast::default();
        assert!(fixture.admit("first", None, &unknown).is_none());
        let waiting = fixture.harness.get_run("first").unwrap();
        assert_eq!(waiting.turn_count, 0);
        assert_eq!(waiting.waiting_reason.as_deref(), Some("budget_group"));
        let error = waiting.error.unwrap();
        assert_eq!(error.code, "budget_headroom_reserved");
        let pressure = &error.details["token_budgets"][0];
        assert_eq!(pressure["provisional_attempt_tokens"], 700);
        assert_eq!(pressure["other_closing_tokens"], 300);
        assert_eq!(pressure["remaining_tokens_upper_bound"], 0);
        assert_eq!(pressure.get("requested_tokens"), Some(&Value::Null));

        fixture.settle("holder", &turn, &attempt, Some(699));
        assert_eq!(fixture.harness.get_run("first").unwrap().status, RunStatus::Ready);
        assert!(!fixture.harness.should_stop("first").unwrap());
        assert!(fixture.admit("first", None, &unknown).is_some());
        let usage = fixture.harness.budget_group("group").unwrap().usage;
        assert_eq!(usage.known_total_tokens, 699);
        assert_eq!(usage.in_flight_attempt_ids.len(), 1);
        assert_eq!(usage.total_tokens, None);
        assert!(fixture.admit("holder", None, &forecast(300, 0, 300)).is_some());
    }

    #[test]
    fn retry_without_a_forecast_can_use_its_own_closing_allowance() {
        let fixture = Fixture::new(Some(1_000));
        fixture.run("owner");
        let (turn, attempt) = fixture.admit("owner", None, &forecast(700, 300, 300)).unwrap();
        fixture.harness.record_attempt_error("owner", &turn, &attempt,
            &HarnessError::Provider("lost response".into()), "failed").unwrap();
        let (retry_turn, _) = fixture.admit("owner", Some(turn.clone()), &RequestForecast::default()).unwrap();
        assert_eq!(retry_turn, turn);
        assert_eq!(fixture.harness.get_run("owner").unwrap().turn_count, 1);
        let db = fixture.harness.inner.store.reader().unwrap();
        assert_eq!(provisional(&db, "group", true).unwrap(), 700);
        assert_eq!(other_closing(&db, "group", "").unwrap(), (300, 0));
    }

    #[test]
    fn restart_reattaches_reserved_waits_without_releasing_human_waits() {
        let mut fixture = Fixture::new(Some(10_000));
        fixture.run("holder");
        let (turn, attempt) = fixture.admit("holder", None, &forecast(1_000, 9_000, 9_000)).unwrap();
        fixture.settle("holder", &turn, &attempt, Some(1_000));
        fixture.harness.inner.store.mutate_state("holder", |_, state| {
            state.status = RunStatus::Waiting;
            state.waiting_reason = Some("external_tools".into());
            Ok(())
        }).unwrap();
        fixture.run("waiter");
        assert!(fixture.admit("waiter", None, &forecast(1, 0, 0)).is_none());
        fixture.run("human");
        fixture.harness.inner.store.mutate_state("human", |_, state| {
            state.status = RunStatus::Waiting;
            state.waiting_reason = Some("human".into());
            state.error = None;
            Ok(())
        }).unwrap();
        let path = fixture.root.path().join("harness.sqlite");
        let executor = fixture.executor.clone();
        drop(fixture.harness);
        fixture.harness = Harness::open(path, executor).unwrap();
        assert_eq!(fixture.harness.runnable_run_ids().unwrap(), vec!["waiter"]);
        assert_eq!(fixture.harness.get_run("waiter").unwrap().status, RunStatus::Ready);
        assert!(!fixture.harness.should_stop("waiter").unwrap());
        assert!(fixture.admit("waiter", None, &forecast(1, 0, 0)).is_none());
        let waiter = fixture.harness.get_run("waiter").unwrap();
        assert_eq!(waiter.status, RunStatus::Waiting);
        assert_eq!(waiter.turn_count, 0);
        assert_eq!(waiter.error.as_ref().unwrap().code, "budget_headroom_reserved");
        fixture.harness.inner.store.mutate_state("holder", |_, state| {
            state.status = RunStatus::Running;
            state.waiting_reason = None;
            Ok(())
        }).unwrap();
        fixture.harness.finish_completed("holder").unwrap();
        assert_eq!(fixture.harness.get_run("waiter").unwrap().status, RunStatus::Ready);
        assert_eq!(fixture.harness.get_run("human").unwrap().status, RunStatus::Waiting);
    }

    fn prepare_release_waiters(fixture: &Fixture) -> Vec<RunSnapshot> {
        fixture.run("payer");
        let (turn, attempt) = fixture.admit("payer", None, &forecast(100, 0, 0)).unwrap();
        fixture.settle("payer", &turn, &attempt, Some(100));
        for (id, status, reason, code) in [
            ("waiter", RunStatus::Waiting, "budget_group", "budget_headroom_reserved"),
            ("excluded", RunStatus::Waiting, "budget_group", "budget_headroom_reserved"),
            ("paused", RunStatus::Paused, "human_pause", "budget_headroom_reserved"),
            ("cancelled", RunStatus::Cancelled, "budget_group", "budget_headroom_reserved"),
            ("model", RunStatus::Waiting, "model_error", "budget_headroom_reserved"),
            ("limit", RunStatus::Waiting, "budget_group", "invalid_request"),
        ] {
            fixture.run(id);
            fixture.harness.inner.store.mutate_state(id, |_, state| {
                state.status = status;
                state.waiting_reason = Some(reason.into());
                state.error = Some(ErrorInfo { code: code.into(), message: id.into(), retryable: true, ..Default::default() });
                Ok(())
            }).unwrap();
        }
        let mut foreign = fixture.harness.get_run("waiter").unwrap().spec;
        foreign.run_id = "foreign".into();
        foreign.budget_group_id = Some("other".into());
        fixture.harness.write_budget_group("other", BudgetGroupWrite { command_id: "other".into(),
            scope: foreign.scope.clone(), max_total_tokens: Some(10_000), ..Default::default() }).unwrap();
        fixture.harness.submit_run(foreign).unwrap();
        fixture.harness.inner.store.mutate_state("foreign", |_, state| {
            state.status = RunStatus::Waiting;
            state.waiting_reason = Some("budget_group".into());
            state.error = Some(ErrorInfo { code: "budget_headroom_reserved".into(), ..Default::default() });
            Ok(())
        }).unwrap();
        ["payer", "excluded", "paused", "cancelled", "model", "limit", "foreign"]
            .into_iter().map(|id| fixture.harness.get_run(id).unwrap()).collect()
    }

    #[test]
    fn released_usage_reads_only_group_waiters_and_preserves_other_waits() {
        let fixture = Fixture::new(Some(10_000));
        let retained = prepare_release_waiters(&fixture);
        let path = fixture.root.path().join("harness.sqlite");
        let profile = || {
            let db = rusqlite::Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
            let mut query = db.prepare(RESERVATION_WAITERS.sqlite).unwrap();
            let ids = query.query_map(["group"], |row| row.get::<_, String>(0)).unwrap()
                .collect::<std::result::Result<Vec<_>, _>>().unwrap();
            (ids, query.get_status(rusqlite::StatementStatus::VmStep))
        };
        let (before_ids, before_steps) = profile();
        let mut history = crate::store::context::state(&fixture.harness.get_run("payer").unwrap());
        history.status = RunStatus::Completed;
        history.spec.tools = vec![ToolSpec { name: "retained_method".into(),
            description: "Retained research method. ".repeat(2048), input_schema: json!({"type":"object"}) }];
        let mut db = rusqlite::Connection::open(&path).unwrap();
        let tx = db.transaction().unwrap();
        for index in 0..128 {
            history.spec.run_id = format!("history-{index}");
            tx.execute("INSERT INTO runs VALUES(?1,?2)", params![history.spec.run_id, serde_json::to_string(&history).unwrap()]).unwrap();
            tx.execute("INSERT INTO run_budget_groups VALUES(?1,'group')", [&history.spec.run_id]).unwrap();
        }
        tx.commit().unwrap();
        drop(db);
        let (after_ids, after_steps) = profile();
        assert_eq!(before_ids, after_ids);
        let mut db = rusqlite::Connection::open(&path).unwrap();
        let tx = db.transaction().unwrap();
        history.spec.budget_group_id = Some("other".into());
        for index in 0..128 {
            history.spec.run_id = format!("foreign-active-{index}");
            history.status = if index % 2 == 0 { RunStatus::Running } else { RunStatus::Waiting };
            history.waiting_reason = Some("budget_group".into());
            history.error = Some(ErrorInfo { code: "budget_headroom_reserved".into(), ..Default::default() });
            tx.execute("INSERT INTO runs VALUES(?1,?2)", params![history.spec.run_id, serde_json::to_string(&history).unwrap()]).unwrap();
            tx.execute("INSERT INTO run_budget_groups VALUES(?1,'other')", [&history.spec.run_id]).unwrap();
        }
        tx.commit().unwrap();
        drop(db);
        let (foreign_ids, foreign_steps) = profile();
        assert_eq!(after_ids, foreign_ids);
        assert_eq!(after_steps, foreign_steps, "other groups changed query work");
        eprintln!("reservation waiters: {before_steps} -> {after_steps} -> {foreign_steps} VM steps; {} returned ID bytes; {} bytes per retained state",
            foreign_ids.iter().map(String::len).sum::<usize>(), serde_json::to_vec(&history).unwrap().len());
        assert_released_waiters(&fixture, &retained);
    }

    fn assert_released_waiters(fixture: &Fixture, retained: &[RunSnapshot]) {
        let release = |exclude| {
            let mut db = fixture.harness.inner.store.connection.lock().unwrap();
            let tx = db.transaction().unwrap();
            let ready = group_released(&tx, "group", exclude).unwrap();
            tx.commit().unwrap();
            ready
        };
        assert_eq!(release(Some("excluded")), ["waiter"]);
        assert_eq!(fixture.harness.get_run("waiter").unwrap().status, RunStatus::Ready);
        for state in retained {
            assert_eq!(fixture.harness.get_run(&state.spec.run_id).unwrap(), *state);
        }
        assert!(release(Some("excluded")).is_empty());
        assert_eq!(release(None), ["excluded"]);
        assert!(release(None).is_empty());
        assert_eq!(fixture.harness.budget_group("group").unwrap().usage.known_total_tokens, 100);
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "isolated PostgreSQL fixture; set AROS_TEST_PG_BIN and AROS_TEST_PG_SHARE"]
    fn postgres_released_usage_preserves_other_waits() {
        use aros_storage::{BackendConfig, PostgresConfig, StoreConfig, TlsMode};
        let pg = postgres::Pg::launch();
        let reference = "AROS_BUDGET_RELEASE_STORAGE_FIXTURE";
        std::env::set_var(reference, format!("host=localhost port={} user=aros_fixture dbname=postgres", pg.port));
        let storage = StoreConfig { namespace: "budget_release_fixture".into(), backend: BackendConfig::Postgres(PostgresConfig {
            connection_ref: reference.into(), tls_mode: TlsMode::VerifyFull,
            tls_ca_file: Some(pg.directory.path().join("server.crt")), connect_timeout_ms: 3000, operation_timeout_ms: 10000,
        }) };
        let fixture = Fixture::with_storage(Some(10_000), storage);
        let retained = prepare_release_waiters(&fixture);
        assert_released_waiters(&fixture, &retained);
    }

    #[test]
    fn interrupted_unknown_attempts_remain_charged_once_across_restart_and_retry() {
        let mut fixture = Fixture::new(Some(10_000));
        fixture.run("run");
        let (turn, attempt) = fixture.admit("run", None, &forecast(800, 1_500, 1_500)).unwrap();
        fixture.harness.record_attempt_error("run", &turn, &attempt, &HarnessError::Provider("lost response".into()), "failed").unwrap();
        {
            let db = fixture.harness.inner.store.reader().unwrap();
            assert_eq!(provisional(&db, "group", true).unwrap(), 800);
            assert_eq!(other_closing(&db, "group", "").unwrap(), (1_500, 0));
        }
        let path = fixture.root.path().join("harness.sqlite");
        let executor = fixture.executor.clone();
        drop(fixture.harness);
        fixture.harness = Harness::open(path, executor).unwrap();
        assert!(!fixture.harness.should_stop("run").unwrap());
        let (retry_turn, retried) = fixture.admit("run", Some(turn.clone()), &forecast(800, 1_500, 1_500)).unwrap();
        assert_eq!(retry_turn, turn);
        assert_eq!(fixture.harness.get_run("run").unwrap().turn_count, 1);
        fixture.settle("run", &retry_turn, &retried, Some(600));
        fixture.harness.finish_cancel("run").unwrap();
        let db = fixture.harness.inner.store.reader().unwrap();
        assert_eq!(provisional(&db, "group", true).unwrap(), 800);
        assert_eq!(other_closing(&db, "group", "").unwrap(), (0, 0));
        let usage = fixture.harness.budget_group("group").unwrap().usage;
        assert_eq!(usage.known_total_tokens, 600);
        assert_eq!(usage.unknown_attempt_ids, vec![attempt]);
        drop(db);
        let scope = fixture.harness.get_run("run").unwrap().spec.scope;
        assert_eq!(fixture.harness.purge_runs("delete", &scope, &["run".into()], None).unwrap().status, RunPurgeStatus::Completed);
        let db = fixture.harness.inner.store.reader().unwrap();
        assert_eq!(provisional(&db, "group", true).unwrap(), 800);
        assert_eq!(known_usage(&db, "group", true).unwrap(), (600, 1, 0));
    }

    #[test]
    fn cancellation_releases_future_closing_but_waits_for_actual_inflight_usage() {
        let fixture = Fixture::new(Some(10_000));
        fixture.run("run");
        let (turn, attempt) = fixture.admit("run", None, &forecast(800, 1_500, 1_500)).unwrap();
        fixture.harness.inner.store.mutate_state("run", |_, state| {
            state.status = RunStatus::Cancelling;
            Ok(())
        }).unwrap();
        {
            let db = fixture.harness.inner.store.reader().unwrap();
            assert_eq!(provisional(&db, "group", true).unwrap(), 800);
            assert_eq!(other_closing(&db, "group", "").unwrap(), (0, 0));
            assert_eq!(known_usage(&db, "group", true).unwrap(), (0, 0, 1));
        }
        fixture.settle("run", &turn, &attempt, Some(600));
        fixture.harness.finish_cancel("run").unwrap();
        let db = fixture.harness.inner.store.reader().unwrap();
        assert_eq!(provisional(&db, "group", true).unwrap(), 0);
        assert_eq!(known_usage(&db, "group", true).unwrap(), (600, 0, 0));
    }

    #[test]
    fn actual_usage_above_forecast_remains_visible_and_can_exhaust_retained_headroom() {
        let fixture = Fixture::new(Some(10_000));
        for id in ["parent", "child"] {
            fixture.run(id);
            let (turn, attempt) = fixture.admit(id, None, &forecast(1_000, 2_000, 2_000)).unwrap();
            fixture.settle(id, &turn, &attempt, Some(1_000));
        }
        let (turn, attempt) = fixture.admit("child", None, &forecast(1_100, 2_000, 2_000)).unwrap();
        fixture.settle("child", &turn, &attempt, Some(8_001));
        fixture.harness.finish_completed("child").unwrap();
        assert!(fixture.admit("parent", None, &forecast(1_100, 2_000, 2_000)).is_none());
        let parent = fixture.harness.get_run("parent").unwrap();
        assert_eq!(parent.turn_count, 1);
        assert_eq!(parent.waiting_reason.as_deref(), Some("budget_group"));
        let group = fixture.harness.budget_group("group").unwrap();
        assert_eq!(group.max_total_tokens, Some(10_000));
        assert_eq!(group.usage.known_total_tokens, 10_001);
    }

    #[test]
    fn a_retry_respects_the_runs_provisional_usage_without_inventing_actual_tokens() {
        let fixture = Fixture::new(Some(10_000));
        fixture.run("run");
        fixture.harness.pause("run").unwrap();
        fixture.harness.update_budget_command("run", serde_json::from_value(json!({
            "command_id":"run-limit", "budget":{"max_total_tokens":1500}
        })).unwrap()).unwrap();
        fixture.harness.resume("run").unwrap();
        assert!(!fixture.harness.should_stop("run").unwrap());
        let (turn, attempt) = fixture.admit("run", None, &forecast(800, 1_500, 1_500)).unwrap();
        fixture.harness.record_attempt_error("run", &turn, &attempt, &HarnessError::Provider("lost response".into()), "failed").unwrap();
        assert!(fixture.admit("run", Some(turn), &forecast(800, 1_500, 1_500)).is_none());
        let run = fixture.harness.get_run("run").unwrap();
        assert_eq!(run.waiting_reason.as_deref(), Some("budget"));
        assert_eq!(run.turn_count, 1);
        let usage = fixture.harness.run_usage_summary("run").unwrap();
        assert_eq!(usage.known_total_tokens, 0);
        assert_eq!(usage.unknown_attempt_ids, [attempt]);
    }

    #[test]
    fn another_live_request_does_not_make_a_finished_estimate_releasable() {
        let fixture = Fixture::new(Some(500));
        for id in ["done", "live"] { fixture.run(id); }
        let (turn, attempt) = fixture.admit("done", None, &forecast(350, 0, 0)).unwrap();
        fixture.settle("done", &turn, &attempt, None);
        let _live = fixture.admit("live", None, &forecast(100, 0, 0)).unwrap();
        let db = fixture.harness.inner.store.reader().unwrap();
        let check = |size| {
            let row = group_pressure(&db, "group", 500, Some(size)).unwrap().unwrap();
            wait_error(vec![row], Some(size))
        };
        assert_eq!(check(150).code, "budget_headroom_reserved");
        let blocked = check(151);
        assert_eq!(blocked.code, "budget_input_too_large");
        let row = &blocked.details["token_budgets"][0];
        assert_eq!(row["known_total_tokens"], 0);
        assert_eq!(row["retained_estimate_tokens"], 350);
        assert_eq!(row["remaining_before_reservations"], 150);
        assert_eq!(row["remaining_tokens_upper_bound"], 50);
    }

    #[test]
    fn report_the_limit_that_would_still_block_after_live_calls_end() {
        let run = json!({"scope":"run", "remaining_before_reservations":80});
        let group = json!({"scope":"budget_group", "remaining_before_reservations":200});
        let (reason, error) = wait_decision(vec![run, group], Some(100));
        assert_eq!(reason, "budget");
        assert_eq!(error.code, "budget_input_too_large");
        assert!(error.message.contains("Run allowance"));
    }

    #[test]
    fn first_input_is_checked_against_the_runs_own_allowance() {
        let fixture = Fixture::new(None);
        fixture.run("limited");
        let mut snapshot = fixture.harness.get_run("limited").unwrap();
        snapshot.spec.budget_group_id = None;
        snapshot.spec.budget.max_total_tokens = Some(100);
        let db = fixture.harness.inner.store.reader().unwrap();
        let check = |tokens| admission_pressure(&db, &snapshot, None, Some(tokens), true).unwrap();
        assert!(check(100).is_empty());
        let pressure = check(101);
        assert_eq!(pressure.len(), 1);
        assert_eq!(pressure[0]["scope"], "run");
        let error = wait_error(pressure, Some(101));
        assert_eq!(error.code, "budget_input_too_large");
        assert!(error.message.contains("Run allowance"));
        // Historical output estimates alone must not veto a request.
        assert!(admission_pressure(&db, &snapshot, None, Some(101), false).unwrap().is_empty());
    }

    #[test]
    fn unknown_forecasts_and_unlimited_groups_keep_existing_admission_semantics() {
        for limit in [None, Some(1)] {
            let fixture = Fixture::new(limit);
            fixture.run("run");
            assert!(fixture.admit("run", None, &RequestForecast::default()).is_some());
            assert!(fixture.harness.get_run("run").unwrap().finalization.is_none());
            assert_eq!(fixture.harness.budget_group("group").unwrap().usage.known_total_tokens, 0);
        }
        let fixture = Fixture::new(Some(10_000));
        fixture.run("known-route");
        let (turn, attempt) = fixture.admit("known-route", None, &forecast(800, 1_500, 1_500)).unwrap();
        fixture.settle("known-route", &turn, &attempt, Some(800));
        assert!(fixture.admit("known-route", None, &RequestForecast::default()).is_some());
        let db = fixture.harness.inner.store.reader().unwrap();
        assert_eq!(other_closing(&db, "group", "").unwrap(), (1_500, 0));
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "isolated PostgreSQL fixture; set AROS_TEST_PG_BIN and AROS_TEST_PG_SHARE"]
    fn migration_retains_closing_and_unknown_attempt_occupancy() {
        use aros_storage::{BackendConfig, PostgresConfig, StoreConfig, TlsMode};
        let mut fixture = Fixture::new(Some(10_000));
        for (id, estimate) in [("retained", 800), ("deleted", 900)] {
            fixture.run(id);
            let (turn, attempt) = fixture.admit(id, None, &forecast(estimate, 1_500, 1_500)).unwrap();
            fixture.harness.record_attempt_error(id, &turn, &attempt, &HarnessError::Provider("lost response".into()), "failed").unwrap();
        }
        fixture.harness.inner.store.mutate_state("retained", |_, state| {
            state.status = RunStatus::Paused;
            Ok(())
        }).unwrap();
        fixture.harness.finish_cancel("deleted").unwrap();
        let scope = fixture.harness.get_run("deleted").unwrap().spec.scope;
        fixture.harness.purge_runs("purge", &scope, &["deleted".into()], None).unwrap();
        let pg = postgres::Pg::launch();
        let reference = "AROS_CLOSING_STORAGE_FIXTURE";
        std::env::set_var(reference, format!("host=localhost port={} user=aros_fixture dbname=postgres", pg.port));
        let storage = StoreConfig { namespace: "closing_fixture".into(), backend: BackendConfig::Postgres(PostgresConfig {
            connection_ref: reference.into(), tls_mode: TlsMode::VerifyFull,
            tls_ca_file: Some(pg.directory.path().join("server.crt")), connect_timeout_ms: 3000, operation_timeout_ms: 10000,
        }) };
        let path = fixture.root.path().join("harness.sqlite");
        drop(fixture.harness);
        let receipt = Harness::migrate_sqlite_to_postgres(&path, &fixture.executor, &storage).unwrap();
        assert_eq!(receipt.rows["run_closing_reservations"], 1);
        assert_eq!(receipt.rows["retired_run_usage"], 1);
        fixture.harness = Harness::open_with_storage(&path, fixture.executor.clone(), crate::HarnessOptions::default(), storage).unwrap();
        {
            let db = fixture.harness.inner.store.reader().unwrap();
            assert_eq!(provisional(&db, "group", true).unwrap(), 1_700);
            assert_eq!(known_usage(&db, "group", true).unwrap(), (0, 2, 0));
            assert_eq!(other_closing(&db, "group", "").unwrap(), (1_500, 0));
            let limit = group_configuration(&db, "group").unwrap().max_total_tokens.unwrap();
            assert!(group_pressure(&db, "group", limit, Some(6_801)).unwrap().is_some());
        }
        fixture.harness.finish_cancel("retained").unwrap();
        let db = fixture.harness.inner.store.reader().unwrap();
        assert_eq!(other_closing(&db, "group", "").unwrap(), (0, 0));
        assert_eq!(provisional(&db, "group", true).unwrap(), 1_700);
    }
}
