//! Public Run commands, durable input and their transaction receipts.
use crate::store::{self, emit, now, save_snapshot, terminal};
use crate::{budgets, domain_control, job_inbox, scope_paths, Harness, HarnessError, Result};
use aros_protocol::*;
use aros_storage::{params, OptionalExtension, Transaction};
use serde_json::{json, Value};
use std::{
    collections::BTreeSet,
    sync::{atomic::Ordering, Arc},
};
use uuid::Uuid;

impl Harness {
    pub fn submit_run(&self, spec: RunSpec) -> Result<RunSnapshot> {
        self.submit_command(CreateRunRequest {
            command_id: format!("create:{}", spec.run_id),
            spec,
            initial_job_deliveries: Vec::new(),
            initial_context_refresh: None,
        })
    }

    pub fn submit_command(&self, request: CreateRunRequest) -> Result<RunSnapshot> {
        if self.inner.shutting_down.load(Ordering::Acquire) {
            return Err(HarnessError::Draining);
        }
        validate_id(&request.command_id, "command_id")?;
        validate_spec(&request.spec)?;
        scope_paths::directory(&request.spec.working_directory)?;
        let actual = std::fs::canonicalize(&request.spec.workspace_root).map_err(|_| {
            HarnessError::InvalidRequest(
                "workspace_root does not resolve to an existing workspace".into(),
            )
        })?;
        if actual != self.inner.executor.workspace().root() {
            return Err(HarnessError::InvalidRequest(
                "Run workspace_root does not match the bound executor".into(),
            ));
        }
        let request_value = json!({"op":"create","request":request});
        let mut connection = self
            .inner
            .store
            .connection
            .lock()
            .map_err(|_| HarnessError::LockPoisoned)?;
        let transaction = connection.transaction()?;
        crate::purge::check_admission(&transaction, &request.spec)?;
        if let Some(snapshot) = existing_command(&transaction, &request.command_id, &request_value)?
        {
            return Ok(snapshot);
        }
        let existing: bool = transaction.query_row(
            crate::store::queries::RUN_EXISTS,
            [&request.spec.run_id],
            |row| row.get(0),
        )?;
        let snapshot = if existing {
            let snapshot = store::get_snapshot(&transaction, &request.spec.run_id)?;
            if !request.initial_job_deliveries.is_empty() || request.initial_context_refresh.unwrap_or(false) {
                return Err(HarnessError::Conflict(
                    "initial preparation requires a new Run or the original create command_id"
                        .into(),
                ));
            }

            if snapshot.spec != request.spec {
                return Err(HarnessError::Conflict(
                    "run_id is already bound to a different RunSpec".into(),
                ));
            }
            snapshot
        } else {
            self.inner
                .executor
                .workspace()
                .ensure_directory(&request.spec.working_directory)
                .map_err(|error| HarnessError::Execution(error.to_string()))?;
            self.inner.executor.workspace().with_write_scope(request.spec.write_scope.as_ref())
                .map_err(|error| HarnessError::Execution(error.to_string()))?;
            let mut snapshot = RunSnapshot {
                messages: request.spec.messages.clone(),
                spec: request.spec.clone(),
                status: RunStatus::Ready,
                created_at: now(),
                updated_at: now(),
                ..Default::default()
            };
            store::insert_snapshot(&transaction,&snapshot)?;
            if let Some(group) = &snapshot.spec.budget_group_id {
                budgets::bind(
                    &transaction,
                    &snapshot.spec.run_id,
                    group,
                    &snapshot.spec.scope,
                    snapshot.spec.domain.session_id.as_deref(),
                )?;
            }
            let mut created = json!({"command_id":request.command_id});
            if request.initial_context_refresh.unwrap_or(false) {
                created["initial_context_refresh"] = json!(true);
            }
            emit(
                &transaction,
                &mut snapshot,
                RunEventKind::Created,
                created,
            )?;
            if request.initial_context_refresh.unwrap_or(false) {
                crate::context_pressure::wait_for_initial_context(&transaction, &mut snapshot)?;
            }
            domain_control::admit(&transaction, &mut snapshot)?;
            job_inbox::initial(&transaction, &mut snapshot, &request.initial_job_deliveries, &self.inner.executor)?;
            save_snapshot(&transaction, &snapshot)?;
            snapshot
        };
        record_command(&transaction, &request.command_id, &request_value, &snapshot)?;
        transaction.commit()?;
        self.inner.store.notify_state_change()?;
        Ok(snapshot)
    }

