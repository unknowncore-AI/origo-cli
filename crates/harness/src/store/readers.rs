//! Concurrent projections over committed state. The owning write connection
//! remains the only place that advances Runs or holds the PostgreSQL lease.
use std::{ops::{Deref, DerefMut}, path::{Path, PathBuf}, sync::{Condvar, Mutex}};

use aros_storage::{Connection, SessionHealth, Sql, StoreConfig};

use crate::{HarnessError, Result};

const MAX_READERS: usize = 4;

pub(crate) struct Readers {
    path: PathBuf,
    config: StoreConfig,
    owner: SessionHealth,
    slots: Mutex<Slots>,
    available: Condvar,
}

#[derive(Default)]
struct Slots {
    idle: Vec<Connection>,
    total: usize,
}

impl Readers {
    pub fn new(path: &Path, config: StoreConfig, owner: SessionHealth) -> Self {
        Self { path: path.into(), config, owner, slots: Mutex::new(Slots::default()), available: Condvar::new() }
    }

    pub fn acquire(&self) -> Result<Read<'_>> {
        let mut slots = self.slots.lock().map_err(|_| HarnessError::LockPoisoned)?;
        loop {
            if !self.owner.is_alive() {
                return Err(aros_storage::Error::Unavailable("owning Harness session").into());
            }
            if let Some(connection) = slots.idle.pop() {
                if connection.is_usable() { return Ok(Read { pool: self, connection: Some(connection) }); }
                slots.total -= 1;
            } else if slots.total < MAX_READERS {
                slots.total += 1;
                drop(slots);
                let opened = Connection::open(&self.path, &self.config).and_then(|connection| {
                    connection.execute_batch(Sql::new("read-only projections", "PRAGMA query_only=ON", "SET default_transaction_read_only=on"))?;
                    Ok(connection)
                });
                return match opened {
                    Ok(connection) => Ok(Read { pool: self, connection: Some(connection) }),
                    Err(error) => {
                        self.slots.lock().map_err(|_| HarnessError::LockPoisoned)?.total -= 1;
                        self.available.notify_one();
                        Err(error.into())
                    }
                };
            } else {
                slots = self.available.wait(slots).map_err(|_| HarnessError::LockPoisoned)?;
            }
        }
    }
}

pub(crate) struct Read<'a> {
    pool: &'a Readers,
    connection: Option<Connection>,
}

impl Deref for Read<'_> {
    type Target = Connection;
    fn deref(&self) -> &Connection { self.connection.as_ref().expect("reader is leased until drop") }
}

impl DerefMut for Read<'_> {
    fn deref_mut(&mut self) -> &mut Connection { self.connection.as_mut().expect("reader is leased until drop") }
}

impl Drop for Read<'_> {
    fn drop(&mut self) {
        if let Ok(mut slots) = self.pool.slots.lock() {
            let connection = self.connection.take().expect("reader is returned once");
            if connection.is_usable() { slots.idle.push(connection); }
            else { slots.total -= 1; }
            self.pool.available.notify_one();
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{store, Harness};
    use aros_execution::LocalExecutor;
    use aros_protocol::*;
    use serde_json::json;
    use std::{sync::Arc, time::Duration};

    #[test]
    fn projections_read_committed_state_while_owner_has_an_uncommitted_write() {
        let temp = tempfile::tempdir().unwrap();
        let executor = Arc::new(LocalExecutor::open(temp.path().join("workspace"), temp.path().join("execution")).unwrap());
        let harness = Harness::open(temp.path().join("harness.sqlite"), executor.clone()).unwrap();
        harness.submit_run(RunSpec {
            run_id: "concurrent".into(),
            model: ModelConfig { base_url: "http://127.0.0.1:9".into(), model: "unused".into(), ..Default::default() },
            scope: Scope { user_id: "user".into(), workspace_id: "workspace".into(), ..Default::default() },
            messages: vec![Message::text("goal", MessageRole::User, "Preserve the committed research. ".repeat(32768))],
            workspace_root: executor.workspace().root().to_string_lossy().into(),
            ..Default::default()
        }).unwrap();
        let original = harness.get_run("concurrent").unwrap().messages;
        let paused = harness.pause("concurrent").unwrap();
        harness.update_context_command("concurrent", ContextUpdateRequest {
            command_id: "select-context".into(),
            source_ref: "checkpoint://research/selected".into(),
            messages: vec![Message::text("selected", MessageRole::User, "Continue from the selected research context")],
            expected_revision: Some(paused.revision),
            initial_context_refresh: None,
        }).unwrap();
        harness.resume("concurrent").unwrap();
        assert!(!harness.should_stop("concurrent").unwrap());
        let before = harness.get_run("concurrent").unwrap();
        let mut owner = harness.inner.store.connection.lock().unwrap();
        let transaction = owner.transaction().unwrap();
        let mut changing = store::get_state(&transaction, "concurrent").unwrap();
        changing.status = RunStatus::Paused;
        store::emit(&transaction, &mut changing, RunEventKind::StatusChanged, json!({"status":"paused"})).unwrap();
        store::save_state(&transaction, &changing).unwrap();
        let reader = harness.clone();
        let (sent, received) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let snapshot = reader.get_run("concurrent").unwrap();
            let events = reader.read_events_bounded("concurrent", snapshot.last_event_seq, 128, 1024).unwrap();
            let control = reader.run_control_state("concurrent").unwrap();
            let directory = reader.run_index(&RunIndexQuery::default()).unwrap();
            assert!(!reader.should_stop("concurrent").unwrap());
            assert!(reader.pending_turn("concurrent").unwrap().is_none());
            assert!(reader.pending_tools("concurrent").unwrap().is_empty());
            assert_eq!(reader.run_usage_summary("concurrent").unwrap().known_total_tokens, 0);
            assert!(!reader.context_allows_completion(&snapshot).unwrap());
            let archive = reader.context_archive("concurrent", 0).unwrap();
            sent.send((snapshot, events, control, directory, archive)).unwrap();
        });
        let (snapshot, events, control, directory, archive) = received.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(archive.messages, original);
        assert_eq!(snapshot, before);
        assert!(events.is_empty());
        assert_eq!(control.status, before.status);
        assert_eq!(directory.items[0].status, before.status);
        transaction.commit().unwrap();
        drop(owner);
        worker.join().unwrap();
        let after = harness.get_run("concurrent").unwrap();
        assert_eq!(after.status, RunStatus::Paused);
        assert_eq!(after.revision, before.revision + 1);
        assert_eq!(after.last_event_seq, before.last_event_seq + 1);
        assert_eq!(harness.read_events("concurrent", before.last_event_seq, 128).unwrap().len(), 1);
        assert_eq!(after.messages, before.messages);
    }
}
