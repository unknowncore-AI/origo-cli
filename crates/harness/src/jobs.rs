//! Scoped views and control over existing execution watches. The Run owns the
//! immutable research identity; Execution owns receipt and native control.
use crate::{Harness, HarnessError, Result};
use aros_protocol::*;
use aros_storage::{params, OptionalExtension, Sql};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

mod owned;
mod selection;

#[derive(Serialize, Deserialize)]
pub(crate) struct ControlCommand {
    op: String,
    request: JobControlRequest,
    sequence: u64,
    execution_ids: Vec<String>,
    #[serde(default)]
    admission_only: bool,
}

impl Harness {
    /// Exact Scope includes project (omission means no project). Omitting Loop
    /// deliberately selects the Session; supplying it never leaks older jobs.
    pub fn jobs(
        &self,
        scope: &Scope,
        session: &str,
        agent_loop: Option<&str>,
        outstanding: bool,
        after: Option<&str>,
        limit: usize,
    ) -> Result<JobPage> {
        self.selected_jobs(scope, session, agent_loop, None, None, outstanding, after, limit)
    }

    /// Restrict all receipts and producers to one persistent research task.
    pub fn jobs_in_domain(
        &self,
        scope: &Scope,
        session: &str,
        agent_loop: Option<&str>,
        domain: &str,
        outstanding: bool,
        after: Option<&str>,
        limit: usize,
    ) -> Result<JobPage> {
        self.selected_jobs(scope, session, agent_loop, Some(domain), None, outstanding, after, limit)
    }

    pub fn jobs_for_run(
        &self,
        scope: &Scope,
        session: &str,
        agent_loop: Option<&str>,
        origin_run: &str,
        outstanding: bool,
        after: Option<&str>,
        limit: usize,
    ) -> Result<JobPage> {
        self.selected_jobs(scope, session, agent_loop, None, Some(origin_run), outstanding, after, limit)
    }