    pub fn get_run(&self, id: &str) -> Result<RunSnapshot> {
        self.inner.store.get(id)
    }

    /// Read the immutable ownership fields without decoding model context.
    pub fn run_identity(&self, id: &str) -> Result<(Scope, DomainRef)> {
        let db = self.inner.store.reader()?;
        let row: Option<(String, String)> = db.query_row(
            crate::store::queries::RUN_IDENTITY, [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional()?;
        let (scope, domain) = row.ok_or_else(|| HarnessError::NotFound(id.into()))?;
        Ok((serde_json::from_str(&scope)?, serde_json::from_str(&domain)?))
    }

    /// Register `notified()` before reading the durable cursor. Notifications
    /// are hints; the event log remains the source for reconnect and replay.
    pub fn event_notify(&self) -> Arc<tokio::sync::Notify> {
        self.inner.store.notification.clone()
    }

    pub fn event_notify_for(&self, id: &str) -> Result<Arc<tokio::sync::Notify>> {
        self.inner.store.event_notify_for(id)
    }

    pub fn list_runs(&self, limit: usize) -> Result<Vec<RunSnapshot>> {
        let connection = self.inner.store.reader()?;
        let mut statement = connection.prepare(crate::store::queries::LIST_RUNS)?;
        let values = statement
            .query_map([limit.min(10_000) as i64], store::context::row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        drop(statement);
        drop(connection);
        values
            .into_iter()
            .map(store::context::decode)
            .collect()
    }

    /// Query every runnable Run, independent of the product list page size.
    pub fn runnable_runs(&self) -> Result<Vec<RunSnapshot>> {
        let connection = self.inner.store.reader()?;
        let mut statement = connection.prepare(crate::store::queries::RUNNABLE_RUNS)?;
        let values = statement
            .query_map([], store::context::row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        drop(statement);
        drop(connection);
        values
            .into_iter()
            .map(store::context::decode)
            .collect()
    }

    /// Recovery schedules identities, not all native contexts at once. Each
    /// driver opens its context when it is admitted to make a model request.
    pub fn runnable_run_ids(&self) -> Result<Vec<String>> {
        let connection = self.inner.store.reader()?;
        let mut query = connection.prepare(crate::store::queries::RUNNABLE_RUN_IDS)?;
        Ok(query.query_map([], |row| row.get(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// Stop admission for this runtime without waiting for another runtime's
    /// active calls. The caller can close every account before awaiting any one.
    pub fn begin_shutdown(&self) -> Result<()> {
        self.inner.shutting_down.store(true, Ordering::Release);
        self.inner.driver_finished.notify_waiters();
        let ids = {
            let connection = self
                .inner
                .store
                .connection
                .lock()
                .map_err(|_| HarnessError::LockPoisoned)?;
            let mut statement = connection.prepare(crate::store::queries::ACTIVE_RUN_IDS)?;
            let values = statement
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            values
        };
        let mut result = Ok(());
        for id in ids {
            result = result.and(self.suspend_for_shutdown(&id));
        }
        result
    }

    pub(crate) fn suspend_for_shutdown(&self, id: &str) -> Result<()> {
        self.inner.store.mutate_state(id, |transaction, snapshot| {
            if matches!(snapshot.status, RunStatus::Ready | RunStatus::Running) {
                snapshot.status = RunStatus::Waiting;
                snapshot.waiting_reason = Some("host_shutdown".into());
                emit(transaction, snapshot, RunEventKind::StatusChanged,
                     json!({"status":"waiting","waiting_reason":"host_shutdown"}))?;
            }
            Ok(())
        })
    }

    /// Stop admission and reach durable boundaries. In-flight model calls and
    /// in-process executions settle; detached executions remain with their
    /// existing owners. Human pause and cancellation retain their intent.
    pub async fn shutdown(&self) -> Result<()> {
        let admission = self.blocking(Self::begin_shutdown).await;
        let drained = self.finish_shutdown().await;
        admission.and(drained)
    }

    pub async fn finish_shutdown(&self) -> Result<()> {
        loop {
            let notified = self.inner.driver_finished.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self
                .inner
                .driving
                .lock()
                .map_err(|_| HarnessError::LockPoisoned)?
                .is_empty()
                && !self.inner.embedding_operations.active()?
            {
                break;
            }
            notified.await;
        }
        // An unknown execution remains unresolved, but its collection error
        // must not skip cleanup of unrelated observations and MCP transports.
        let executions = self.drain_executions().await;
        self.join_job_observations().await;
        self.inner.mcp.close().await;
        executions
    }

    /// Current durable cursor without loading the Run's model context.
    pub fn event_cursor(&self, id: &str) -> Result<u64> {
        let connection = self.inner.store.reader()?;
        connection
            .query_row(crate::store::queries::EVENT_CURSOR, [id], |row| row.get(0))
            .optional()?
            .ok_or_else(|| HarnessError::NotFound(id.into()))
    }

    pub fn read_events(&self, id: &str, after_seq: u64, limit: usize) -> Result<Vec<RunEvent>> {
        let connection = self.inner.store.reader()?;
        let exists: bool =
            connection.query_row(crate::store::queries::RUN_EXISTS, [id], |row| row.get(0))?;
        if !exists {
            return Err(HarnessError::NotFound(id.into()));
        }
        let mut statement = connection.prepare(crate::store::queries::EVENTS)?;
        let values = statement
            .query_map(params![id, after_seq, limit.min(10_000) as i64], |row| {
                row.get::<_, String>(0)
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        drop(statement);
        drop(connection);
        values
            .into_iter()
            .map(|value| serde_json::from_str(&value).map_err(HarnessError::from))
            .collect()
    }

    /// Bound a transport batch by serialized bytes as well as event count.
    /// The first complete event always fits logically, even when it exceeds the
    /// byte target: no native field is truncated and its cursor can advance.
    pub fn read_events_bounded(&self, id: &str, after_seq: u64, limit: usize, max_bytes: usize) -> Result<Vec<RunEvent>> {
        let connection = self.inner.store.reader()?;
        let exists: bool = connection.query_row(crate::store::queries::RUN_EXISTS, [id], |r| r.get(0))?;
        if !exists { return Err(HarnessError::NotFound(id.into())); }
        let sizes = connection.query(crate::store::queries::EVENT_SIZES,
            params![id, after_seq, limit.min(10_000) as i64])?;
        let mut last = after_seq;
        let mut bytes = 0_u64;
        for row in sizes {
            let size: u64 = row.get(1)?;
            if last != after_seq && bytes.saturating_add(size) > max_bytes as u64 { break; }
            last = row.get(0)?;
            bytes = bytes.saturating_add(size);
        }
        if last == after_seq { return Ok(vec![]); }
        let values = connection.query(crate::store::queries::EVENT_RANGE, params![id, after_seq, last])?;
        drop(connection);
        values.into_iter().map(|row| {
            Ok(serde_json::from_str(&row.get::<_, String>(0)?)?)
        }).collect()
    }

    pub fn send_input(&self, id: &str, message: Message) -> Result<RunSnapshot> {
        self.input_command(
            id,
            InputRequest {
                command_id: format!("input:{id}:{}", message.message_id),
                message,
                expected_revision: None,
            },
        )
    }

    pub fn input_command(&self, id: &str, request: InputRequest) -> Result<RunSnapshot> {
        validate_id(&request.command_id, "command_id")?;
        validate_id(&request.message.message_id, "message_id")?;
        if request.message.role != MessageRole::User
            || !request.message.tool_calls.is_empty()
            || request.message.tool_call_id.is_some()
        {
            return Err(HarnessError::InvalidRequest(
                "human input must be a user message without tool associations".into(),
            ));
        }
        let value = json!({"op":"input","run_id":id,"request":request});
        self.inner.store.mutate(id,|transaction,snapshot| {
            if let Some(snapshot) = existing_command(transaction,&request.command_id,&value)? { return Ok(snapshot); }
            check_revision(snapshot,request.expected_revision)?;
            if terminal(&snapshot.status) { return Err(HarnessError::Conflict("terminal Run cannot receive new input; create a successor Run".into())); }
            let previous:Option<(String,String)> = transaction.query_row(crate::store::queries::INPUT_BY_ID,[&request.message.message_id],|row|Ok((row.get(0)?,row.get(1)?))).optional()?;
            if let Some((run_id,message)) = previous {
                if run_id != id || serde_json::from_str::<Message>(&message)? != request.message {
                    return Err(HarnessError::Conflict("message_id already has a different payload".into()));
                }
            } else {
                let ordinal:i64 = transaction.query_row(crate::store::queries::NEXT_INPUT_ORDINAL,[id],|row|row.get(0))?;
                transaction.execute(crate::store::queries::INSERT_INPUT_SPACED,params![request.message.message_id,id,serde_json::to_string(&request.message)?,ordinal])?;
                emit(transaction,snapshot,RunEventKind::InputReceived,json!({"message":request.message,"command_id":request.command_id,"applied":false}))?;
            }
            record_command(transaction,&request.command_id,&value,snapshot)?;
            Ok(snapshot.clone())
        })
    }

    pub fn pause(&self, id: &str) -> Result<RunSnapshot> {
        self.control_command(
            id,
            "pause",
            ControlRequest {
                command_id: Uuid::new_v4().to_string(),
                expected_revision: None,
            },
        )
    }
    pub fn resume(&self, id: &str) -> Result<RunSnapshot> {
        self.control_command(
            id,
            "resume",
            ControlRequest {
                command_id: Uuid::new_v4().to_string(),
                expected_revision: None,
            },
        )
    }
    pub fn cancel(&self, id: &str) -> Result<RunSnapshot> {
        self.control_command(
            id,
            "cancel",
            ControlRequest {
                command_id: Uuid::new_v4().to_string(),
                expected_revision: None,
            },
        )
    }

    pub fn control_command(
        &self,
        id: &str,
        op: &str,
        request: ControlRequest,
    ) -> Result<RunSnapshot> {
        validate_id(&request.command_id, "command_id")?;
        if !matches!(op, "pause" | "resume" | "cancel") {
            return Err(HarnessError::InvalidRequest(format!(
                "unknown control {op}"
            )));
        }
        let value = json!({"op":op,"run_id":id,"request":request});
        let snapshot = loop {
            let image_recovery = if op == "resume" { self.saved_image_recovery(id)? } else { None };
            let context_recovery = if op == "resume" { self.saved_context_recovery(id)? } else { None };
            let snapshot = self.inner.store.mutate(id,|transaction,snapshot| {
                if let Some(snapshot) = existing_command(transaction,&request.command_id,&value)? { return Ok(Some(snapshot)); }
                check_revision(snapshot,request.expected_revision)?;
                if snapshot.status == RunStatus::Cancelling && op != "cancel" {
                    return Err(HarnessError::Conflict("Run cancellation is already in progress".into()));
                }
                if image_recovery.as_ref().is_some_and(|prepared| prepared.revision != snapshot.revision)
                    || context_recovery.as_ref().is_some_and(|(revision, _)| *revision != snapshot.revision) {
                    return Ok(None);
                }
                if op == "resume" && domain_control::blocked(transaction, &snapshot.spec)? {
                    return Err(HarnessError::Conflict("Resume the Session execution domain before resuming this Run".into()));
                }
                if op == "resume" && transaction.query_row(crate::model_attempts::HAS_PENDING_INTERRUPT, [id], |row| row.get::<_, bool>(0))? {
                    return Err(HarnessError::Conflict("The interrupted model request is still saving received output".into()));
                }
                if op == "resume" { crate::purge::check_admission(transaction, &snapshot.spec)?; }
                if terminal(&snapshot.status) {
                    if op != "cancel" { return Err(HarnessError::Conflict("terminal Run cannot be resumed or paused".into())); }
                } else {
                    let uncertain:bool = transaction.query_row(crate::store::queries::HAS_UNCERTAIN_TOOL,[id],|row|row.get(0))?;
                    if op == "resume" && uncertain { return Err(HarnessError::Conflict("tool outcome is uncertain; reconcile the recorded execution before continuation".into())); }
                    if let Some(prepared) = &image_recovery {
                        if !crate::recovery::images::apply(transaction, snapshot, prepared)? { return Ok(None); }
                    }
                    if let Some((_, error)) = &context_recovery {
                        snapshot.status = RunStatus::Waiting;
                        snapshot.waiting_reason = Some("context_limit".into());
                        snapshot.error = Some(error.clone());
                        emit(transaction,snapshot,RunEventKind::StatusChanged,json!({
                            "status":"waiting","waiting_reason":"context_limit",
                            "error":error,"command_id":request.command_id}))?;
                    } else {
                        let next = match op { "pause"=>RunStatus::Paused, "resume"=>RunStatus::Ready, _=>RunStatus::Cancelling };
                        if snapshot.status != next || op == "pause" {
                            snapshot.status = next;
                            snapshot.waiting_reason = if op == "pause" {Some("human_pause".into())} else {None};
                            if op == "resume" { snapshot.error = None; }
                            emit(transaction,snapshot,RunEventKind::StatusChanged,json!({"status":next,"command_id":request.command_id}))?;
                        }
                    }
                }
                record_command(transaction,&request.command_id,&value,snapshot)?;
                Ok(Some(snapshot.clone()))
            })?;
            if let Some(snapshot) = snapshot { break snapshot; }
        };
        if snapshot.status == RunStatus::Cancelling {
            self.cancel_executions(id)?;
            let driving = self
                .inner
                .driving
                .lock()
                .map_err(|_| HarnessError::LockPoisoned)?
                .contains(id);
            let pending_executions = {
                let connection = self.inner.store.reader()?;
                connection.query_row(crate::store::queries::HAS_EXECUTION, [id], |row| {
                    row.get::<_, bool>(0)
                })?
            };
            if !driving && !pending_executions {
                self.finish_cancel(id)?;
            }
        }
        // Pause/resume callers use the accepted revision to retain ownership
        // of that intent. Replaying an old command must never return a newer
        // human pause as if the old caller had acquired it. Cancellation also
        // reports synchronous execution collection completed above.
        if op != "resume" {
            let state = self.run_control_state(id)?;
            if terminal(&state.status) || matches!(state.status, RunStatus::Paused | RunStatus::Cancelling) {
                self.inner.scheduler.clear_dependencies(&snapshot.spec.scope.user_id, id, None)?;
            }
        }
        if op == "cancel" { self.get_run(id) } else { Ok(snapshot) }
    }
}

pub(super) fn validate_id(id: &str, name: &str) -> Result<()> {
    if id.trim().is_empty() {
        Err(HarnessError::InvalidRequest(format!(
            "{name} must not be empty"
        )))
    } else {
        Ok(())
    }
}

pub(super) fn validate_spec(spec: &RunSpec) -> Result<()> {
    validate_id(&spec.run_id, "run_id")?;
    validate_id(&spec.scope.user_id, "scope.user_id")?;
    validate_id(&spec.scope.workspace_id, "scope.workspace_id")?;
    crate::context_policy::validate(spec.context_policy.as_ref())?;
    if spec.budget.max_turns == Some(0) {
        return Err(HarnessError::InvalidRequest(
            "max_turns must be positive".into(),
        ));
    }
    if let Some(policy) = &spec.finalization {
        if policy.last_work_instructions.trim().is_empty()
            || policy.final_response_instructions.trim().is_empty()
            || policy.final_turns == 0 || policy.context_reserve_tokens == 0 {
            return Err(HarnessError::InvalidRequest(
                "finalization requires nonempty instructions and positive final_turns/context_reserve_tokens".into(),
            ));
        }
    }
    let mut ids = BTreeSet::new();
    for message in &spec.messages {
        validate_id(&message.message_id, "message_id")?;
        if !ids.insert(&message.message_id) {
            return Err(HarnessError::InvalidRequest(
                "message IDs must be unique".into(),
            ));
        }
    }
    let mut names = BTreeSet::new();
    for tool in &spec.tools {
        if tool.name.is_empty() || !names.insert(&tool.name) {
            return Err(HarnessError::InvalidRequest(
                "tool names must be nonempty and unique".into(),
            ));
        }
    }
    if spec.external_tools.iter().any(|name| !names.contains(name)) {
        return Err(HarnessError::InvalidRequest(
            "external_tools must name an offered tool".into(),
        ));
    }
    if spec.allowed_tools.as_ref().is_some_and(|allowed| allowed.iter().any(|name| !names.contains(name))) {
        return Err(HarnessError::InvalidRequest(
            "allowed_tools must name an offered tool".into(),
        ));
    }
    if spec.recovery.max_attempts == 0
        || spec.recovery.max_delay_ms < spec.recovery.initial_delay_ms
    {
        return Err(HarnessError::InvalidRequest(
            "recovery requires positive max_attempts and max_delay_ms >= initial_delay_ms".into(),
        ));
    }
    Ok(())
}

pub(super) fn check_revision(snapshot: &RunSnapshot, expected: Option<u64>) -> Result<()> {
    if expected.is_some_and(|expected| expected != snapshot.revision) {
        Err(HarnessError::Conflict(format!(
            "expected revision {:?}, current revision {}",
            expected, snapshot.revision
        )))
    } else {
        Ok(())
    }
}

pub(super) fn existing_command(
    transaction: &Transaction<'_>,
    id: &str,
    request: &Value,
) -> Result<Option<RunSnapshot>> {
    let row: Option<(String, String)> = transaction
        .query_row(crate::store::queries::COMMAND_RECEIPT, [id], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .optional()?;
    row.map(|(previous, snapshot)| {
        let mut previous = serde_json::from_str::<Value>(&previous)?;
        if matches!(previous.get("op").and_then(Value::as_str), Some("create" | "import_run")) {
            if let Some(domain) = previous.pointer_mut("/request/spec/domain").and_then(Value::as_object_mut) {
                if let Some(identity) = domain.remove("cycle_id") {
                    domain.entry("loop_id").or_insert(identity);
                }
            }
        }
        if previous != *request {
            return Err(HarnessError::Conflict(
                "command_id was already used with a different request".into(),
            ));
        }
        Ok(serde_json::from_str(&snapshot)?)
    })
    .transpose()
}

pub(super) fn record_command(
    transaction: &Transaction<'_>,
    id: &str,
    request: &Value,
    snapshot: &RunSnapshot,
) -> Result<()> {
    transaction.execute(
        crate::store::queries::INSERT_COMMAND_RECEIPT,
        params![
            id,
            serde_json::to_string(request)?,
            serde_json::to_string(snapshot)?,
            crate::store::content_index::command(request)
        ],
    )?;
    Ok(())
}

pub(super) fn usage_for(connection: &aros_storage::Connection, id: &str) -> Result<Usage> {
    let usage = budgets::run_usage(connection, id)?;
    let complete = usage.total_tokens.is_some();
    Ok(Usage {
        input_tokens: complete.then_some(usage.known_input_tokens),
        output_tokens: complete.then_some(usage.known_output_tokens),
        total_tokens: usage.total_tokens,
    })
}


#[cfg(test)]
mod pause_intent_tests {
    use super::*;
    use aros_execution::LocalExecutor;
    use std::sync::Arc;

    #[tokio::test]
    async fn drivers_observing_shutdown_before_the_scan_persist_their_own_boundary() {
        let root = tempfile::tempdir().unwrap();
        let executor = Arc::new(LocalExecutor::open(root.path().join("workspace"), root.path().join("execution")).unwrap());
        let harness = Harness::open(root.path().join("harness.sqlite"), executor.clone()).unwrap();
        for (id, status, reason) in [
            ("ready", RunStatus::Ready, None),
            ("running", RunStatus::Running, None),
            ("paused", RunStatus::Paused, None),
            ("waiting", RunStatus::Waiting, Some("model_error")),
        ] {
            harness.submit_run(RunSpec {
                run_id: id.into(), scope: Scope { user_id: "owner".into(), workspace_id: "research".into(), ..Default::default() },
                model: ModelConfig { base_url: "http://127.0.0.1:9/v1".into(), model: "unused".into(), ..Default::default() },
                workspace_root: executor.workspace().root().to_string_lossy().into_owned(), ..Default::default()
            }).unwrap();
            harness.inner.store.mutate_state(id, |_, snapshot| {
                snapshot.status = status;
                snapshot.waiting_reason = reason.map(str::to_owned);
                Ok(())
            }).unwrap();
        }
        // Reproduce the interval after admission stops but before the scan
        // visits any Run, without depending on operating-system timing.
        harness.inner.shutting_down.store(true, Ordering::Release);
        for id in ["ready", "running", "paused", "waiting"] {
            let returned = harness.drive(id).await.unwrap();
            let saved = harness.get_run(id).unwrap();
            assert_eq!(returned.status, saved.status);
            assert_eq!(returned.waiting_reason, saved.waiting_reason);
            assert_eq!(returned.status, if id == "paused" { RunStatus::Paused } else { RunStatus::Waiting });
            assert_eq!(returned.waiting_reason.as_deref(), match id {
                "paused" => None, "waiting" => Some("model_error"), _ => Some("host_shutdown"),
            });
        }
        harness.begin_shutdown().unwrap();
        for id in ["ready", "running"] {
            assert_eq!(harness.read_events(id, 0, 100).unwrap().iter()
                .filter(|event| event.data["waiting_reason"] == "host_shutdown").count(), 1);
        }
    }

    #[test]
    fn cancellation_cannot_be_replaced_by_pause_or_resume() {
        let root = tempfile::tempdir().unwrap();
        let executor = Arc::new(LocalExecutor::open(root.path().join("workspace"), root.path().join("execution")).unwrap());
        let harness = Harness::open(root.path().join("harness.sqlite"), executor.clone()).unwrap();
        harness.submit_run(RunSpec {
            run_id: "cancelling".into(),
            scope: Scope { user_id: "owner".into(), workspace_id: "research".into(), ..Default::default() },
            model: ModelConfig { base_url: "http://127.0.0.1:9/v1".into(), model: "unused".into(), ..Default::default() },
            messages: vec![Message::text("goal", MessageRole::User, "Preserve the research")],
            workspace_root: executor.workspace().root().to_string_lossy().into_owned(),
            ..Default::default()
        }).unwrap();
        harness.inner.driving.lock().unwrap().insert("cancelling".into());
        let cancelling = harness.cancel("cancelling").unwrap();
        assert_eq!(cancelling.status, RunStatus::Cancelling);
        for (index, revision) in [None, Some(cancelling.revision)].into_iter().enumerate() {
            for op in ["pause", "resume"] {
                let result = harness.control_command("cancelling", op, ControlRequest {
                    command_id: format!("late-{op}-{index}"),
                    expected_revision: revision,
                });
                assert!(matches!(result, Err(HarnessError::Conflict(_))), "{op}: {result:?}");
                assert_eq!(harness.get_run("cancelling").unwrap(), cancelling);
            }
        }
        assert_eq!(harness.cancel("cancelling").unwrap().status, RunStatus::Cancelling);
        harness.inner.driving.lock().unwrap().remove("cancelling");
        assert_eq!(harness.cancel("cancelling").unwrap().status, RunStatus::Cancelled);
    }

    #[test]
    fn a_new_pause_intent_supersedes_an_old_resume_but_replay_is_idempotent() {
        let root=tempfile::tempdir().unwrap();
        let executor=Arc::new(LocalExecutor::open(root.path().join("workspace"),root.path().join("execution")).unwrap());
        let harness=Harness::open(root.path().join("harness.sqlite"),executor.clone()).unwrap();
        let initial=harness.submit_run(RunSpec {
            run_id:"pause-intent".into(),scope:Scope {user_id:"owner".into(),workspace_id:"research".into(),..Default::default()},
            model:ModelConfig {base_url:"http://127.0.0.1:9/v1".into(),model:"unused".into(),..Default::default()},
            messages:vec![Message::text("goal",MessageRole::User,"Preserve the research")],
            budget:RunBudget {max_total_tokens:Some(50_000),..Default::default()},
            workspace_root:executor.workspace().root().to_string_lossy().into_owned(),..Default::default()
        }).unwrap();
        let first_request=ControlRequest {
            command_id:"context-pause".into(),expected_revision:Some(initial.revision)
        };
        let first=harness.control_command("pause-intent","pause",first_request.clone()).unwrap();
        let request=ControlRequest {command_id:"human-pause".into(),expected_revision:Some(first.revision)};
        let human=harness.control_command("pause-intent","pause",request.clone()).unwrap();
        assert!(human.revision>first.revision);
        assert_eq!(human.status,RunStatus::Paused);
        assert_eq!(human.waiting_reason.as_deref(),Some("human_pause"));
        assert_eq!(harness.control_command("pause-intent","pause",request).unwrap(),human);
        assert_eq!(harness.control_command("pause-intent","pause",first_request).unwrap(),first);
        assert!(matches!(harness.control_command("pause-intent","resume",ControlRequest {
            command_id:"old-context-resume".into(),expected_revision:Some(first.revision)
        }),Err(HarnessError::Conflict(_))));
        let retained=harness.get_run("pause-intent").unwrap();
        assert_eq!(retained,human);
        assert_eq!(retained.messages,initial.messages);
        assert_eq!(retained.spec.budget,initial.spec.budget);
        assert_eq!(retained.turn_count,initial.turn_count);
        let resume_request=ControlRequest {
            command_id:"human-resume".into(),expected_revision:Some(human.revision)
        };
        let resumed=harness.control_command("pause-intent","resume",resume_request.clone()).unwrap();
        assert_eq!(resumed.status,RunStatus::Ready);
        let later=harness.pause("pause-intent").unwrap();
        assert_eq!(harness.control_command("pause-intent","resume",resume_request).unwrap(),resumed);
        assert_eq!(harness.get_run("pause-intent").unwrap(),later);
        let events=harness.read_events("pause-intent",first.last_event_seq,100).unwrap();
        assert_eq!(events.iter().filter(|event|event.data["command_id"]=="human-pause").count(),1);
    }
}
