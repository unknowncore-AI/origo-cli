//! Permanent deletion is a resumable command over existing Run/execution owners.
//! Only consumption and command identity survive; no prompt, result or process output does.
use crate::{budgets, costs, store, Harness, HarnessError, Result};
use aros_protocol::*;
use aros_storage::{params, Connection, OptionalExtension, Sql, Transaction};
use serde_json::{json, Value};
use std::collections::BTreeSet;

pub(crate) const SCHEMA: Sql<'static> = Sql::new("retired Run accounting",
    "CREATE TABLE IF NOT EXISTS retired_run_usage(run_id TEXT PRIMARY KEY,scope TEXT NOT NULL,group_id TEXT,usage TEXT,costs TEXT);CREATE INDEX IF NOT EXISTS retired_usage_group ON retired_run_usage(group_id);CREATE INDEX IF NOT EXISTS purge_session_commands ON command_receipts(json_extract(request,'$.request.scope.user_id'),json_extract(request,'$.request.scope.workspace_id'),json_extract(request,'$.request.session_id')) WHERE json_extract(request,'$.op')='purge';",
    "CREATE TABLE IF NOT EXISTS retired_run_usage(run_id TEXT PRIMARY KEY,scope TEXT NOT NULL,group_id TEXT,usage TEXT,costs TEXT);CREATE INDEX IF NOT EXISTS retired_usage_group ON retired_run_usage(group_id);CREATE INDEX IF NOT EXISTS purge_session_commands ON command_receipts((index_data::jsonb#>>'{request,scope,user_id}'),(index_data::jsonb#>>'{request,scope,workspace_id}'),(index_data::jsonb#>>'{request,session_id}')) WHERE index_data::jsonb->>'op'='purge';");

pub(crate) fn initialize(db: &aros_storage::Connection) -> Result<()> {
    db.execute_batch(SCHEMA)?;
    let columns = db.prepare(Sql::new("retired usage columns", "PRAGMA table_info(retired_run_usage)",
        "SELECT ordinal_position,column_name FROM information_schema.columns WHERE table_schema=current_schema() AND table_name='retired_run_usage' ORDER BY ordinal_position"))?
        .query_map([], |row| row.get::<_, String>(1))?.collect::<std::result::Result<Vec<_>, _>>()?;
    if !columns.iter().any(|name| name == "provisional_tokens") {
        db.execute_batch(Sql::new("retired provisional usage migration",
            "ALTER TABLE retired_run_usage ADD COLUMN provisional_tokens INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE retired_run_usage ADD COLUMN provisional_tokens BIGINT NOT NULL DEFAULT 0"))?;
    }
    Ok(())
}

pub(crate) fn check_admission(db: &Connection, spec: &RunSpec) -> Result<()> {
    let retired: bool = db.query_row(
        Sql::new(
            "retired Run identity",
            "SELECT EXISTS(SELECT 1 FROM retired_run_usage WHERE run_id=?1)",
            "SELECT EXISTS(SELECT 1 FROM retired_run_usage WHERE run_id=$1)",
        ),
        [&spec.run_id],
        |r| r.get(0),
    )?;
    let session: bool = db.query_row(Sql::new("retired Session identity",
        "SELECT EXISTS(SELECT 1 FROM command_receipts WHERE json_extract(request,'$.op')='purge' AND json_extract(request,'$.request.scope.user_id')=?1 AND json_extract(request,'$.request.scope.workspace_id')=?2 AND json_extract(request,'$.request.session_id')=?3)",
        "SELECT EXISTS(SELECT 1 FROM command_receipts WHERE index_data::jsonb->>'op'='purge' AND index_data::jsonb#>>'{request,scope,user_id}'=$1 AND index_data::jsonb#>>'{request,scope,workspace_id}'=$2 AND index_data::jsonb#>>'{request,session_id}'=$3)"),
        params![spec.scope.user_id,spec.scope.workspace_id,spec.domain.session_id], |r| r.get(0))?;
    if retired || session {
        return Err(HarnessError::Conflict(
            "Run or Session is permanently deleted or being purged".into(),
        ));
    }
    Ok(())
}

