use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::path::Path;
use std::sync::{atomic::{AtomicBool, Ordering}, Arc, Mutex, Weak};

use aros_protocol::{RunEvent, RunEventKind, RunSnapshot, RunStatus, ServiceMigration};
use aros_storage::{
    params, BackendConfig, Connection, OptionalExtension, Sql, StoreConfig, Transaction,
};
use fs2::FileExt;
use serde_json::Value;
use uuid::Uuid;

use crate::{HarnessError, Result};

pub(crate) mod context;
pub(crate) mod content_index;
pub(crate) mod directory;
pub(crate) mod migration;
pub(crate) mod messages;
mod readers;
#[cfg(test)]
mod write;
pub(crate) use context::{insert as insert_snapshot, save_state};
pub(crate) mod queries;

pub(crate) struct Store {
    pub connection: Mutex<Connection>,
    readers: readers::Readers,
    pub notification: Arc<tokio::sync::Notify>,
    pub job_notification: Arc<tokio::sync::Notify>,
    // Subscribers retain their own handles; finished Runs leave no live signal.
    run_notifications: Mutex<HashMap<String, RunNotifications>>,
    // The single local owner may have many clients, but two host processes must
    // not both dispatch the same run. SQLite transactions protect commits;
    // this lifetime lock protects dispatch between those transactions.
    _owner_lock: File,
}

/// Internal projection: it cannot be returned as a public RunSnapshot. Context
/// consumers use get_snapshot; state-only mutations never load that payload.
#[derive(Clone, Debug)]
pub(crate) struct RunState(RunSnapshot);
impl std::ops::Deref for RunState {
    type Target = RunSnapshot;
    fn deref(&self) -> &RunSnapshot {
        &self.0
    }
}
impl std::ops::DerefMut for RunState {
    fn deref_mut(&mut self) -> &mut RunSnapshot {
        &mut self.0
    }
}

#[derive(Default)]
struct RunNotifications {
    events: Weak<tokio::sync::Notify>,
    state: Weak<tokio::sync::Notify>,
    tool_stops: Vec<Weak<AtomicBool>>,
}

impl Drop for Store {
    fn drop(&mut self) {
        // A concurrent fork can briefly inherit the descriptor before exec.
        // Release ownership explicitly rather than awaiting its last close.
        let _ = FileExt::unlock(&self._owner_lock);
    }
}

pub(crate) fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

pub(crate) fn terminal(status: &RunStatus) -> bool {
    matches!(
        status,
        RunStatus::Completed | RunStatus::Cancelled | RunStatus::Failed
    )
}

impl Store {
    /// Stream fragments are durable presentation data. They do not alter the
    /// committed model context or the revision used by control commands.
    #[cfg(test)]
    pub fn append_model_delta(&self, id: &str, data: Value) -> Result<()> {
        self.append_model_deltas(id, &[data])
    }

    /// One transaction, with the same independent event identities and cursor
    /// order as individual appends. Readers see the whole committed batch.
    pub fn append_model_deltas(&self, id: &str, deltas: &[Value]) -> Result<()> {
        if deltas.is_empty() {
            return Ok(());
        }
        let mut connection = self
            .connection
            .lock()
            .map_err(|_| HarnessError::LockPoisoned)?;
        let transaction = connection.transaction()?;
        let result = (|| -> Result<()> {
            let mut seq: u64 =
                transaction.query_row(crate::store::queries::NEXT_EVENT_SEQUENCE, [id], |row| {
                    row.get(0)
                })?;
            let mut insert = transaction.prepare(crate::store::queries::INSERT_EVENT)?;
            for data in deltas {
                let event = RunEvent {
                    schema_version: 1,
                    event_id: Uuid::new_v4().to_string(),
                    run_id: id.into(),
                    seq,
                    kind: RunEventKind::ModelDelta,
                    occurred_at: now(),
                    data: data.clone(),
                };
                insert.execute(params![id, seq, serde_json::to_string(&event)?, content_index::event(&event)?])?;
                seq += 1;
            }
            Ok(())
        })();
        if let Err(error) = result {
            transaction.rollback()?;
            return Err(error);
        }
        transaction.commit()?;
        self.notify_run(id, false)?;
        Ok(())
    }

