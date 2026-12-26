//! Shared model budgets are enforced where physical attempts are admitted.
//! Domain callers choose the limit and membership; they do not duplicate usage.
use crate::{
    store::{emit, now, save_state},
    usage_scope::UsageScope,
    Harness, HarnessError, Result,
};
use aros_protocol::*;
use aros_storage::{params, Connection, OptionalExtension, Transaction};
use serde_json::{json, Value};

mod reservations;
mod settlements;
pub(crate) use settlements::{Owner as BudgetOwner, Settlements};
pub(crate) use reservations::{group_pressure as group_reservation_pressure, group_released as group_reservation_released,
    admission_pressure, release_rejected, wait_decision, wait_error, operation_estimate, pressure as reservation_pressure, provisional as provisional_usage,
    released as reservation_released, request_forecast, retain as retain_reservation,
    terminal as terminal_reservation, RequestForecast};

pub(crate) fn initialize(db: &Connection) -> Result<()> {
    db.execute_batch(crate::store::queries::BUDGET_SCHEMA)?;
    let has_source = db.prepare(crate::store::queries::USAGE_COLUMNS)?
        .query_map([], |r| r.get::<_, String>(1))?
        .collect::<std::result::Result<Vec<_>, _>>()?
        .iter().any(|name| name == "usage_source");
    if !has_source {
        db.execute_batch(crate::store::queries::ADD_USAGE_SOURCE)?;
    }
    reservations::initialize(db)?;
    db.execute(crate::store::queries::SEED_USAGE, [])?;
    // Normalize old attempts once. Terminal usage can be present in the durable
    // stream even when malformed content prevented a ModelReply from parsing.
    let pending = db.prepare(crate::store::queries::UNNORMALIZED_USAGE)?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    for attempt in pending {
        recover_attempt_usage(db, &attempt)?;
    }
    Ok(())
}

pub(crate) fn recover_attempt_usage(db: &Connection, attempt: &str) -> Result<Option<Usage>> {
    let (run, response, model, operation): (Option<String>, Option<String>, Option<String>, Option<String>) = db.query_row(
        crate::store::queries::ATTEMPT_USAGE_CONTEXT, [attempt], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)))?;
    let model: Option<ModelConfig> = model.map(|s| serde_json::from_str(&s)).transpose()?;
    let provider = model.as_ref().map_or("openai_compatible", |m| m.provider.as_str());
    let (usage, source) = if operation.is_some() {
        let raw = response.as_deref().map(serde_json::from_str).transpose()?.unwrap_or(Value::Null);
        (Some(crate::embeddings::usage(&raw)), if response.is_some() { "response" } else { "unreported" })
    } else if let Some(response) = response {
        (Some(crate::model::ModelClient::usage(provider, &serde_json::from_str(&response)?)), "response")
    } else {
        let values = db.prepare(crate::store::queries::ATTEMPT_STREAM_USAGE)?
            .query_map(params![run,attempt], |r| r.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let deltas: Vec<Value> = values.iter().map(|s| serde_json::from_str::<aros_protocol::RunEvent>(s).map(|event| event.data))
            .collect::<std::result::Result<_, _>>()?;
        let usage = crate::model::reported_usage::reported_usage(provider, &deltas);
        let source = if usage.is_some() { "stream" } else { "unreported" };
        (usage, source)
    };
    let counts = usage.clone().unwrap_or_default();
    db.execute(crate::store::queries::UPDATE_USAGE,
        params![attempt,counts.input_tokens,counts.output_tokens,counts.total_tokens,source])?;
    Ok(usage)
}

