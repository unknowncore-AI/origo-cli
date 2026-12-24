//! Session execution admission. Scientific Session/Loop state stays in Research.
use crate::{
    store::{emit, get_state, save_state, terminal},
    Harness, HarnessError, Result,
};
use aros_protocol::*;
use aros_storage::{params, Connection, OptionalExtension, Transaction};
use serde_json::json;

mod interruption;
mod restart;

pub(crate) fn initialize(connection: &Connection) -> Result<()> {
    let present: bool = connection.query_row(aros_storage::Sql::new(
        "domain interruption column",
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('run_domains') WHERE name='interruption')",
        "SELECT EXISTS(SELECT 1 FROM information_schema.columns WHERE table_schema=current_schema() AND table_name='run_domains' AND column_name='interruption')",
    ), [], |row| row.get(0))?;
    if !present {
        connection.execute_batch(aros_storage::Sql::new(
            "add domain interruption",
            "ALTER TABLE run_domains ADD COLUMN interruption TEXT;",
            "ALTER TABLE run_domains ADD COLUMN interruption TEXT;",
        ))?;
    }
    Ok(())
}

fn key(scope: &Scope, session: &str) -> String {
    json!([scope.user_id, scope.workspace_id, session]).to_string()
}

/// A driver observes control many times between turns. Read only the control
/// projection here; deserialize and persist context only for a real transition.
pub(crate) fn run_state(db: &Connection, id: &str) -> Result<(RunStatus, Option<String>, bool)> {
    let row: Option<(String,Option<String>, bool)> = db.query_row(
        crate::store::queries::RUN_DOMAIN_STATE,
        [id], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)),
    ).optional()?;
    let (status,domain,interrupted)=row.ok_or_else(||HarnessError::NotFound(id.into()))?;
    Ok((serde_json::from_value(serde_json::Value::String(status))?,domain,interrupted))
}
// Automatic observations follow research execution. Human requests such as
// Copilot and manual refresh keep their independent lifecycle.
fn follows_session(domain: &DomainRef) -> bool {
    domain.kind != DomainKind::Observer || domain.follow_session_control == Some(true)
}