    pub fn selected_jobs(
        &self,
        scope: &Scope,
        session: &str,
        agent_loop: Option<&str>,
        domain: Option<&str>,
        origin_run: Option<&str>,
        outstanding: bool,
        after: Option<&str>,
        limit: usize,
    ) -> Result<JobPage> {
        validate_scope(scope, session, agent_loop)?;
        if let Some(domain) = domain { crate::validate_id(domain, "domain_id")?; }
        if let Some(origin_run) = origin_run { crate::validate_id(origin_run, "origin_run_id")?; }
        if limit == 0 || limit > 1000 {
            return Err(HarnessError::InvalidRequest(
                "job page limit must be 1..=1000".into(),
            ));
        }
        let selection = selection::Selection { scope, session, agent_loop, domain, origin_run, outstanding };
        let cursor = selection.decode(after)?;
        let after = cursor.as_deref();
        let (rows, producers, identities, admitted) = {
            let mut db = self.inner.store.reader()?;
            let snapshot = db.snapshot_transaction()?;
            let mut query = snapshot.prepare(crate::store::queries::SCOPED_JOBS)?;
            let rows = query
                .query_map(
                    params![
                        scope.user_id,
                        scope.workspace_id,
                        scope.project_id,
                        session,
                        agent_loop,
                        outstanding,
                        after,
                        (limit + 1) as u64,
                        domain,
                        origin_run
                    ],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, String>(3)?,
                            row.get::<_, Option<String>>(4)?,
                            row.get::<_, bool>(5)?,
                        ))
                    },
                )?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let mut query = snapshot.prepare(crate::store::queries::JOB_PRODUCERS)?;
            let producers = query
                .query_map(
                    params![
                        scope.user_id,
                        scope.workspace_id,
                        scope.project_id,
                        session,
                        agent_loop,
                        domain,
                        origin_run
                    ],
                    |row| row.get::<_, String>(0),
                )?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let mut query = snapshot.prepare(crate::store::queries::JOB_RUN_IDENTITIES)?;
            let identities = query
                .query_map(
                    params![
                        scope.user_id,
                        scope.workspace_id,
                        scope.project_id,
                        session,
                        agent_loop,
                        domain,
                        origin_run
                    ],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                )?
                .collect::<std::result::Result<BTreeMap<_, _>, _>>()?;
            let mut query = snapshot.prepare(crate::store::queries::ADMITTED_EXECUTIONS)?;
            let admitted = query
                .query_map(
                    params![
                        scope.user_id,
                        scope.workspace_id,
                        scope.project_id,
                        session,
                        agent_loop,
                        domain,
                        origin_run
                    ],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                )?
                .collect::<std::result::Result<BTreeMap<_, _>, _>>()?;
            (rows, producers, identities, admitted)
        };
        let has_more = rows.len() > limit;
        let mut items = Vec::new();
        for (
            execution_id,
            origin_run_id,
            origin_tool_call_id,
            domain,
            delivery,
            delivery_pending,
        ) in rows.into_iter().take(limit)
        {
            let receipt = self
                .inner
                .executor
                .receipt_observed(&execution_id)
                .map_err(execution)?;
            let control = self
                .inner
                .executor
                .job_control(&execution_id, receipt.as_ref())
                .map_err(execution)?;
            items.push(JobState {
                execution_id,
                origin_run_id,
                origin_tool_call_id,
                scope: scope.clone(),
                domain: serde_json::from_str(&domain)?,
                receipt,
                control,
                delivery_pending,
                delivery: delivery
                    .map(|payload| serde_json::from_str(&payload))
                    .transpose()?,
            });
        }
        let producer_runs = producers
            .iter()
            .map(|id| self.run_control_state(id))
            .collect::<Result<Vec<_>>>()?;
        let runs = identities.keys().cloned().collect::<Vec<_>>();
        let mut native = self
            .inner
            .executor
            .active_owned_receipts(&runs)
            .map_err(execution)?
            .into_iter()
            .map(|(id, run, receipt)| (id, (run, receipt)))
            .collect::<BTreeMap<_, _>>();
        for (id, run) in admitted {
            if !native.contains_key(&id) {
                let receipt = self
                    .inner
                    .executor
                    .receipt_observed(&id)
                    .map_err(execution)?;
                if !receipt
                    .as_ref()
                    .is_some_and(|receipt| receipt.status.is_terminal())
                {
                    native.insert(id, (run, receipt));
                }
            }
        }
        let active_executions = native
            .into_iter()
            .map(|(execution_id, (origin_run_id, receipt))| {
                let control = self
                    .inner
                    .executor
                    .job_control(&execution_id, receipt.as_ref())
                    .map_err(execution)?;
                Ok(OwnedExecution {
                    execution_id,
                    origin_run_id: origin_run_id.clone(),
                    scope: scope.clone(),
                    domain: serde_json::from_str(&identities[&origin_run_id])?,
                    receipt,
                    control,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(JobPage {
            next_after: items
                .last()
                .map(|item| item.execution_id.clone())
                .or_else(|| after.map(str::to_owned))
                .map(|position| selection.encode(position)).transpose()?,
            items,
            has_more,
            producer_runs,
            active_executions,
        })
    }

    /// Admit one stable Session/Loop command. Its ordered intent and targets
    /// live in the existing job-command table before any filesystem control.
    /// Host recovery completes partial commands; older retries cannot reverse
    /// a newer action. The response is the first 100 jobs, not a completion claim.
    pub fn control_jobs(&self, request: JobControlRequest) -> Result<JobPage> {
        crate::validate_id(&request.command_id, "command_id")?;
        if let Some(origin_run) = &request.origin_run_id {
            crate::validate_id(origin_run, "origin_run_id")?;
        }
        validate_scope(
            &request.scope,
            &request.session_id,
            request.loop_id.as_deref(),
        )?;
        let command = {
            let mut db = self
                .inner
                .store
                .connection
                .lock()
                .map_err(|_| HarnessError::LockPoisoned)?;
            let tx = db.transaction()?;
            if let Some((body, response)) = tx
                .query_row(
                    crate::store::queries::JOB_COMMAND,
                    [&request.command_id],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                )
                .optional()?
            {
                let command: ControlCommand = serde_json::from_str(&body).map_err(|_| {
                    HarnessError::Conflict("command_id already belongs to a job delivery".into())
                })?;
                if command.admission_only || command.request != request {
                    return Err(HarnessError::Conflict(
                        "command_id already has another job control request".into(),
                    ));
                }
                if response != "null" {
                    return Ok(serde_json::from_str(&response)?);
                }
                command
            } else {
                let command = reserve_control(&tx, request, &self.inner.executor, false)?;
                tx.commit()?;
                command
            }
        };
        self.inner.store.job_notification.notify_waiters();
        self.inner.store.notification.notify_waiters();
        self.apply_job_control(command)
    }

    pub(crate) fn apply_job_control(&self, command: ControlCommand) -> Result<JobPage> {
        let mut failed = None;
        for id in &command.execution_ids {
            let result = if command.admission_only {
                self.inner.executor.control_admission(
                    id, command.request.action == JobControlAction::Pause, command.sequence,
                )
            } else {
                self.inner.executor.control_job(id, command.request.action, command.sequence)
            };
            if let Err(error) = result {
                failed.get_or_insert_with(|| execution(error));
            }
        }
        if let Some(error) = failed {
            return Err(error);
        }
        let request = &command.request;
        let page = self.selected_jobs(
            &request.scope,
            &request.session_id,
            request.loop_id.as_deref(),
            None,
            request.origin_run_id.as_deref(),
            false,
            None,
            100,
        )?;
        let db = self
            .inner
            .store
            .connection
            .lock()
            .map_err(|_| HarnessError::LockPoisoned)?;
        db.execute(Sql::new("complete job control receipt",
            "UPDATE job_delivery_commands SET response=?1,index_data=?3 WHERE command_id=?2 AND response='null'",
            "UPDATE job_delivery_commands SET response=$1,index_data=$3 WHERE command_id=$2 AND response='null'"),
            params![serde_json::to_string(&page)?, request.command_id,
                crate::store::content_index::job_command(&serde_json::to_value(&page)?)])?;
        // Return the winner if concurrent retries completed this command.
        let response: String = db.query_row(
            Sql::new(
                "job control receipt",
                "SELECT response FROM job_delivery_commands WHERE command_id=?1",
                "SELECT response FROM job_delivery_commands WHERE command_id=$1",
            ),
            [&request.command_id],
            |row| row.get(0),
        )?;
        Ok(serde_json::from_str(&response)?)
    }

    pub(crate) fn resume_job_control(&self, command_id: &str) -> Result<()> {
        let body: Option<String> = self.inner.store.reader()?.query_row(
            Sql::new("pending job control",
                "SELECT request FROM job_delivery_commands WHERE command_id=?1 AND response='null'",
                "SELECT request FROM job_delivery_commands WHERE command_id=$1 AND response='null'"),
            [command_id], |row| row.get(0),
        ).optional()?;
        if let Some(body) = body {
            self.apply_job_control(serde_json::from_str(&body)?)?;
        }
        Ok(())
    }

    pub fn resume_job_controls(&self) -> Result<()> {
        let commands = {
            let db = self.inner.store.reader()?;
            let mut query = db.prepare(Sql::new("pending job controls",
                "SELECT command_id,request FROM job_delivery_commands WHERE response='null' AND json_extract(request,'$.op')='control_jobs' ORDER BY json_extract(request,'$.sequence')",
                "SELECT command_id,request FROM job_delivery_commands WHERE response='null' AND request::jsonb->>'op'='control_jobs' ORDER BY (request::jsonb->>'sequence')::bigint"))?;
            query
                .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?
                .collect::<std::result::Result<Vec<_>, _>>()?
        };
        let mut failed = None;
        for (command_id, body) in commands {
            let result = serde_json::from_str(&body).map_err(HarnessError::from)
                .and_then(|command| self.apply_job_control(command));
            if let Err(error) = result {
                // Keep the original durable command pending. Its filesystem
                // failure must not prevent another Session's command replay.
                tracing::error!(%command_id, %error, "Job control recovery failed");
                failed.get_or_insert(error);
            }
        }
        failed.map_or(Ok(()), Err)
    }

    pub fn job_inbox_scoped(
        &self,
        scope: &Scope,
        session: &str,
        agent_loop: Option<&str>,
        after: u64,
        limit: usize,
    ) -> Result<JobInbox> {
        validate_scope(scope, session, agent_loop)?;
        if limit == 0 || limit > 100 {
            return Err(HarnessError::InvalidRequest(
                "job inbox limit must be 1..=100".into(),
            ));
        }
        let db = self.inner.store.reader()?;
        let mut query = db.prepare(crate::store::queries::SCOPED_JOB_INBOX)?;
        let rows = query
            .query_map(
                params![
                    scope.user_id,
                    scope.workspace_id,
                    scope.project_id,
                    session,
                    agent_loop,
                    after,
                    (limit + 1) as u64
                ],
                |row| row.get::<_, String>(0),
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let has_more = rows.len() > limit;
        let items = rows
            .into_iter()
            .take(limit)
            .map(|value| serde_json::from_str(&value).map_err(Into::into))
            .collect::<Result<Vec<JobResult>>>()?;
        Ok(JobInbox {
            next_after: items.last().map_or(after, |item| item.sequence),
            items,
            has_more,
        })
    }
}

pub(crate) fn reserve_control(
    tx: &aros_storage::Transaction<'_>,
    request: JobControlRequest,
    executor: &aros_execution::LocalExecutor,
    admission_only: bool,
) -> Result<ControlCommand> {
    // These are commands over existing ownership, not a second job ledger.
    tx.execute_batch(Sql::new(
        "serialize job controls",
        "SELECT 1;",
        "LOCK TABLE job_delivery_commands IN SHARE ROW EXCLUSIVE MODE;",
    ))?;
    let sequence = tx.query_row(Sql::new("next job control sequence",
        "SELECT COALESCE(MAX(json_extract(request,'$.sequence')),0)+1 FROM job_delivery_commands",
        "SELECT COALESCE(MAX((request::jsonb->>'sequence')::bigint),0)+1 FROM job_delivery_commands"), [], |row| row.get(0))?;
    if request.execution_ids.as_ref().is_some_and(Vec::is_empty) {
        return Err(HarnessError::InvalidRequest("execution_ids must not be empty".into()));
    }
    let mut runs = Vec::new();
    let mut execution_ids = Vec::new();
    let mut rows = tx.prepare(crate::store::queries::SCOPED_JOB_EXECUTIONS)?.query(params![
        request.scope.user_id,
        request.scope.workspace_id,
        request.scope.project_id,
        request.session_id,
        request.loop_id,
        request.origin_run_id,
        admission_only
    ])?;
    while let Some(row) = rows.next()? {
        match row.get::<_, Option<String>>(1)? {
            Some(id) => execution_ids.push(id),
            None => runs.push(row.get::<_, String>(0)?),
        }
    }
    if request.origin_run_id.is_some() && runs.is_empty() {
        return Err(HarnessError::InvalidRequest(
            "origin_run_id does not belong to the requested scope, Session and Loop".into(),
        ));
    }
    if let Some(selected) = &request.execution_ids {
        let mut selected = selected.clone();
        selected.sort_unstable();
        selected.dedup();
        let runs = runs.into_iter().collect::<std::collections::BTreeSet<_>>();
        execution_ids.sort_unstable();
        for id in &selected {
            if execution_ids.binary_search(id).is_ok() {
                continue;
            }
            let owner = match executor.execution_request(id) {
                Ok(native) => native.run_id.filter(|_| native.execution_id == *id),
                Err(aros_execution::ExecutionError::NotFound(_) | aros_execution::ExecutionError::InvalidExecutionId) => None,
                Err(error) => return Err(execution(error)),
            };
            if !owner.is_some_and(|run| runs.contains(&run)) {
                return Err(HarnessError::InvalidRequest(
                    "Every execution_id must belong to the selected scope, Session, Loop and Run".into(),
                ));
            }
        }
        execution_ids = selected;
    } else {
        execution_ids.extend(
            executor
                .owned_execution_ids(&runs)
                .map_err(execution)?
                .into_iter()
                .map(|(id, _)| id),
        );
        execution_ids.sort_unstable();
        execution_ids.dedup();
    }
    let command = ControlCommand {
        op: "control_jobs".into(),
        request,
        sequence,
        execution_ids,
        admission_only,
    };
    tx.execute(
        crate::store::queries::INSERT_JOB_COMMAND,
        params![
            command.request.command_id,
            serde_json::to_string(&command)?,
            "null",
            crate::store::content_index::job_command(&serde_json::Value::Null)
        ],
    )?;
    Ok(command)
}

fn validate_scope(scope: &Scope, session: &str, agent_loop: Option<&str>) -> Result<()> {
    crate::validate_id(&scope.user_id, "user_id")?;
    crate::validate_id(&scope.workspace_id, "workspace_id")?;
    if let Some(project) = &scope.project_id {
        crate::validate_id(project, "project_id")?;
    }
    crate::validate_id(session, "session_id")?;
    if let Some(agent_loop) = agent_loop {
        crate::validate_id(agent_loop, "loop_id")?;
    }
    Ok(())
}

pub(crate) fn same_loop(source: &DomainRef, target: &DomainRef) -> bool {
    match (&source.session_id, &target.session_id) {
        (Some(source_session), Some(target_session)) => {
            source_session == target_session && source.loop_id == target.loop_id
        }
        (None, None) => {
            source.kind == target.kind
                && source.id == target.id
                && source.loop_id == target.loop_id
        }
        _ => false,
    }
}

fn execution(error: aros_execution::ExecutionError) -> HarnessError {
    error.into()
}

#[cfg(all(test, unix))]
mod tests;