    #[cfg(test)]
    pub fn open(path: &Path) -> Result<Self> {
        Self::open_with_storage(path, &StoreConfig::default(), None, None)
    }

    pub fn open_with_storage(
        path: &Path,
        config: &StoreConfig,
        executor_id: Option<&str>,
        migration_observer: Option<&crate::MigrationObserver>,
    ) -> Result<Self> {
        let owner_lock = lock_owner(path)?;
        let config = config.domain("harness");
        migration::check_binding(path, &config, executor_id)?;
        let mut connection = Connection::open(path, &config)?;
        connection
            .acquire_owner(0x61726f735f686172)
            .map_err(|error| match error {
                aros_storage::Error::AlreadyOwned => HarnessError::AlreadyOpen,
                other => other.into(),
            })?;
        let migration = pending_migration(&connection)?;
        let report = |stage: &str| -> Result<()> {
            if let (Some(observer), Some(migration)) = (migration_observer, &migration) {
                observer(Some(ServiceMigration { stage: stage.into(), ..migration.clone() }))?;
            }
            Ok(())
        };
        report("schema")?;
        connection.execute_batch(queries::BASE_SCHEMA)?;
        if matches!(config.backend, BackendConfig::Postgres(_)) {
            bind_executor(
                &connection,
                executor_id.ok_or_else(|| {
                    HarnessError::Configuration(
                        "PostgreSQL Harness requires its execution ledger identity".into(),
                    )
                })?,
            )?;
            migration::complete_binding(path, &connection, &config, executor_id.unwrap())?;
        }
        report("attempts")?;
        crate::embeddings::schema::upgrade(&mut connection)?;
        {
            report("projections")?;
            let tx = connection.transaction()?;
            initialize(&tx)?;
            report("commit")?;
            tx.commit()?;
        }
        if migration.is_some() {
            if let Some(observer) = migration_observer {
                observer(None)?;
            }
        }
        let readers = readers::Readers::new(path, config, connection.session_health());
        Ok(Self {
            connection: Mutex::new(connection),
            readers,
            notification: Arc::new(tokio::sync::Notify::new()),
            job_notification: Arc::new(tokio::sync::Notify::new()),
            run_notifications: Mutex::new(HashMap::new()),
            _owner_lock: owner_lock,
        })
    }

    fn run_notification(&self, id: &str, events: bool) -> Result<Arc<tokio::sync::Notify>> {
        let mut entries = self
            .run_notifications
            .lock()
            .map_err(|_| HarnessError::LockPoisoned)?;
        entries
            .retain(|_, entry| entry.events.strong_count() > 0 || entry.state.strong_count() > 0
                || entry.tool_stops.iter().any(|signal| signal.strong_count() > 0));
        let entry = entries.entry(id.into()).or_default();
        let slot = if events {
            &mut entry.events
        } else {
            &mut entry.state
        };
        if let Some(signal) = slot.upgrade() {
            return Ok(signal);
        }
        let signal = Arc::new(tokio::sync::Notify::new());
        *slot = Arc::downgrade(&signal);
        Ok(signal)
    }

    pub fn event_notify_for(&self, id: &str) -> Result<Arc<tokio::sync::Notify>> {
        self.run_notification(id, true)
    }

    pub fn state_notify_for(&self, id: &str) -> Result<Arc<tokio::sync::Notify>> {
        self.run_notification(id, false)
    }

    pub(crate) fn tool_stop_signal(&self, id: &str) -> Result<Arc<AtomicBool>> {
        let mut entries = self.run_notifications.lock().map_err(|_| HarnessError::LockPoisoned)?;
        let entry = entries.entry(id.into()).or_default();
        entry.tool_stops.retain(|signal| signal.strong_count() > 0);
        let signal = Arc::new(AtomicBool::new(false));
        entry.tool_stops.push(Arc::downgrade(&signal));
        Ok(signal)
    }

    pub(crate) fn notify_tool_stop(&self, id: &str) -> Result<()> {
        let entries = self.run_notifications.lock().map_err(|_| HarnessError::LockPoisoned)?;
        if let Some(entry) = entries.get(id) {
            for signal in entry.tool_stops.iter().filter_map(Weak::upgrade) {
                signal.store(true, Ordering::Release);
            }
        }
        Ok(())
    }