fn summary(db: &Connection, scope: UsageScope, id: &str) -> Result<UsageSummary> {
    let mut result = UsageSummary {
        total_tokens: Some(0),
        ..Default::default()
    };
    let mut unknown_count = 0_u64;
    for sql in scope.usage_queries() {
      let mut query = db.prepare(sql)?;
      let mut rows = query.query([id])?;
      while let Some(row) = rows.next()? {
        let status: String = row.get(1)?;
        if status == "requesting" {
            result.in_flight_attempt_ids.push(row.get(0)?);
            result.total_tokens = None;
            continue;
        }
        let input: Option<u64> = row.get(2)?;
        let output: Option<u64> = row.get(3)?;
        let total: Option<u64> = row.get(4)?;
        result.known_input_tokens = result.known_input_tokens.saturating_add(input.unwrap_or(0));
        result.known_output_tokens = result
            .known_output_tokens
            .saturating_add(output.unwrap_or(0));
        // Partial reports still establish consumed tokens. Keep the total
        // unknown while charging its known lower bound to the shared budget.
        let known = total.unwrap_or_else(|| input.unwrap_or(0).saturating_add(output.unwrap_or(0)));
        result.known_total_tokens = result.known_total_tokens.saturating_add(known);
        if total.is_none() {
            unknown_count = unknown_count.saturating_add(1);
            if scope != UsageScope::Account {
                result.unknown_attempt_ids.push(row.get(0)?);
            }
            result.total_tokens = None;
        }
      }
    }
    if scope != UsageScope::Run {
        for usage in crate::purge::retired_usage(db, scope, id)? {
            result.known_input_tokens=result.known_input_tokens.saturating_add(usage.known_input_tokens);
            result.known_output_tokens=result.known_output_tokens.saturating_add(usage.known_output_tokens);
            result.known_total_tokens=result.known_total_tokens.saturating_add(usage.known_total_tokens);
            unknown_count = unknown_count.saturating_add(
                usage.unknown_attempt_count.unwrap_or(usage.unknown_attempt_ids.len() as u64));
            if scope != UsageScope::Account {
                result.unknown_attempt_ids.extend(usage.unknown_attempt_ids);
            }
            result.in_flight_attempt_ids.extend(usage.in_flight_attempt_ids);
        }
    }
    if scope == UsageScope::Account {
        result.unknown_attempt_count = Some(unknown_count);
    }
    if unknown_count == 0 && result.in_flight_attempt_ids.is_empty() {
        result.total_tokens = Some(result.known_total_tokens);
    } else {
        result.total_tokens = None;
    }
    Ok(result)
}

pub(crate) fn run_usage(db: &Connection, id: &str) -> Result<UsageSummary> {
    summary(db, UsageScope::Run, id)
}

pub(crate) struct GroupConfiguration {
    pub scope: Scope,
    pub max_total_tokens: Option<u64>,
    pub revision: u64,
    pub session_id: Option<String>,
}