fn selection(
    db: &Connection,
    scope: &Scope,
    requested: &[String],
    session: Option<&str>,
) -> Result<(Vec<String>, Vec<String>)> {
    crate::validate_id(&scope.user_id, "scope.user_id")?;
    crate::validate_id(&scope.workspace_id, "scope.workspace_id")?;
    if let Some(session) = session {
        crate::validate_id(session, "session_id")?;
    }
    let mut ids: BTreeSet<String> = requested.iter().cloned().collect();
    if let Some(session) = session {
        let mut q=db.prepare(Sql::new("Session deletion Runs",
            "SELECT run_id FROM runs WHERE json_extract(snapshot,'$.spec.scope.user_id')=?1 AND json_extract(snapshot,'$.spec.scope.workspace_id')=?2 AND json_extract(snapshot,'$.spec.scope.project_id') IS ?3 AND json_extract(snapshot,'$.spec.domain.session_id')=?4",
            "SELECT run_id FROM runs WHERE snapshot::jsonb#>>'{spec,scope,user_id}'=$1 AND snapshot::jsonb#>>'{spec,scope,workspace_id}'=$2 AND snapshot::jsonb#>>'{spec,scope,project_id}' IS NOT DISTINCT FROM $3::text AND snapshot::jsonb#>>'{spec,domain,session_id}'=$4"))?;
        ids.extend(
            q.query_map(
                params![scope.user_id, scope.workspace_id, scope.project_id, session],
                |r| r.get::<_, String>(0),
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?,
        );
    }
    let mut missing = Vec::new();
    for id in &ids {
        crate::validate_id(id, "run_id")?;
        let identity: Option<String>=db.query_row(Sql::new("purge Run owner",
            "SELECT json_extract(snapshot,'$.spec.scope') FROM runs WHERE run_id=?1 UNION ALL SELECT scope FROM retired_run_usage WHERE run_id=?1 LIMIT 1",
            "SELECT (snapshot::jsonb#>'{spec,scope}')::text FROM runs WHERE run_id=$1 UNION ALL SELECT scope FROM retired_run_usage WHERE run_id=$1 LIMIT 1"),[id],|r|r.get(0)).optional()?;
        match identity {
            Some(value) if serde_json::from_str::<Scope>(&value)? != *scope => {
                return Err(HarnessError::Conflict(format!(
                    "Run {id} belongs to another scope"
                )))
            }
            None => missing.push(id.clone()),
            _ => (),
        }
    }
    Ok((ids.into_iter().collect(), missing))
}

impl Harness {
    pub fn preview_run_purge(
        &self,
        scope: &Scope,
        runs: &[String],
        session: Option<&str>,
    ) -> Result<RunPurgePreview> {
        let (ids, missing) = {
            let db = self.inner.store.reader()?;
            selection(&db, scope, runs, session)?
        };
        let (pending_runs, pending_executions) = self.purge_pending(&ids)?;
        Ok(RunPurgePreview {
            run_ids: ids,
            missing_run_ids: missing,
            pending_runs,
            pending_executions,
        })
    }

    fn purge_pending(&self, ids: &[String]) -> Result<(Vec<String>, Vec<String>)> {
        let driving = self
            .inner
            .driving
            .lock()
            .map_err(|_| HarnessError::LockPoisoned)?
            .clone();
        let mut runs = Vec::new();
        for id in ids {
            match self.inner.store.get_state(id) {
                Ok(run) if !store::terminal(&run.status) || driving.contains(id) => {
                    runs.push(id.clone())
                }
                Err(HarnessError::NotFound(_)) => (),
                Err(e) => return Err(e),
                _ => (),
            }
        }
        let mut executions = self
            .inner
            .executor
            .pending_owned_purge_ids(ids)
            .map_err(execution)?;
        executions.extend(
            self.inner
                .mcp
                .pending_run_invocations(ids)
                .map_err(crate::mcp_tools::error)?
                .into_iter()
                .map(|id| format!("mcp:{id}")),
        );
        Ok((runs, executions))
    }

    pub async fn advance_run_purge_mcp(&self, runs: &[String]) -> Result<()> {
        self.inner
            .mcp
            .advance_run_purge(runs)
            .await
            .map_err(crate::mcp_tools::error)
    }

    pub fn purge_runs(
        &self,
        command: &str,
        scope: &Scope,
        requested: &[String],
        session: Option<&str>,
    ) -> Result<RunPurgeResult> {
        crate::validate_id(command, "command_id")?;
        let request = json!({"op":"purge","request":{"command_id":command,"scope":scope,"run_ids":requested,"session_id":session}});
        let mut result = {
            let mut db = self
                .inner
                .store
                .connection
                .lock()
                .map_err(|_| HarnessError::LockPoisoned)?;
            let tx = db.transaction()?;
            let old: Option<(String, String)> = tx
                .query_row(store::queries::COMMAND_RECEIPT, [command], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })
                .optional()?;
            if let Some((old, value)) = old {
                if serde_json::from_str::<Value>(&old)? != request {
                    return Err(HarnessError::Conflict(
                        "purge command_id reused with different content".into(),
                    ));
                }
                let value: RunPurgeResult = serde_json::from_str(&value)?;
                if value.status == RunPurgeStatus::Completed {
                    return Ok(value);
                }
                value
            } else {
                let (ids, _) = selection(&tx, scope, requested, session)?;
                let value = RunPurgeResult {
                    command_id: command.into(),
                    run_ids: ids.clone(),
                    ..Default::default()
                };
                for id in &ids {
                    tx.execute(Sql::new("reserve retired Run identity",
                        "INSERT INTO retired_run_usage(run_id,scope) VALUES(?1,?2) ON CONFLICT(run_id) DO NOTHING",
                        "INSERT INTO retired_run_usage(run_id,scope) VALUES($1,$2) ON CONFLICT(run_id) DO NOTHING"),params![id,serde_json::to_string(scope)?])?;
                }
                tx.execute(
                    store::queries::INSERT_COMMAND_RECEIPT,
                    params![command, request.to_string(), serde_json::to_string(&value)?, store::content_index::command(&request)],
                )?;
                tx.commit()?;
                value
            }
        };
        let ids = result.run_ids.clone();
        self.inner
            .mcp
            .freeze_run_purge(&ids)
            .map_err(crate::mcp_tools::error)?;
        for id in &ids {
            match self.inner.store.get_state(id) {
                Ok(_) => {
                    self.control_command(
                        id,
                        "cancel",
                        ControlRequest {
                            command_id: format!("purge-cancel:{command}:{id}"),
                            expected_revision: None,
                        },
                    )?;
                    self.cancel_executions(id)?;
                }
                Err(HarnessError::NotFound(_)) => (),
                Err(e) => return Err(e),
            }
        }
        let (runs, executions) = self.purge_pending(&ids)?;
        result.pending_runs = runs;
        result.pending_executions = executions;
        if !result.pending_runs.is_empty() || !result.pending_executions.is_empty() {
            return Ok(result);
        }
        // Join each existing output observer before removing its native files.
        let execution_ids = self
            .inner
            .executor
            .all_owned_execution_ids(&ids)
            .map_err(execution)?;
        for id in &execution_ids {
            let slot = self.inner.job_observations.slot(&id)?;
            let _claim = slot.lock.lock().map_err(|_| HarnessError::LockPoisoned)?;
            if !self
                .inner
                .executor
                .purge_owned_execution(&id, &ids)
                .map_err(execution)?
            {
                result.pending_executions.push(id.clone());
            }
        }
        if !result.pending_executions.is_empty() {
            return Ok(result);
        }
        result.pending_executions.extend(
            self.inner
                .mcp
                .purge_run_invocations(&ids)
                .map_err(crate::mcp_tools::error)?
                .into_iter()
                .map(|id| format!("mcp:{id}")),
        );
        if !result.pending_executions.is_empty() {
            return Ok(result);
        }
        let driving = self
            .inner
            .driving
            .lock()
            .map_err(|_| HarnessError::LockPoisoned)?;
        if ids.iter().any(|id| driving.contains(id)) {
            result.pending_runs = ids
                .iter()
                .filter(|id| driving.contains(*id))
                .cloned()
                .collect();
            return Ok(result);
        }
        let mut db = self
            .inner
            .store
            .connection
            .lock()
            .map_err(|_| HarnessError::LockPoisoned)?;
        let tx = db.transaction()?;
        redact_job_controls(&tx, &ids, &execution_ids)?;
        for id in &ids {
            delete_run(&tx, id)?;
        }
        result.status = RunPurgeStatus::Completed;
        tx.execute(
            Sql::new(
                "complete Run purge receipt",
                "UPDATE command_receipts SET snapshot=?2 WHERE command_id=?1",
                "UPDATE command_receipts SET snapshot=$2 WHERE command_id=$1",
            ),
            params![command, serde_json::to_string(&result)?],
        )?;
        tx.commit()?;
        drop(db);
        drop(driving);
        self.inner.store.notify_state_change()?;
        Ok(result)
    }
}