    fn notify_run(&self, id: &str, state_changed: bool) -> Result<()> {
        let entries = self
            .run_notifications
            .lock()
            .map_err(|_| HarnessError::LockPoisoned)?;
        if let Some(entry) = entries.get(id) {
            if let Some(signal) = entry.events.upgrade() {
                signal.notify_waiters();
            }
            if state_changed {
                if let Some(signal) = entry.state.upgrade() {
                    signal.notify_waiters();
                }
            }
        }
        self.notification.notify_waiters();
        Ok(())
    }

    pub(crate) fn notify_states(&self, ids: &[String]) -> Result<()> {
        for id in ids { self.notify_run(id, true)?; }
        Ok(())
    }

    // Domain, shared-budget and import transactions can affect several Runs.
    pub fn notify_state_change(&self) -> Result<()> {
        let entries = self
            .run_notifications
            .lock()
            .map_err(|_| HarnessError::LockPoisoned)?;
        for entry in entries.values() {
            if let Some(signal) = entry.events.upgrade() {
                signal.notify_waiters();
            }
            if let Some(signal) = entry.state.upgrade() {
                signal.notify_waiters();
            }
        }
        self.notification.notify_waiters();
        Ok(())
    }

    pub(crate) fn reader(&self) -> Result<readers::Read<'_>> {
        self.readers.acquire()
    }

    pub(crate) fn get_state(&self, id: &str) -> Result<RunState> {
        let connection = self.reader()?;
        get_state(&connection, id)
    }

    pub fn get(&self, id: &str) -> Result<RunSnapshot> {
        let row = {
            let connection = self.reader()?;
            snapshot_row(&connection, id)?
        };
        // The row and both cursors were read together. JSON decoding does not
        // need to hold up unrelated commits or event readers on this connection.
        context::decode(row)
    }

    pub(crate) fn completion_input(&self, id: &str) -> Result<(u64, Vec<aros_protocol::Message>)> {
        let (revision, bodies) = {
            let mut connection = self.reader()?;
            let snapshot = connection.snapshot_transaction()?;
            let result = (get_state(&snapshot, id)?.revision, messages::completion_tail(&snapshot, id)?);
            snapshot.commit()?;
            result
        };
        let messages = bodies.into_iter().map(|body| serde_json::from_str(&body))
            .collect::<std::result::Result<Vec<_>,_>>()?;
        Ok((revision, messages))
    }

    pub fn mutate<T>(
        &self,
        id: &str,
        f: impl FnOnce(&Transaction<'_>, &mut RunSnapshot) -> Result<T>,
    ) -> Result<T> {
        let mut connection = self
            .connection
            .lock()
            .map_err(|_| HarnessError::LockPoisoned)?;
        let transaction = connection.transaction()?;
        let mut snapshot = get_snapshot(&transaction, id)?;
        let before = context::Context::of(&snapshot);
        let result = f(&transaction, &mut snapshot)?;
        context::save_changed(&transaction, &snapshot, Some(&before))?;
        let ready = save_state(&transaction, &snapshot)?;
        transaction.commit()?;
        if snapshot.status != RunStatus::Running { self.notify_tool_stop(id)?; }
        drop(connection);
        self.notify_run(id, true)?;
        self.notify_states(&ready)?;
        Ok(result)
    }
    /// State-only internal work. The projection deliberately omits model
    /// messages and result; public responses must use get/get_snapshot.
    pub(crate) fn mutate_state<T>(
        &self,
        id: &str,
        f: impl FnOnce(&Transaction<'_>, &mut RunState) -> Result<T>,
    ) -> Result<T> {
        let mut connection = self
            .connection
            .lock()
            .map_err(|_| HarnessError::LockPoisoned)?;
        let tx = connection.transaction()?;
        let result = (|| -> Result<_> {
            let mut state = get_state(&tx, id)?;
            let result = f(&tx, &mut state)?;
            let ready = save_state(&tx, &state)?;
            Ok((result, ready, state.status.clone()))
        })();
        let (result, ready, status) = match result {
            Ok(value) => value,
            Err(error) => {
                tx.rollback()?;
                return Err(error);
            }
        };
        tx.commit()?;
        if status != RunStatus::Running { self.notify_tool_stop(id)?; }
        drop(connection);
        self.notify_run(id, true)?;
        self.notify_states(&ready)?;
        Ok(result)
    }

    /// An append transaction sees control/configuration state and an empty
    /// `messages` buffer, not the previous context. Messages pushed by `f` are
    /// appended in order; initial context and completed result are unchanged.
    /// Operations that inspect or replace history must use `mutate` instead.
    pub(crate) fn append_messages<T>(
        &self,
        id: &str,
        f: impl FnOnce(&Transaction<'_>, &mut RunState) -> Result<T>,
    ) -> Result<T> {
        let mut connection = self.connection.lock().map_err(|_| HarnessError::LockPoisoned)?;
        let tx = connection.transaction()?;
        let result = (|| -> Result<_> {
            let mut state = get_state(&tx, id)?;
            let result = f(&tx, &mut state)?;
            context::append(&tx, id, &state.messages)?;
            let ready = save_state(&tx, &state)?;
            Ok((result, ready, state.status.clone()))
        })();
        let (result, ready, status) = match result {
            Ok(value) => value,
            Err(error) => {
                tx.rollback()?;
                return Err(error);
            }
        };
        tx.commit()?;
        if status != RunStatus::Running { self.notify_tool_stop(id)?; }
        drop(connection);
        self.notify_run(id, true)?;
        self.notify_states(&ready)?;
        Ok(result)
    }
}

fn pending_migration(connection: &Connection) -> Result<Option<ServiceMigration>> {
    let existing: bool = connection.query_row(Sql::new(
        "existing Harness ledger",
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='harness_meta')",
        "SELECT EXISTS(SELECT 1 FROM information_schema.tables WHERE table_schema=current_schema() AND table_name='harness_meta')",
    ), [], |row| row.get(0))?;
    if !existing {
        return Ok(None);
    }
    let version: String = connection.query_row(queries::SCHEMA_VERSION, [], |row| row.get(0))?;
    let version: u32 = version.parse().map_err(|_| HarnessError::Configuration(
        format!("invalid Harness schema version: {version}"),
    ))?;
    Ok((version < 7).then(|| ServiceMigration {
        component: "harness".into(),
        from_version: version,
        to_version: 7,
        stage: "schema".into(),
    }))
}

pub(crate) fn lock_owner(path: &Path) -> Result<File> {
    let directory = path.parent().filter(|path| !path.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    aros_state_layout::ensure_control_state_available(directory)
        .map_err(HarnessError::Configuration)?;
    if let Some(parent) = path.parent().filter(|path| !path.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let owner_lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path.with_extension("owner.lock"))?;
    owner_lock.try_lock_exclusive().map_err(|error| {
        if error.kind() == std::io::ErrorKind::WouldBlock {
            HarnessError::AlreadyOpen
        } else {
            HarnessError::Io(error)
        }
    })?;
    aros_state_layout::ensure_control_state_available(directory)
        .map_err(HarnessError::Configuration)?;
    Ok(owner_lock)
}

pub(crate) fn initialize(connection: &Connection) -> Result<()> {
    connection.execute_batch(queries::BASE_SCHEMA)?;
    connection.execute_batch(queries::JOB_SCHEMA)?;
    content_index::add_columns(connection)?;
    crate::domain_control::initialize(connection)?;
    crate::import::initialize(connection)?;
    let has_attempt_request: bool =
        connection.query_row(crate::store::queries::HAS_ATTEMPT_REQUEST, [], |row| {
            row.get(0)
        })?;
    if !has_attempt_request {
        // A Turn's current request may have changed routes since an old
        // attempt. Keep those unknown input boundaries NULL, never backfill.
        connection.execute_batch(crate::store::queries::ADD_ATTEMPT_REQUEST)?;
    }
    context::upgrade(connection)?;
    let version: String = connection.query_row(queries::SCHEMA_VERSION, [], |row| row.get(0))?;
    if version != "7" {
        content_index::upgrade(connection, false)?;
    }
    if !matches!(version.as_str(), "5" | "6" | "7") {
        connection.execute_batch(queries::JOB_BACKFILL)?;
    }
    crate::budgets::initialize(&connection)?;
    crate::purge::initialize(&connection)?;
    crate::costs::initialize(&connection)?;
    directory::initialize(connection)?;
    Ok(())
}

pub(crate) fn bind_executor(connection: &Connection, id: &str) -> Result<()> {
    let existing: Option<String> = connection
        .query_row(
            Sql::new(
                "execution identity",
                "SELECT value FROM harness_meta WHERE key='execution_identity'",
                "SELECT value FROM harness_meta WHERE key='execution_identity'",
            ),
            [],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(existing) = existing {
        if existing != id {
            return Err(HarnessError::Configuration(
                "PostgreSQL Harness belongs to a different execution ledger; relocate its durable execution state before reopening".into()
            ));
        }
    } else {
        connection.execute(
            Sql::new(
                "bind execution identity",
                "INSERT INTO harness_meta(key,value) VALUES('execution_identity',?1)",
                "INSERT INTO harness_meta(key,value) VALUES('execution_identity',$1)",
            ),
            [id],
        )?;
    }
    Ok(())
}

pub(crate) fn get_snapshot(connection: &Connection, id: &str) -> Result<RunSnapshot> {
    context::decode(snapshot_row(connection, id)?)
}
fn snapshot_row(connection: &Connection, id: &str) -> Result<context::SnapshotRow> {
    connection
        .query_row(queries::SNAPSHOT, [id], context::row)
        .optional()?
        .ok_or_else(|| HarnessError::NotFound(id.into()))
}
/// Internal control projection; never a complete public RunSnapshot.
pub(crate) fn get_state(connection: &Connection, id: &str) -> Result<RunState> {
    let (body, seq, stream_after): (String, u64, Option<u64>) = connection
        .query_row(queries::STATE_SNAPSHOT, [id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .optional()?
        .ok_or_else(|| HarnessError::NotFound(id.into()))?;
    let mut state = decode_snapshot(&body, seq)?;
    state.stream_after_seq = stream_after;
    Ok(RunState(state))
}

pub(crate) fn decode_snapshot(body: &str, last_event_seq: u64) -> Result<RunSnapshot> {
    let mut snapshot: RunSnapshot = serde_json::from_str(body)?;
    // The append-only event sequence is authoritative. Model deltas need not
    // rewrite the whole (potentially multimodal) committed context per token.
    snapshot.last_event_seq = last_event_seq;
    snapshot.stream_after_seq = None;
    Ok(snapshot)
}

pub(crate) fn save_snapshot(transaction: &Transaction<'_>, snapshot: &RunSnapshot) -> Result<()> {
    let before = context::Context::of(&get_snapshot(transaction, &snapshot.spec.run_id)?);
    context::save_changed(transaction, snapshot, Some(&before))?;
    save_state(transaction, snapshot).map(|_| ())
}

pub(crate) trait StateMutation {
    fn state_mut(&mut self) -> &mut RunSnapshot;
}
impl StateMutation for RunSnapshot {
    fn state_mut(&mut self) -> &mut RunSnapshot {
        self
    }
}
impl StateMutation for RunState {
    fn state_mut(&mut self) -> &mut RunSnapshot {
        &mut self.0
    }
}

pub(crate) fn emit<S: StateMutation>(
    transaction: &Transaction<'_>,
    snapshot: &mut S,
    kind: RunEventKind,
    data: Value,
) -> Result<()> {
    let snapshot = snapshot.state_mut();
    snapshot.last_event_seq += 1;
    snapshot.revision += 1;
    snapshot.updated_at = now();
    let event = RunEvent {
        schema_version: 1,
        event_id: Uuid::new_v4().to_string(),
        run_id: snapshot.spec.run_id.clone(),
        seq: snapshot.last_event_seq,
        kind,
        occurred_at: snapshot.updated_at.clone(),
        data,
    };
    transaction.execute(
        crate::store::queries::INSERT_EVENT,
        params![event.run_id, event.seq, serde_json::to_string(&event)?, content_index::event(&event)?],
    )?;
    Ok(())
}

#[cfg(test)]
mod stream_tests {
    use super::*;
    use crate::Harness;
    use aros_execution::LocalExecutor;
    use aros_protocol::{DomainRef, Message, MessageRole, ModelConfig, RunSpec, Scope};
    use serde_json::json;

    #[test]
    fn new_reader_replays_latest_inflight_or_interrupted_attempt() {
        let temp = tempfile::tempdir().unwrap();
        let executor = Arc::new(
            LocalExecutor::open(temp.path().join("workspace"), temp.path().join("execution"))
                .unwrap(),
        );
        let harness = Harness::open(temp.path().join("harness.sqlite"), executor.clone()).unwrap();
        let model = ModelConfig {
            base_url: "http://127.0.0.1:9".into(),
            model: "fixture".into(),
            ..Default::default()
        };
        harness
            .submit_run(RunSpec {
                run_id: "stream-position".into(),
                scope: Scope {
                    user_id: "user".into(),
                    workspace_id: "workspace".into(),
                    ..Default::default()
                },
                domain: DomainRef {
                    id: "study".into(),
                    ..Default::default()
                },
                model: model.clone(),
                messages: vec![Message::text("goal", MessageRole::User, "Continue")],
                workspace_root: executor.workspace().root().to_string_lossy().into(),
                ..Default::default()
            })
            .unwrap();
        for _ in 0..1000 {
            harness
                .inner
                .store
                .append_model_delta("stream-position", json!({"text_delta":"old"}))
                .unwrap();
        }
        harness
            .inner
            .store
            .mutate("stream-position", |_, run| {
                run.status = RunStatus::Running;
                Ok(())
            })
            .unwrap();
        let before = harness.get_run("stream-position").unwrap().last_event_seq;
        let (turn, attempt) = harness
            .begin_attempt("stream-position", harness.run_control_state("stream-position").unwrap().revision, None, &json!({}), &model)
            .unwrap()
            .unwrap();
        for text in ["current ", "partial reply"] {
            harness
                .inner
                .store
                .append_model_delta(
                    "stream-position",
                    json!({"turn_id":turn,"attempt_id":attempt,"text_delta":text}),
                )
                .unwrap();
        }
        let current = harness.get_run("stream-position").unwrap();
        assert_eq!(current.stream_after_seq, Some(before));
        assert_eq!(
            harness
                .run_control_state("stream-position")
                .unwrap()
                .stream_after_seq,
            Some(before)
        );
        let replay = harness
            .read_events("stream-position", current.stream_after_seq.unwrap(), 100)
            .unwrap();
        assert_eq!(replay.len(), 3);
        assert_eq!(replay[0].kind, RunEventKind::TurnStarted);
        assert_eq!(replay.last().unwrap().seq, current.last_event_seq);
        harness
            .record_attempt_error(
                "stream-position",
                &turn,
                &attempt,
                &crate::HarnessError::Provider("fixture interruption".into()),
                "failed",
            )
            .unwrap();
        assert_eq!(
            harness.get_run("stream-position").unwrap().stream_after_seq,
            Some(before)
        );
        // A newer attempt supersedes the failed stream, even if it fails
        // without producing a delta. Replaying must never resurrect old text.
        let retry_start = harness.get_run("stream-position").unwrap().last_event_seq;
        let (_, empty_attempt) = harness
            .begin_attempt("stream-position", harness.run_control_state("stream-position").unwrap().revision, Some(turn.clone()), &json!({}), &model)
            .unwrap()
            .unwrap();
        assert_eq!(
            harness.get_run("stream-position").unwrap().stream_after_seq,
            Some(retry_start)
        );
        harness
            .record_attempt_error(
                "stream-position",
                &turn,
                &empty_attempt,
                &crate::HarnessError::Provider("empty retry".into()),
                "failed",
            )
            .unwrap();
        assert_eq!(
            harness.get_run("stream-position").unwrap().stream_after_seq,
            None
        );

        let (_, final_attempt) = harness
            .begin_attempt("stream-position", harness.run_control_state("stream-position").unwrap().revision, Some(turn.clone()), &json!({}), &model)
            .unwrap()
            .unwrap();
        harness
            .inner
            .store
            .append_model_delta(
                "stream-position",
                json!({"turn_id":turn,"attempt_id":final_attempt,"text_delta":"complete reply"}),
            )
            .unwrap();
        harness
            .commit_reply(
                "stream-position",
                &turn,
                &final_attempt,
                &crate::model::ModelReply {
                    raw: json!({}),
                    message: Message::text("final", MessageRole::Assistant, "complete reply"),
                    usage: Default::default(),
                    finish_reason: "stop".into(),
                },
            )
            .unwrap();
        assert_eq!(
            harness.get_run("stream-position").unwrap().stream_after_seq,
            None
        );

        let mut cancelled_spec = current.spec;
        cancelled_spec.run_id = "cancelled-stream".into();
        harness.submit_run(cancelled_spec).unwrap();
        harness
            .inner
            .store
            .mutate("cancelled-stream", |_, run| {
                run.status = RunStatus::Running;
                Ok(())
            })
            .unwrap();
        let cancel_start = harness.get_run("cancelled-stream").unwrap().last_event_seq;
        let (turn, attempt) = harness
            .begin_attempt("cancelled-stream", harness.run_control_state("cancelled-stream").unwrap().revision, None, &json!({}), &model)
            .unwrap()
            .unwrap();
        harness
            .inner
            .store
            .append_model_delta(
                "cancelled-stream",
                json!({"turn_id":turn,"attempt_id":attempt,"text_delta":"retained fragment"}),
            )
            .unwrap();
        harness
            .record_attempt_error(
                "cancelled-stream",
                &turn,
                &attempt,
                &crate::HarnessError::Provider("cancelled".into()),
                "cancelled",
            )
            .unwrap();
        harness.finish_cancel("cancelled-stream").unwrap();
        drop(harness);
        let reopened = Harness::open(temp.path().join("harness.sqlite"), executor).unwrap();
        let cancelled = reopened.get_run("cancelled-stream").unwrap();
        assert_eq!(cancelled.status, RunStatus::Cancelled);
        assert_eq!(cancelled.stream_after_seq, Some(cancel_start));
        let control = reopened.run_control_state("cancelled-stream").unwrap();
        assert_eq!(control.stream_after_seq, Some(cancel_start));
        assert_eq!(control.revision, cancelled.revision);
        assert_eq!(cancelled.messages.len(), 1);
    }

    #[test]
    fn stream_cursor_survives_controls_and_restart_without_changing_committed_context() {
        let temp = tempfile::tempdir().unwrap();
        let executor = Arc::new(
            LocalExecutor::open(temp.path().join("workspace"), temp.path().join("execution"))
                .unwrap(),
        );
        let path = temp.path().join("harness.sqlite");
        let harness = Harness::open(&path, executor.clone()).unwrap();
        let original = harness
            .submit_run(RunSpec {
                run_id: "stream".into(),
                scope: Scope {
                    user_id: "user".into(),
                    workspace_id: "workspace".into(),
                    ..Default::default()
                },
                domain: DomainRef {
                    id: "research".into(),
                    ..Default::default()
                },
                model: ModelConfig {
                    base_url: "http://127.0.0.1:9".into(),
                    model: "unused".into(),
                    ..Default::default()
                },
                messages: vec![Message::text(
                    "material",
                    MessageRole::User,
                    "研究上下文".repeat(20_000),
                )],
                workspace_root: executor.workspace().root().to_string_lossy().into(),
                ..Default::default()
            })
            .unwrap();
        for index in 0..64 {
            harness
                .inner
                .store
                .append_model_delta("stream", json!({"text_delta":index.to_string()}))
                .unwrap();
        }
        let streamed = harness.get_run("stream").unwrap();
        assert_eq!(streamed.revision, original.revision);
        assert_eq!(streamed.messages, original.messages);
        assert_eq!(streamed.last_event_seq, original.last_event_seq + 64);
        assert_eq!(
            harness.list_runs(1).unwrap()[0].last_event_seq,
            streamed.last_event_seq
        );
        let paused = harness.pause("stream").unwrap();
        assert!(paused.last_event_seq > streamed.last_event_seq);
        drop(harness);
        let reopened = Harness::open(&path, executor).unwrap();
        let current = reopened.get_run("stream").unwrap();
        assert_eq!(current.status, RunStatus::Paused);
        assert_eq!(current.last_event_seq, paused.last_event_seq);
        assert_eq!(current.messages, original.messages);
        let events = reopened
            .read_events("stream", original.last_event_seq, 100)
            .unwrap();
        assert!(events.windows(2).all(|pair| pair[1].seq == pair[0].seq + 1));
        assert_eq!(events.last().unwrap().seq, current.last_event_seq);
    }
}