pub(crate) fn group_configuration(db: &Connection, id: &str) -> Result<GroupConfiguration> {
    let (scope, limit, revision, session_id): (String, Option<u64>, u64, Option<String>) = db
        .query_row(
            crate::store::queries::BUDGET_CONFIGURATION,
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?
        .ok_or_else(|| HarnessError::NotFound(format!("budget group {id}")))?;
    Ok(GroupConfiguration {
        scope: serde_json::from_str(&scope)?,
        max_total_tokens: limit,
        revision,
        session_id,
    })
}

/// A decision over the known consumption lower bound, not a complete usage report.
/// No limit means no usage read; configured limits aggregate inside the database.
pub(crate) fn exhausted(db: &Connection, id: &str, limit: Option<u64>) -> Result<bool> {
    let Some(limit) = limit else { return Ok(false) };
    Ok(db.query_row(
        crate::store::queries::BUDGET_EXHAUSTED,
        params![id, limit],
        |r| r.get(0),
    )?)
}

pub(crate) fn group_snapshot(db: &Connection, id: &str) -> Result<BudgetGroupSnapshot> {
    let configuration = group_configuration(db, id)?;
    Ok(BudgetGroupSnapshot {
        group_id: id.into(),
        scope: configuration.scope,
        max_total_tokens: configuration.max_total_tokens,
        revision: configuration.revision,
        usage: summary(db, UsageScope::Group, id)?,
        session_id: configuration.session_id,
    })
}

fn same_owner(a: &Scope, b: &Scope) -> bool {
    a.user_id == b.user_id && a.workspace_id == b.workspace_id
}

pub(crate) fn bind(db: &Transaction, run: &str, group: &str, scope: &Scope, session: Option<&str>) -> Result<()> {
    let selected = group_configuration(db, group)?;
    let matches = match selected.session_id.as_deref() {
        Some(owner) => same_owner(&selected.scope, scope) && session == Some(owner),
        None => same_owner(&selected.scope, scope)
            && (selected.scope.project_id.is_none() || selected.scope.project_id == scope.project_id),
    };
    if !matches {
        return Err(HarnessError::Conflict(
            "budget group and Run owners differ".into(),
        ));
    }
    let previous: Option<String> = db
        .query_row(
            crate::store::queries::RUN_BUDGET,
            [run],
            |r| r.get(0),
        )
        .optional()?;
    if previous.is_some_and(|old| old != group) {
        return Err(HarnessError::Conflict(
            "a Run cannot transfer its spent usage to a different group".into(),
        ));
    }
    db.execute(
        crate::store::queries::BIND_BUDGET,
        params![run, group],
    )?;
    Ok(())
}

/// Called inside the same transaction that creates the physical attempt.
/// Already admitted calls may still finish after a limit is reached; their
/// count and final consumption stay visible rather than guessed or discarded.
pub(crate) fn admission(db: &Transaction, run: &str) -> Result<Option<String>> {
    let group: Option<String> = db
        .query_row(
            crate::store::queries::RUN_BUDGET,
            [run],
            |r| r.get(0),
        )
        .optional()?;
    let Some(group) = group else { return Ok(None) };
    let configuration = group_configuration(db, &group)?;
    if exhausted(db, &group, configuration.max_total_tokens)? {
        return Ok(Some("shared model token budget reached".into()));
    }
    Ok(None)
}

fn replay(db: &Connection, id: &str, request: &Value) -> Result<Option<BudgetGroupSnapshot>> {
    let saved: Option<(String, String)> = db
        .query_row(
            crate::store::queries::BUDGET_COMMAND,
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    saved
        .map(|(old, response)| {
            if serde_json::from_str::<Value>(&old)? != *request {
                return Err(HarnessError::Conflict(
                    "budget command id reused with different content".into(),
                ));
            }
            Ok(serde_json::from_str(&response)?)
        })
        .transpose()
}
fn record(
    db: &Transaction,
    id: &str,
    request: &Value,
    response: &BudgetGroupSnapshot,
) -> Result<()> {
    db.execute(
        crate::store::queries::INSERT_BUDGET_COMMAND,
        params![
            id,
            serde_json::to_string(request)?,
            serde_json::to_string(response)?
        ],
    )?;
    Ok(())
}

impl Harness {
    pub fn account_model_requests_active(&self, user_id: &str) -> Result<u64> {
        Ok(self.inner.store.reader()?.query_row(
            crate::store::queries::ACCOUNT_MODEL_REQUESTS_ACTIVE, [user_id], |row| row.get(0))?)
    }

    pub fn account_usage_summary(&self, user_id: &str) -> Result<UsageSummary> {
        self.read_account_usage(user_id, false).map(|(usage, _)| usage)
    }

    pub fn account_usage_for_display(&self, user_id: &str) -> Result<(UsageSummary, crate::ReferenceCostInput)> {
        self.read_account_usage(user_id, true)
    }

    fn read_account_usage(&self, user_id: &str, reference: bool) -> Result<(UsageSummary, crate::ReferenceCostInput)> {
        if reference { self.prepare_reference_usage(UsageScope::Account, user_id)?; }
        let mut connection = self.inner.store.reader()?;
        let db = connection.snapshot_transaction()?;
        let scope = UsageScope::Account;
        let mut usage = summary(&db, scope, user_id)?;
        usage.costs = crate::costs::summary(&db, scope, user_id)?;
        crate::costs::cache::project(&db, scope, user_id, &mut usage)?;
        let mut prices = crate::ReferenceCostInput::default();
        if reference { prices.read(&db, scope, user_id)?; }
        db.commit()?;
        Ok((usage, prices))
    }

    pub fn ready_budget_group_members(&self,id:&str)->Result<Vec<String>> {
        let db=self.inner.store.reader()?;
        let mut query=db.prepare(crate::store::queries::READY_BUDGET_MEMBERS)?;
        let ids=query.query_map([id],|r|r.get::<_,String>(0))?.collect::<std::result::Result<Vec<_>,_>>()?;
        Ok(ids)
    }

    pub fn run_usage_summary(&self, id: &str) -> Result<UsageSummary> {
        self.run_usage_summaries(&[id.to_owned()])?.into_iter().next()
            .map(|entry| entry.usage).ok_or_else(|| HarnessError::NotFound(id.into()))
    }

    /// Batch page-level observations in one read snapshot without loading Run
    /// contexts or histories. Budget admission continues to use plain usage.
    pub fn run_usage_summaries(&self, ids: &[String]) -> Result<Vec<RunUsageEntry>> {
        self.read_run_usage(ids, false).map(|(items, _)| items)
    }

    pub fn run_work_summaries(&self, ids: &[String]) -> Result<Vec<RunWorkEntry>> {
        if ids.len() > 1000 {
            return Err(HarnessError::InvalidRequest("run_ids must contain at most 1000 entries".into()));
        }
        let mut connection = self.inner.store.reader()?;
        let db = connection.snapshot_transaction()?;
        let result = crate::work_statistics::project_batch(&db, ids, &now())?;
        db.commit()?;
        Ok(result)
    }

    pub fn run_usage_for_display(&self, ids: &[String]) -> Result<(Vec<RunUsageEntry>, crate::ReferenceCostInput)> {
        self.read_run_usage(ids, true)
    }

    fn read_run_usage(&self, ids: &[String], reference: bool) -> Result<(Vec<RunUsageEntry>, crate::ReferenceCostInput)> {
        if reference {
            for id in ids { self.prepare_reference_usage(UsageScope::Run, id)?; }
        }
        let mut connection = self.inner.store.reader()?;
        let db = connection.snapshot_transaction()?;
        let work: std::collections::HashMap<_, _> = crate::work_statistics::project_batch(&db, ids, &now())?
            .into_iter().map(|entry| (entry.run_id, entry.work)).collect();
        let mut result = Vec::with_capacity(ids.len());
        let mut prices = crate::ReferenceCostInput::default();
        for id in ids {
            let Some(work) = work.get(id) else { continue; };
            let mut usage = run_usage(&db, id)?;
            usage.costs = crate::costs::summary(&db, UsageScope::Run, id)?;
            crate::costs::cache::project(&db, UsageScope::Run, id, &mut usage)?;
            usage.work = Some(work.clone());
            if reference { prices.read(&db, UsageScope::Run, id)?; }
            result.push(RunUsageEntry {run_id: id.clone(), usage});
        }
        db.commit()?;
        Ok((result, prices))
    }
    pub fn budget_group(&self, id: &str) -> Result<BudgetGroupSnapshot> {
        self.read_budget_group(id, false).map(|(snapshot, _)| snapshot)
    }

    pub fn budget_group_for_display(&self, id: &str) -> Result<(BudgetGroupSnapshot, crate::ReferenceCostInput)> {
        self.read_budget_group(id, true)
    }

    fn read_budget_group(&self, id: &str, reference: bool) -> Result<(BudgetGroupSnapshot, crate::ReferenceCostInput)> {
        if reference { self.prepare_reference_usage(UsageScope::Group, id)?; }
        let mut connection = self.inner.store.reader()?;
        let db = connection.snapshot_transaction()?;
        let mut snapshot=group_snapshot(&db,id)?;
        snapshot.usage.costs=crate::costs::summary(&db,UsageScope::Group,id)?;
        crate::costs::cache::project(&db, UsageScope::Group, id, &mut snapshot.usage)?;
        let mut prices = crate::ReferenceCostInput::default();
        if reference { prices.read(&db, UsageScope::Group, id)?; }
        db.commit()?;
        Ok((snapshot, prices))
    }
    pub fn write_budget_group(
        &self,
        id: &str,
        request: BudgetGroupWrite,
    ) -> Result<BudgetGroupSnapshot> {
        crate::validate_id(id, "group_id")?;
        crate::validate_id(&request.command_id, "command_id")?;
        if let Some(session) = &request.session_id {
            crate::validate_id(session, "session_id")?;
        }
        if request.max_total_tokens == Some(0)
            || request.scope.user_id.is_empty()
            || request.scope.workspace_id.is_empty()
        {
            return Err(HarnessError::InvalidRequest(
                "a budget requires its owning scope and a positive token limit".into(),
            ));
        }
        let value = json!({"operation":"write","group_id":id,"request":request});
        let mut db = self
            .inner
            .store
            .connection
            .lock()
            .map_err(|_| HarnessError::LockPoisoned)?;
        let tx = db.transaction()?;
        if let Some(saved) = replay(&tx, &request.command_id, &value)? {
            return Ok(saved);
        }
        let old: Option<(String, u64)> = tx
            .query_row(
                crate::store::queries::BUDGET_REVISION,
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let revision = old.as_ref().map_or(0, |x| x.1);
        if request.expected_revision.is_some_and(|v| v != revision) {
            return Err(HarnessError::Conflict("budget revision changed".into()));
        }
        let session_owner: Option<String> = tx.query_row(
            crate::store::queries::BUDGET_SESSION_OWNER, [id], |r| r.get(0)
        ).optional()?;
        if session_owner.as_ref().zip(request.session_id.as_ref()).is_some_and(|(old, new)| old != new) {
            return Err(HarnessError::Conflict("budget Session owner cannot change".into()));
        }
        if let Some((scope, _)) = old {
            let scope: Scope = serde_json::from_str(&scope)?;
            let changing_project = scope != request.scope;
            if !same_owner(&scope, &request.scope) || (changing_project && request.session_id.is_none()) {
                return Err(HarnessError::Conflict("budget owner cannot change".into()));
            }
        }
        // Legacy groups acquire a stable Session owner only after their actual
        // members establish the same domain. Spent and in-flight usage stays put.
        if session_owner.is_none() {
            if let Some(session) = &request.session_id {
                let embeddings: bool = tx.query_row(aros_storage::Sql::new("workspace embedding budget owner",
                    "SELECT EXISTS(SELECT 1 FROM model_operations WHERE budget_group_id=?1)",
                    "SELECT EXISTS(SELECT 1 FROM model_operations WHERE budget_group_id=$1)"), [id], |r| r.get(0))?;
                if embeddings { return Err(HarnessError::Conflict("workspace model operations cannot transfer to a Session budget".into())); }
                let members = tx.prepare(crate::store::queries::BUDGET_MEMBERS)?
                    .query_map([id], |r| r.get::<_, String>(0))?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                for run in members {
                    let member = crate::store::get_state(&tx, &run)?;
                    if !same_owner(&member.spec.scope, &request.scope)
                        || member.spec.domain.session_id.as_deref() != Some(session)
                    {
                        return Err(HarnessError::Conflict("existing budget members belong to another Session".into()));
                    }
                }
            }
        }
        tx.execute(crate::store::queries::UPSERT_BUDGET,params![id,serde_json::to_string(&request.scope)?,request.max_total_tokens,revision+1])?;
        if let Some(session) = &request.session_id {
            tx.execute(crate::store::queries::BIND_BUDGET_SESSION, params![id,session])?;
        }
        let mut snapshot = group_snapshot(&tx, id)?;
        snapshot.usage.costs=crate::costs::summary(&tx,UsageScope::Group,id)?;
        let ready = snapshot.max_total_tokens
            .is_none_or(|limit| snapshot.usage.known_total_tokens < limit);
        let mut query = tx.prepare(crate::store::queries::BUDGET_MEMBERS)?;
        let ids = query
            .query_map([id], |r| r.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        drop(query);
        for run in ids {
            let mut current = crate::store::get_state(&tx, &run)?;
            if current.status == RunStatus::Waiting
                && current.waiting_reason.as_deref() == Some("budget_group")
                && ready
            {
                current.status = RunStatus::Ready;
                current.waiting_reason = None;
                current.error = None;
            }
            let event = json!({"group_id":id,"revision":snapshot.revision,"max_total_tokens":snapshot.max_total_tokens,"status":current.status});
            emit(&tx, &mut current, RunEventKind::BudgetGroupChanged, event)?;
            save_state(&tx, &current)?;
        }
        record(&tx, &request.command_id, &value, &snapshot)?;
        tx.commit()?;
        if revision > 0 && snapshot.max_total_tokens.is_none() {
            self.inner.settlements.limit_removed.notify_waiters();
        }
        self.inner.store.notify_state_change()?;
        Ok(snapshot)
    }
    pub fn bind_budget_group(
        &self,
        id: &str,
        request: BudgetGroupBindRequest,
    ) -> Result<BudgetGroupSnapshot> {
        crate::validate_id(&request.command_id, "command_id")?;
        let value = json!({"operation":"bind","group_id":id,"request":request});
        let mut db = self
            .inner
            .store
            .connection
            .lock()
            .map_err(|_| HarnessError::LockPoisoned)?;
        let tx = db.transaction()?;
        if let Some(saved) = replay(&tx, &request.command_id, &value)? {
            return Ok(saved);
        }
        for run in &request.run_ids {
            let mut snapshot = crate::store::get_state(&tx, run)?;
            bind(&tx, run, id, &snapshot.spec.scope, snapshot.spec.domain.session_id.as_deref())?;
            snapshot.spec.budget_group_id = Some(id.into());
            emit(
                &tx,
                &mut snapshot,
                RunEventKind::BudgetGroupChanged,
                json!({"group_id":id,"reason":"membership","at":now()}),
            )?;
            save_state(&tx, &snapshot)?;
        }
        let mut snapshot = group_snapshot(&tx, id)?;
        snapshot.usage.costs=crate::costs::summary(&tx,UsageScope::Group,id)?;
        record(&tx, &request.command_id, &value, &snapshot)?;
        tx.commit()?;
        self.inner.store.notify_state_change()?;
        Ok(snapshot)
    }
}

#[cfg(test)]
mod usage_tests {
    use super::*;

    #[test]
    fn failed_attempt_usage_survives_normalization_without_changing_outcome() {
        let root = std::env::temp_dir().join(format!("aros-usage-{}", uuid::Uuid::new_v4()));
        let store = crate::store::Store::open(&root.join("harness.sqlite")).unwrap();
        let db = store.connection.lock().unwrap();
        db.execute(aros_storage::Sql::new("SQLite unit fixture","INSERT INTO runs VALUES('run','{}')", ""), []).unwrap();
        db.execute(aros_storage::Sql::new("SQLite unit fixture","INSERT INTO turns(turn_id,run_id,ordinal,status,request) VALUES('turn','run',1,'retryable','{}')", ""), []).unwrap();
        for attempt in ["reported", "truncated"] {
            db.execute(aros_storage::Sql::new("SQLite unit fixture","INSERT INTO model_attempts(attempt_id,turn_id,status,started_at) VALUES(?1,'turn','failed','now')", ""), [attempt]).unwrap();
        }
        let event = json!({"event_id":"reported-usage","run_id":"run","seq":1,"occurred_at":"2026-12-02T00:00:00Z",
          "kind":"model_delta","data":{"attempt_id":"reported","event_type":"message","data":{
            "choices":[{"finish_reason":"tool_calls"}],
            "usage":{"prompt_tokens":31,"completion_tokens":7,"total_tokens":38}
        }}});
        db.execute(aros_storage::Sql::new("SQLite unit fixture","INSERT INTO events(run_id,seq,event) VALUES('run',1,?1)", ""), [event.to_string()]).unwrap();
        initialize(&db).unwrap();
        initialize(&db).unwrap();
        let usage = run_usage(&db, "run").unwrap();
        assert_eq!(usage.known_total_tokens, 38);
        assert_eq!(usage.known_input_tokens, 31);
        assert_eq!(usage.known_output_tokens, 7);
        assert_eq!(usage.unknown_attempt_ids, ["truncated"]);
        assert_eq!(usage.total_tokens, None);
        let failures: u64 = db.query_row(aros_storage::Sql::new("SQLite unit fixture","SELECT count(*) FROM model_attempts WHERE status='failed' AND response IS NULL", ""), [], |r| r.get(0)).unwrap();
        assert_eq!(failures, 2);
        assert_eq!(recover_attempt_usage(&db, "reported").unwrap().unwrap().total_tokens, Some(38));
        assert_eq!(run_usage(&db, "run").unwrap().known_total_tokens, 38);
        drop(db);
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }
}