fn state(tx: &Connection, spec: &RunSpec) -> Result<Option<RunDomainControlState>> {
    let Some(session) = spec.domain.session_id.as_deref() else {
        return Ok(None);
    };
    if !follows_session(&spec.domain) {
        return Ok(None);
    }
    interruption::read(tx, &spec.scope, session).map(Some)
}
pub(crate) fn blocked(tx: &Transaction<'_>, spec: &RunSpec) -> Result<bool> {
    Ok(state(tx, spec)?.is_some_and(|s| s.state != RunDomainState::Running || s.interruption.is_some()))
}
pub(crate) fn admit(tx: &Transaction<'_>, snapshot: &mut RunSnapshot) -> Result<()> {
    let Some(control) = state(tx, &snapshot.spec)? else { return Ok(()) };
    match control.state {
        RunDomainState::Paused => pause(tx, snapshot)?,
        RunDomainState::Cancelled => {
            snapshot.status = RunStatus::Cancelled;
            snapshot.pending_model_update = None;
            snapshot.waiting_reason = None;
            emit(
                tx,
                snapshot,
                RunEventKind::StatusChanged,
                json!({"status":"cancelled","reason":"domain_cancel"}),
            )?;
        }
        RunDomainState::Running if control.interruption.is_some() => hold(tx, snapshot)?,
        _ => (),
    }
    Ok(())
}
pub(crate) fn enforce(tx: &Transaction<'_>, snapshot: &mut RunSnapshot) -> Result<()> {
    if terminal(&snapshot.status) {
        return Ok(());
    }
    let Some(control) = state(tx, &snapshot.spec)? else { return Ok(()) };
    match control.state {
        RunDomainState::Paused => pause(tx, snapshot)?,
        RunDomainState::Cancelled if snapshot.status != RunStatus::Cancelling => {
            snapshot.status = RunStatus::Cancelling;
            snapshot.waiting_reason = None;
            emit(
                tx,
                snapshot,
                RunEventKind::StatusChanged,
                json!({"status":"cancelling","reason":"domain_cancel"}),
            )?;
        }
        RunDomainState::Running if control.interruption.is_some() => hold(tx, snapshot)?,
        _ => (),
    }
    Ok(())
}
fn hold(tx: &Transaction<'_>, snapshot: &mut RunSnapshot) -> Result<()> {
    if matches!(snapshot.status, RunStatus::Ready | RunStatus::Running) {
        snapshot.status = RunStatus::Waiting;
        snapshot.waiting_reason = Some("recovery_confirmation".into());
        emit(tx, snapshot, RunEventKind::StatusChanged,
            json!({"status":"waiting","waiting_reason":"recovery_confirmation"}))?;
    }
    Ok(())
}
fn pause(tx: &Transaction<'_>, snapshot: &mut RunSnapshot) -> Result<()> {
    // Existing human/configuration/context waits keep their own reason. If a
    // later reply makes them runnable, dispatch enforces the domain pause then.
    if !matches!(snapshot.status, RunStatus::Ready | RunStatus::Running) {
        return Ok(());
    }
    tx.execute(crate::store::queries::UPSERT_PRIOR_PAUSE,params![snapshot.spec.run_id,json!({"status":snapshot.status,"waiting_reason":snapshot.waiting_reason}).to_string()])?;
    snapshot.status = RunStatus::Paused;
    snapshot.waiting_reason = Some("domain_pause".into());
    emit(
        tx,
        snapshot,
        RunEventKind::StatusChanged,
        json!({"status":"paused","waiting_reason":"domain_pause"}),
    )?;
    Ok(())
}
impl Harness {
    /// Read execution control without loading the model context or tool history.
    /// This is an observation, not a reservation for starting external work.
    pub fn run_control_state(&self, id: &str) -> Result<RunControlState> {
        let db = self.inner.store.reader()?;
        let row: Option<(String, u64, Option<String>, Option<String>, Option<u64>, u64, Option<String>, String, Option<u64>, Option<String>, Option<String>)> = db.query_row(
            crate::store::queries::RUN_CONTROL_VIEW,
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?, row.get(6)?, row.get(7)?, row.get(8)?, row.get(9)?, row.get(10)?)),
        ).optional()?;
        drop(db);
        let (status, revision, waiting_reason, domain_status, stream_after_seq, last_event_seq, error, domain, domain_revision, interruption, active_attempt_id) =
            row.ok_or_else(|| HarnessError::NotFound(id.into()))?;
        let domain: DomainRef = serde_json::from_str(&domain)?;
        let has_domain = domain.session_id.is_some() && follows_session(&domain);
        Ok(RunControlState {
            run_id: id.into(),
            domain: Some(domain),
            status: serde_json::from_value(json!(status))?,
            revision,
            active_attempt_id,
            waiting_reason,
            stream_after_seq,
            last_event_seq: Some(last_event_seq),
            error: error.map(|value| serde_json::from_str(&value)).transpose()?,
            domain_status: domain_status.map(|value| serde_json::from_value(json!(value))).transpose()?,
            domain_revision: has_domain.then_some(domain_revision.unwrap_or(0)),
            interruption: Some(interruption.map(|value| serde_json::from_str(&value)).transpose()?),
        })
    }

    pub fn control_domain(&self, request: RunDomainControlRequest) -> Result<RunDomainSnapshot> {
        super::validate_id(&request.command_id, "command_id")?;
        super::validate_id(&request.session_id, "session_id")?;
        if request.scope.user_id.is_empty() || request.scope.workspace_id.is_empty() {
            return Err(HarnessError::InvalidRequest(
                "Domain scope requires user and workspace".into(),
            ));
        }
        let encoded = serde_json::to_string(&request)?;
        let mut db = self
            .inner
            .store
            .connection
            .lock()
            .map_err(|_| HarnessError::LockPoisoned)?;
        let tx = db.transaction()?;
        if let Some((prior, response)) = tx
            .query_row(
                crate::store::queries::DOMAIN_COMMAND,
                [&request.command_id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?
        {
            if prior != encoded {
                return Err(HarnessError::Conflict(
                    "Domain command_id belongs to another request".into(),
                ));
            }
            let result = serde_json::from_str(&response)?;
            drop(tx);
            drop(db);
            self.resume_job_control(&format!("domain-jobs-{}", request.command_id))?;
            return Ok(result);
        }
        let domain = key(&request.scope, &request.session_id);
        let current = interruption::read(&tx, &request.scope, &request.session_id)?;
        let revision = current.revision;
        if request.expected_revision.is_some_and(|r| r != revision) {
            return Err(HarnessError::Conflict(
                "Session execution domain revision changed".into(),
            ));
        }
        if request.action == RunDomainAction::Resume && current.interruption.is_some()
            && request.expected_revision.is_none()
        {
            return Err(HarnessError::Conflict("Continuing interrupted research requires its current execution domain revision".into()));
        }
        let next = match request.action {
            RunDomainAction::Pause => RunDomainState::Paused,
            RunDomainAction::Resume => RunDomainState::Running,
            RunDomainAction::Cancel => RunDomainState::Cancelled,
        };
        let next_text = serde_json::to_value(&next)?.as_str().unwrap().to_owned();
        tx.execute(crate::store::queries::UPSERT_DOMAIN,params![domain,next_text,revision+1])?;
        if request.action == RunDomainAction::Resume {
            tx.execute(crate::store::queries::CLEAR_DOMAIN_INTERRUPTION, [&domain])?;
        }
        let ids = {
            let mut query=tx.prepare(crate::store::queries::DOMAIN_RUNS)?;
            let ids = query
                .query_map(
                    params![
                        request.scope.user_id,
                        request.scope.workspace_id,
                        request.session_id
                    ],
                    |r| r.get::<_, String>(0),
                )?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            ids
        };
        let mut run_ids = vec![];
        for id in ids {
            let mut snapshot = get_state(&tx, &id)?;
            if terminal(&snapshot.status) {
                continue;
            }
            match request.action {
                RunDomainAction::Pause => pause(&tx, &mut snapshot)?,
                RunDomainAction::Resume => {
                    if snapshot.status == RunStatus::Waiting
                        && snapshot.waiting_reason.as_deref() == Some("recovery_confirmation")
                    {
                        snapshot.status = RunStatus::Ready;
                        snapshot.waiting_reason = None;
                        if snapshot.error.as_ref().is_some_and(|error| error.code == "model_recovery") {
                            snapshot.error = None;
                        }
                        emit(&tx, &mut snapshot, RunEventKind::StatusChanged,
                            json!({"reason":"domain_recovery_confirmed"}))?;
                    }
                    let prior: Option<String> = tx
                        .query_row(
                            crate::store::queries::PRIOR_PAUSE,
                            [&id],
                            |r| r.get(0),
                        )
                        .optional()?;
                    if prior.is_some() {
                        if snapshot.status == RunStatus::Paused
                            && snapshot.waiting_reason.as_deref() == Some("domain_pause")
                        {
                            snapshot.status = RunStatus::Ready;
                            snapshot.waiting_reason = None;
                            emit(
                                &tx,
                                &mut snapshot,
                                RunEventKind::StatusChanged,
                                json!({"reason":"domain_resume"}),
                            )?;
                        }
                        tx.execute(crate::store::queries::DELETE_PRIOR_PAUSE, [&id])?;
                    }
                }
                RunDomainAction::Cancel => {
                    snapshot.status = RunStatus::Cancelling;
                    snapshot.waiting_reason = None;
                    tx.execute(crate::store::queries::DELETE_PRIOR_PAUSE, [&id])?;
                    emit(
                        &tx,
                        &mut snapshot,
                        RunEventKind::StatusChanged,
                        json!({"status":"cancelling","reason":"domain_cancel"}),
                    )?;
                }
            }
            save_state(&tx, &snapshot)?;
            run_ids.push(id);
        }
        let interruption = if request.action == RunDomainAction::Resume {
            None
        } else {
            current.interruption
        };
        let result = RunDomainSnapshot {
            scope: request.scope,
            session_id: request.session_id,
            state: next,
            revision: revision + 1,
            run_ids,
            interruption: Some(interruption),
        };
        tx.execute(
            crate::store::queries::INSERT_DOMAIN_COMMAND,
            params![request.command_id, encoded, serde_json::to_string(&result)?],
        )?;
        let job_control = if request.action == RunDomainAction::Resume && current.state != RunDomainState::Paused {
            None
        } else { Some(crate::jobs::reserve_control(&tx, JobControlRequest {
            command_id: format!("domain-jobs-{}", request.command_id),
            scope: result.scope.clone(), session_id: result.session_id.clone(), loop_id: None,
            origin_run_id: None,
            execution_ids: None,
            action: match request.action {
                RunDomainAction::Pause => JobControlAction::Pause,
                RunDomainAction::Resume => JobControlAction::Resume,
                RunDomainAction::Cancel => JobControlAction::Cancel,
            },
        }, &self.inner.executor, request.action != RunDomainAction::Cancel)?) };
        tx.commit()?;
        if result.state != RunDomainState::Running {
            for id in &result.run_ids { self.inner.store.notify_tool_stop(id)?; }
        }
        drop(db);
        if job_control.is_some() {
            self.inner.store.job_notification.notify_waiters();
        }
        self.inner.store.notify_state_change()?;
        if result.state != RunDomainState::Running {
            for id in &result.run_ids {
                self.inner.scheduler.clear_dependencies(&result.scope.user_id, id, None)?;
            }
        }
        if let Some(job_control) = job_control {
            self.apply_job_control(job_control)?;
        }
        if request.action == RunDomainAction::Cancel {
            for id in &result.run_ids {
                self.cancel_executions(id)?;
            }
        }
        Ok(result)
    }
}