fn execution(e: aros_execution::ExecutionError) -> HarnessError {
    HarnessError::Execution(e.to_string())
}

pub(crate) fn retired_usage(db: &Connection, scope: crate::usage_scope::UsageScope, id: &str) -> Result<Vec<UsageSummary>> {
    let (sqlite, postgres) = scope.retired();
    let mut q = db.prepare(Sql::new(
        "retired shared consumption",
        &format!("SELECT usage FROM retired_run_usage WHERE {sqlite} AND usage IS NOT NULL"),
        &format!("SELECT usage FROM retired_run_usage WHERE {postgres} AND usage IS NOT NULL"),
    ))?;
    q.query_map([id], |r| r.get::<_, String>(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?
        .into_iter()
        .map(|s| serde_json::from_str(&s).map_err(Into::into))
        .collect()
}

pub(crate) fn retired_costs(db: &Connection, scope: crate::usage_scope::UsageScope, id: &str) -> Result<Vec<CostSummary>> {
    let (sqlite, postgres) = scope.retired();
    let mut q = db.prepare(Sql::new(
        "retired shared costs",
        &format!("SELECT costs FROM retired_run_usage WHERE {sqlite} AND costs IS NOT NULL"),
        &format!("SELECT costs FROM retired_run_usage WHERE {postgres} AND costs IS NOT NULL"),
    ))?;
    q.query_map([id], |r| r.get::<_, String>(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?
        .into_iter()
        .map(|s| serde_json::from_str(&s).map_err(Into::into))
        .collect()
}

// Control commands retain their accepted intent so replay cannot control newly
// created jobs. Remove deleted results from their saved pages and pending targets.
fn redact_job_controls(tx: &Transaction<'_>, runs: &[String], executions: &[String]) -> Result<()> {
    let run_json = serde_json::to_string(runs)?;
    let execution_json = serde_json::to_string(executions)?;
    let mut q=tx.prepare(Sql::new("job control receipts containing removed work",
        "SELECT command_id,request,response FROM job_delivery_commands WHERE json_extract(request,'$.op')='control_jobs' AND (EXISTS(SELECT 1 FROM json_each(request,'$.execution_ids') e JOIN json_each(?2) d ON e.value=d.value) OR EXISTS(SELECT 1 FROM json_each(response,'$.items') e JOIN json_each(?1) d ON json_extract(e.value,'$.origin_run_id')=d.value) OR EXISTS(SELECT 1 FROM json_each(response,'$.active_executions') e JOIN json_each(?1) d ON json_extract(e.value,'$.origin_run_id')=d.value))",
        "SELECT command_id,request,response FROM job_delivery_commands WHERE request::jsonb->>'op'='control_jobs' AND (EXISTS(SELECT 1 FROM jsonb_array_elements_text(request::jsonb->'execution_ids') e JOIN jsonb_array_elements_text($2::jsonb) d ON e.value=d.value) OR EXISTS(SELECT 1 FROM jsonb_array_elements_text(index_data::jsonb->'page_origin_run_ids') e JOIN jsonb_array_elements_text($1::jsonb) d ON e.value=d.value))"))?;
    let rows = q
        .query_map(params![run_json, execution_json], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    drop(q);
    for (id, request, response) in rows {
        let mut request: Value = serde_json::from_str(&request)?;
        let mut removed: BTreeSet<String> = executions.iter().cloned().collect();
        let response = if response == "null" {
            response
        } else {
            let mut page: JobPage = serde_json::from_str(&response)?;
            page.items.retain(|item| {
                if runs.contains(&item.origin_run_id) {
                    removed.insert(item.execution_id.clone());
                    false
                } else {
                    true
                }
            });
            page.active_executions.retain(|item| {
                if runs.contains(&item.origin_run_id) {
                    removed.insert(item.execution_id.clone());
                    false
                } else {
                    true
                }
            });
            page.producer_runs.retain(|run| !runs.contains(&run.run_id));
            serde_json::to_string(&page)?
        };
        if let Some(ids) = request["execution_ids"].as_array_mut() {
            ids.retain(|id| id.as_str().is_none_or(|id| !removed.contains(id)));
        }
        tx.execute(
            Sql::new(
                "remove purged job bodies from command replay",
                "UPDATE job_delivery_commands SET request=?2,response=?3,index_data=?4 WHERE command_id=?1",
                "UPDATE job_delivery_commands SET request=$2,response=$3,index_data=$4 WHERE command_id=$1",
            ),
            params![id, request.to_string(), response,
                store::content_index::job_command(&serde_json::from_str(&response)?)],
        )?;
    }
    Ok(())
}

fn delete_run(tx: &Transaction<'_>, id: &str) -> Result<()> {
    let exists: bool = tx.query_row(store::queries::RUN_EXISTS, [id], |r| r.get(0))?;
    if !exists {
        return Ok(());
    }
    let state = store::get_state(tx, id)?;
    if !store::terminal(&state.status) {
        return Err(HarnessError::Conflict(
            "Run became active during purge".into(),
        ));
    }
    tx.execute_batch(store::queries::CONTEXT_SCHEMA)?;
    let mut usage = budgets::run_usage(tx, id)?;
    if !usage.in_flight_attempt_ids.is_empty() {
        return Err(HarnessError::Conflict(
            "model attempt consumption is not final".into(),
        ));
    }
    let costs = costs::summary(tx, crate::usage_scope::UsageScope::Run, id)?;
    costs::cache::project(tx, crate::usage_scope::UsageScope::Run, id, &mut usage)?;
    let group: Option<String> = tx
        .query_row(store::queries::RUN_BUDGET, [id], |r| r.get(0))
        .optional()?;
    tx.execute(
        Sql::new(
            "retain spent model budget",
            "UPDATE retired_run_usage SET group_id=?2,usage=?3,costs=?4,provisional_tokens=?5 WHERE run_id=?1",
            "UPDATE retired_run_usage SET group_id=$2,usage=$3,costs=$4,provisional_tokens=$5 WHERE run_id=$1",
        ),
        params![
            id,
            group,
            serde_json::to_string(&usage)?,
            serde_json::to_string(&costs)?,
            budgets::provisional_usage(tx, id, false)?
        ],
    )?;
    tx.execute(
        Sql::new(
            "delete native command contexts",
            "DELETE FROM command_receipts WHERE json_extract(snapshot,'$.spec.run_id')=?1",
            "DELETE FROM command_receipts WHERE snapshot::jsonb#>>'{spec,run_id}'=$1",
        ),
        [id],
    )?;
    tx.execute(Sql::new("delete delivered job command bodies","DELETE FROM job_delivery_commands WHERE json_extract(response,'$.origin_run_id')=?1 OR json_extract(request,'$.request.target_run_id')=?1","DELETE FROM job_delivery_commands WHERE index_data::jsonb->>'origin_run_id'=$1 OR request::jsonb#>>'{request,target_run_id}'=$1"),[id])?;
    tx.execute(
        Sql::new(
            "delete native job outputs",
            "DELETE FROM job_results WHERE json_extract(payload,'$.origin_run_id')=?1",
            "DELETE FROM job_results WHERE index_data::jsonb->>'origin_run_id'=$1",
        ),
        [id],
    )?;
    for table in ["attempt_models", "attempt_usage", "attempt_costs"] {
        let a=format!("DELETE FROM {table} WHERE attempt_id IN (SELECT a.attempt_id FROM model_attempts a JOIN turns t ON t.turn_id=a.turn_id WHERE t.run_id=?1)");
        let b=format!("DELETE FROM {table} WHERE attempt_id IN (SELECT a.attempt_id FROM model_attempts a JOIN turns t ON t.turn_id=a.turn_id WHERE t.run_id=$1)");
        tx.execute(Sql::new("delete native attempt child", &a, &b), [id])?;
    }
    tx.execute(Sql::new("delete native attempts","DELETE FROM model_attempts WHERE turn_id IN (SELECT turn_id FROM turns WHERE run_id=?1)","DELETE FROM model_attempts WHERE turn_id IN (SELECT turn_id FROM turns WHERE run_id=$1)"),[id])?;
    for table in [
        "tool_calls",
        "turns",
        "inputs",
        "events",
        "context_archives",
        "run_contexts",
        "run_messages",
        "run_directory",
        "research_run_bindings",
        "run_imports",
        "imported_attempt_usage",
        "run_budget_groups",
        "run_domain_pauses",
        "job_watches",
        "runs",
    ] {
        let a = format!("DELETE FROM {table} WHERE run_id=?1");
        let b = format!("DELETE FROM {table} WHERE run_id=$1");
        tx.execute(Sql::new("delete native Run-owned rows", &a, &b), [id])?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
