//! External CLI conversations: durable input delivery and native thread identity.
//! Process ownership/output/cancellation stay in LocalExecutor. Each explicitly
//! submitted input gets one execution; uncertain executions are never replayed.
use crate::{loop_output, loop_protocol};
use crate::store::*;
use crate::{AgentLoopSpec, LoopAttachment, LoopInput, LoopInputState, LoopProfile, LoopProtocol};
use aros_execution::{ExecutionError, LocalExecutor, OutputChunk, OutputStream};
use aros_protocol::{ExecutionRequest, ExecutionStatus, Scope};
use aros_storage::{params, Connection, OptionalExtension, Sql, StoreConfig};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::Path, sync::Arc};

const PARSE_PAGE: usize = 256 * 1024;

#[derive(Clone, Serialize, Deserialize)]
struct LoopRecord {
    spec: AgentLoopSpec,
    profile: LoopProfile,
    thread_id: Option<String>,
    cancelled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    executor_id: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
struct InputRecord {
    input: LoopInput,
    #[serde(default)]
    cancel_requested: bool,
    request: Option<ExecutionRequest>,
    offset: u64,
    #[serde(default)]
    event_start: Option<u64>,
    // Read legacy partial-event records once, then retain only their log range.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    buffer: Vec<u8>,
    native_outcome: Option<String>,
    protocol_error: Option<String>,
}

struct InputCursor {
    execution_id: String,
    offset: u64,
    event_start: Option<u64>,
    legacy_buffer_len: u64,
}

#[derive(Clone)]
pub struct AgentLoopStore {
    store: Store,
    executor: Arc<LocalExecutor>,
    profiles: Arc<BTreeMap<String, LoopProfile>>,
    executor_id: String,
}

impl AgentLoopStore {
    pub fn change_notify(&self) -> Arc<tokio::sync::Notify> {
        self.store.changes.notification.clone()
    }
    pub fn observes_external_changes(&self) -> bool {
        self.store.changes.observes_external_changes()
    }
    pub fn open(
        path: impl AsRef<Path>,
        owner: Scope,
        executor: Arc<LocalExecutor>,
        profiles: Vec<LoopProfile>,
    ) -> Result<Self> {
        Self::open_with_storage(path, owner, executor, profiles, sqlite_config())
    }
    pub fn open_with_storage(
        path: impl AsRef<Path>,
        owner: Scope,
        executor: Arc<LocalExecutor>,
        profiles: Vec<LoopProfile>,
        config: StoreConfig,
    ) -> Result<Self> {
        let mut configured = BTreeMap::new();
        for p in profiles {
            valid_id(&p.id)?;
            if !Path::new(&p.program).is_absolute() || !Path::new(&p.program).is_file() {
                return Err(ControlError::Invalid(
                    "loop profile program must name an installed absolute executable".into(),
                ));
            }
            loop_protocol::validate_args(&p)?;
            if p.max_output_bytes == Some(0) || p.timeout_ms == Some(0) {
                return Err(ControlError::Invalid(
                    "profile output limit and timeout must be positive when set".into(),
                ));
            }
            if configured.insert(p.id.clone(), p).is_some() {
                return Err(ControlError::Invalid("duplicate loop profile".into()));
            }
        }
        let store = Store::open_with_storage(path, owner, config)?;
        let executor_id = executor.identity()?;
        let mut db = store.connect()?;
        if !db.is_postgres() {
            // Legacy local records acquire the existing execution ledger identity.
            // PG imports bind them explicitly while preserving the source cut.
            let tx = write_transaction(&mut db)?;
            let mut statement=tx.prepare(Sql {name:"agent_loop_select_agent_loops_1",sqlite:"SELECT record FROM agent_loops WHERE json_extract(record,'$.executor_id') IS NULL",postgres:"SELECT record FROM agent_loops WHERE (record::jsonb #>> '{executor_id}') IS NULL"})?;
            let rows = statement
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            for raw in rows {
                let mut row: LoopRecord = decode(raw)?;
                row.executor_id = Some(executor_id.clone());
                save_loop(&tx, &row)?;
            }
            tx.commit()?;
        }
        Ok(Self {
            store,
            executor,
            profiles: Arc::new(configured),
            executor_id,
        })
    }
    pub fn owner(&self) -> &Scope {
        &self.store.owner
    }
    /// Only profile identities are exposed; executable/configuration paths remain
    /// host installation details. Existing attachments freeze the selected profile.
    pub fn profiles(&self) -> Vec<String> {
        self.profiles.keys().cloned().collect()
    }
    pub fn create(&self, spec: AgentLoopSpec, command_id: &str) -> Result<LoopAttachment> {
        valid_id(&spec.id)?;
        self.store.scope(&spec.scope)?;
        if let Some(id) = &spec.session_id {
            valid_id(id)?;
        }
        let request = json(&serde_json::json!({"op":"loop_create","spec":spec}))?;
        let mut db = self.store.connect()?;
        let tx = write_transaction(&mut db)?;
        if let Some(saved) = replay::<AgentLoopSpec>(&tx, command_id, &request)? {
            tx.commit()?;
            return self.attach(&saved.id);
        }
        if find_loop(&tx, &spec.id)?.is_some() {
            return Err(ControlError::Conflict("loop id already exists".into()));
        }
        self.executor.workspace().list(&spec.cwd, 1)?;
        let profile = self
            .profiles
            .get(&spec.profile_id)
            .ok_or_else(|| ControlError::Invalid("unknown installed CLI profile".into()))?
            .clone();
        let row = LoopRecord {
            spec: spec.clone(),
            profile,
            thread_id: None,
            cancelled: false,
            executor_id: Some(self.executor_id.clone()),
        };
        tx.execute(
            Sql {
                name: "agent_loop_insert_agent_loops_1",
                sqlite: "INSERT INTO agent_loops VALUES(?1,?2)",
                postgres: "INSERT INTO agent_loops VALUES($1,$2)",
            },
            params![spec.id, json(&row)?],
        )?;
        remember(&tx, command_id, &request, &spec)?;
        tx.commit()?;
        self.attach(&spec.id)
    }
    /// Persist a human/tool input before dispatch. Reusing command_id returns its
    /// original acceptance; it never creates a second CLI turn.
    pub fn input(&self, id: &str, text: &str, command_id: &str) -> Result<LoopInput> {
        if text.trim().is_empty() {
            return Err(ControlError::Invalid(
                "input must contain text".into(),
            ));
        }
        let request = json(&serde_json::json!({"op":"loop_input","id":id,"text":text}))?;
        let mut db = self.store.connect()?;
        let tx = write_transaction(&mut db)?;
        if let Some(saved) = replay(&tx, command_id, &request)? {
            return Ok(saved);
        }
        let mut row = require_loop(&tx, id)?;
        let input_id = identity(&(id, command_id))?;
        let input = LoopInput {
            id: input_id.clone(),
            sequence: 0,
            text: text.into(),
            state: LoopInputState::Queued,
            execution_id: format!("loop-{}", input_id),
            created_at_ms: now_ms(),
            finished_at_ms: None,
            error: None,
        };
        let mut record = InputRecord {
            input,
            cancel_requested: false,
            request: None,
            offset: 0,
            event_start: Some(0),
            buffer: Vec::new(),
            native_outcome: None,
            protocol_error: None,
        };
        record.input.sequence = tx.query_row(
            Sql {name:"agent_loop_insert_loop_inputs_1",sqlite:"INSERT INTO loop_inputs(id,loop_id,state,record) VALUES(?1,?2,'queued','') RETURNING sequence",postgres:"INSERT INTO loop_inputs(id,loop_id,state,record) VALUES($1,$2,'queued','') RETURNING sequence"},
            params![input_id, id], |row| row.get(0),
        )?;
        save_input(&tx, &record)?;
        row.cancelled = false;
        save_loop(&tx, &row)?;
        remember(&tx, command_id, &request, &record.input)?;
        tx.commit()?;
        self.store.changes.notification.notify_waiters();
        Ok(record.input)
    }
    pub fn attach(&self, id: &str) -> Result<LoopAttachment> {
        let db = self.store.connect()?;
        let row = require_loop(&db, id)?;
        let pending = db.query_row(
            Sql {
                name: "agent_loop_select_loop_inputs_1",
                sqlite: "SELECT COUNT(*) FROM loop_inputs WHERE loop_id=?1 AND state='queued'",
                postgres: "SELECT COUNT(*) FROM loop_inputs WHERE loop_id=$1 AND state='queued'",
            },
            [id],
            |r| r.get(0),
        )?;
        let current:Option<String>=db.query_row(Sql {name:"agent_loop_select_loop_inputs_2",sqlite:"SELECT record FROM loop_inputs WHERE loop_id=?1 ORDER BY CASE WHEN state IN ('dispatching','running','uncertain') THEN 0 ELSE 1 END,sequence DESC LIMIT 1",postgres:"SELECT record FROM loop_inputs WHERE loop_id=$1 ORDER BY CASE WHEN state IN ('dispatching','running','uncertain') THEN 0 ELSE 1 END,sequence DESC LIMIT 1"},[id],|r|r.get(0)).optional()?;
        let current: Option<InputRecord> = current.map(decode).transpose()?;
        let execution = match &current {
            Some(r) if row.executor_id.as_deref() == Some(&self.executor_id) => {
                self.executor.receipt(&r.input.execution_id)?
            }
            Some(_) => None,
            None => None,
        };
        Ok(LoopAttachment {
            spec: row.spec,
            thread_id: row.thread_id,
            cancelled: row.cancelled,
            pending_inputs: pending,
            current_input: current.map(|r| r.input),
            execution,
        })
    }
    pub fn list(
        &self,
        project: Option<&str>,
        session: Option<&str>,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<LoopAttachment>> {
        page_limit(limit)?;
        let db = self.store.connect()?;
        let mut q=db.prepare(Sql {name:"agent_loop_select_agent_loops_2",sqlite:"SELECT id FROM agent_loops WHERE id>?1 AND (?2 IS NULL OR json_extract(record,'$.spec.scope.project_id')=?2) AND (?3 IS NULL OR json_extract(record,'$.spec.session_id')=?3) ORDER BY id LIMIT ?4",postgres:"SELECT id FROM agent_loops WHERE id>$1 AND ($2::text IS NULL OR (record::jsonb #>> '{spec,scope,project_id}')=$2) AND ($3::text IS NULL OR (record::jsonb #>> '{spec,session_id}')=$3) ORDER BY id LIMIT $4"})?;
        let ids = q
            .query_map(
                params![after.unwrap_or(""), project, session, limit as i64],
                |r| r.get::<_, String>(0),
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        ids.iter().map(|id| self.attach(id)).collect()
    }
    pub fn inputs(&self, id: &str, after_sequence: u64, limit: usize) -> Result<Vec<LoopInput>> {
        page_limit(limit)?;
        let db = self.store.connect()?;
        require_loop(&db, id)?;
        let mut q=db.prepare(Sql {name:"agent_loop_select_loop_inputs_3",sqlite:"SELECT record FROM loop_inputs WHERE loop_id=?1 AND sequence>?2 ORDER BY sequence LIMIT ?3",postgres:"SELECT record FROM loop_inputs WHERE loop_id=$1 AND sequence>$2 ORDER BY sequence LIMIT $3"})?;
        let rows = q.query_map(params![id, after_sequence, limit as i64], |r| {
            r.get::<_, String>(0)
        })?;
        rows.map(|r| Ok(decode::<InputRecord>(r?)?.input)).collect()
    }
    pub fn output(
        &self,
        id: &str,
        input_id: &str,
        stream: OutputStream,
        offset: u64,
        max_bytes: usize,
    ) -> Result<OutputChunk> {
        if !(1..=1024 * 1024).contains(&max_bytes) {
            return Err(ControlError::Invalid(
                "output page must be 1..1048576 bytes".into(),
            ));
        }
        let db = self.store.connect()?;
        let row = require_loop(&db, id)?;
        if row.executor_id.as_deref() != Some(&self.executor_id) {
            return Err(ControlError::Conflict(
                "native output belongs to another execution ledger; read it on the owning runtime"
                    .into(),
            ));
        }
        let raw: Option<String> = db
            .query_row(
                Sql {
                    name: "agent_loop_select_loop_inputs_4",
                    sqlite: "SELECT record FROM loop_inputs WHERE loop_id=?1 AND id=?2",
                    postgres: "SELECT record FROM loop_inputs WHERE loop_id=$1 AND id=$2",
                },
                params![id, input_id],
                |r| r.get(0),
            )
            .optional()?;
        let input: InputRecord =
            decode(raw.ok_or_else(|| ControlError::NotFound(input_id.into()))?)?;
        Ok(self
            .executor
            .read_output(&input.input.execution_id, stream, offset, max_bytes)?)
    }
    pub fn pending(&self, limit: usize) -> Result<Vec<String>> {
        page_limit(limit)?;
        let db = self.store.connect()?;
        let mut q=db.prepare(Sql {name:"agent_loop_select_loop_inputs_5",sqlite:"SELECT i.loop_id FROM loop_inputs i JOIN agent_loops l ON l.id=i.loop_id WHERE i.state IN ('queued','dispatching','running') AND json_extract(l.record,'$.executor_id')=?2 AND NOT EXISTS(SELECT 1 FROM loop_inputs u WHERE u.loop_id=i.loop_id AND u.state='uncertain') GROUP BY i.loop_id ORDER BY MIN(sequence) LIMIT ?1",postgres:"SELECT i.loop_id FROM loop_inputs i JOIN agent_loops l ON l.id=i.loop_id WHERE i.state IN ('queued','dispatching','running') AND (l.record::jsonb #>> '{executor_id}')=$2 AND NOT EXISTS(SELECT 1 FROM loop_inputs u WHERE u.loop_id=i.loop_id AND u.state='uncertain') GROUP BY i.loop_id ORDER BY MIN(sequence) LIMIT $1"})?;
        let rows = q
            .query_map(params![limit as i64, self.executor_id], |r| r.get(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }
    /// A stable page of this executor's actionable conversations. The caller
    /// wraps the cursor after the last page, so long-running early conversations
    /// cannot indefinitely hide newer inputs or completed process output.
    pub fn pending_after(&self, after: Option<&str>, limit: usize) -> Result<Vec<String>> {
        page_limit(limit)?;
        let db = self.store.connect()?;
        let mut query = db.prepare(Sql {
            name: "agent_loop_pending_after",
            sqlite: "SELECT l.id FROM agent_loops l WHERE l.id > ?1 AND json_extract(l.record,'$.executor_id')=?2 AND EXISTS(SELECT 1 FROM loop_inputs i WHERE i.loop_id=l.id AND i.state IN ('queued','dispatching','running')) AND NOT EXISTS(SELECT 1 FROM loop_inputs u WHERE u.loop_id=l.id AND u.state='uncertain') ORDER BY l.id LIMIT ?3",
            postgres: "SELECT l.id FROM agent_loops l WHERE l.id > $1 AND (l.record::jsonb #>> '{executor_id}')=$2 AND EXISTS(SELECT 1 FROM loop_inputs i WHERE i.loop_id=l.id AND i.state IN ('queued','dispatching','running')) AND NOT EXISTS(SELECT 1 FROM loop_inputs u WHERE u.loop_id=l.id AND u.state='uncertain') ORDER BY l.id LIMIT $3",
        })?;
        let rows = query
            .query_map(
                params![after.unwrap_or(""), self.executor_id, limit as i64],
                |row| row.get(0),
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }
    /// Advance one native turn and dispatch at most one explicitly queued input.
    /// Reopen calls this same method. Dispatching intents call start_background
    /// with the same ID; its receipt prevents duplicate external side effects.
    pub fn advance(&self, id: &str) -> Result<LoopAttachment> {
        self.advance_pending(id)?;
        self.attach(id)
    }

    /// Background progression does not need the full user-facing attachment.
    /// Public readers continue to obtain it through `advance` or `attach`.
    pub fn advance_pending(&self, id: &str) -> Result<()> {
        let mut db = self.store.connect()?;
        if require_loop(&db, id)?.executor_id.as_deref() != Some(&self.executor_id) {
            return Ok(());
        }
        let active: Option<(String, String, bool, String)> = db.query_row(Sql {
            name: "agent_loop_active_input_identity",
            sqlite: "SELECT id,state,COALESCE(json_extract(record,'$.cancel_requested'),0),json_extract(record,'$.input.execution_id') FROM loop_inputs WHERE loop_id=?1 AND state IN ('dispatching','running','uncertain') ORDER BY sequence LIMIT 1",
            postgres: "SELECT id,state,COALESCE((record::jsonb->>'cancel_requested')::boolean,false),record::jsonb#>>'{input,execution_id}' FROM loop_inputs WHERE loop_id=$1 AND state IN ('dispatching','running','uncertain') ORDER BY sequence LIMIT 1",
        }, [id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))).optional()?;
        if let Some((input_id, state, cancel_requested, execution_id)) = active {
            if state == "dispatching" {
                self.dispatch(id, &input_id)?;
            } else if cancel_requested {
                if let Some(receipt) = self.executor.receipt(&execution_id)? {
                    if receipt.status != ExecutionStatus::Unknown {
                        self.executor.cancel(&execution_id)?;
                    }
                }
            }
            self.observe(id, &input_id)?;
        }
        let tx = write_transaction(&mut db)?;
        let row = require_loop(&tx, id)?;
        let active:bool=tx.query_row(Sql {name:"agent_loop_select_loop_inputs_7",sqlite:"SELECT EXISTS(SELECT 1 FROM loop_inputs WHERE loop_id=?1 AND state IN ('dispatching','running','uncertain'))",postgres:"SELECT EXISTS(SELECT 1 FROM loop_inputs WHERE loop_id=$1 AND state IN ('dispatching','running','uncertain'))"},[id],|r|r.get(0))?;
        if row.cancelled || active {
            tx.commit()?;
            return Ok(());
        }
        let next:Option<String>=tx.query_row(Sql {name:"agent_loop_select_loop_inputs_8",sqlite:"SELECT record FROM loop_inputs WHERE loop_id=?1 AND state='queued' ORDER BY sequence LIMIT 1",postgres:"SELECT record FROM loop_inputs WHERE loop_id=$1 AND state='queued' ORDER BY sequence LIMIT 1"},[id],|r|r.get(0)).optional()?;
        let Some(raw) = next else {
            tx.commit()?;
            return Ok(());
        };
        let mut next: InputRecord = decode(raw)?;
        let prior:bool=tx.query_row(Sql {name:"agent_loop_select_loop_inputs_9",sqlite:"SELECT EXISTS(SELECT 1 FROM loop_inputs WHERE loop_id=?1 AND sequence<?2 AND state!='cancelled')",postgres:"SELECT EXISTS(SELECT 1 FROM loop_inputs WHERE loop_id=$1 AND sequence<$2 AND state!='cancelled')"},params![id,next.input.sequence],|r|r.get(0))?;
        if prior && row.thread_id.is_none() {
            next.input.state = LoopInputState::Failed;
            next.input.error=Some("the previous CLI turn produced no durable native thread id; create a new loop to start a new conversation".into());
            next.input.finished_at_ms = Some(now_ms());
            save_input(&tx, &next)?;
            tx.commit()?;
            return Ok(());
        }
        let command = loop_protocol::command(&row.profile, row.thread_id.as_deref());
        next.request = Some(ExecutionRequest {
            execution_id: next.input.execution_id.clone(),
            command,
            stdin: Some(next.input.text.clone()),
            cwd: row.spec.cwd.clone(),
            timeout_ms: row.profile.timeout_ms,
            max_output_bytes: row.profile.max_output_bytes,
            ..Default::default()
        });
        next.input.state = LoopInputState::Dispatching;
        save_input(&tx, &next)?;
        tx.commit()?;
        self.dispatch(id, &next.input.id)?;
        Ok(())
    }
    fn dispatch(&self, id: &str, input_id: &str) -> Result<()> {
        let mut db = self.store.connect()?;
        let row = require_loop(&db, id)?;
        if row.executor_id.as_deref() != Some(&self.executor_id) {
            return Ok(());
        }
        let input = get_input(&db, id, input_id)?;
        if input.input.state != LoopInputState::Dispatching {
            return Ok(());
        }
        let request = input.request.clone().ok_or_else(|| {
            ControlError::Conflict("dispatch intent has no execution request".into())
        })?;
        let cancelled = row.cancelled || input.cancel_requested;
        // The original intent and execution ID are already durable. Execution
        // orders registration against cancellation without holding this user's
        // control writer while a native supervisor acknowledges ownership.
        let outcome = if cancelled {
            self.executor.cancel_pending(request.clone())
        } else {
            self.executor.start_background(request.clone())
        };
        let conflicting = matches!(&outcome, Err(ExecutionError::ExecutionConflict(_)));
        let registered = outcome.is_ok()
            || (!conflicting
                && self
                    .executor
                    .receipt_snapshot(&input.input.execution_id)?
                    .is_some());
        let failure = outcome.err();
        let tx = write_transaction(&mut db)?;
        let row = require_loop(&tx, id)?;
        let mut input = get_input(&tx, id, input_id)?;
        let cancel_after_start =
            !cancelled && !conflicting && (row.cancelled || input.cancel_requested);
        if input.input.state == LoopInputState::Dispatching {
            if registered {
                input.input.state = LoopInputState::Running;
            } else if !cancelled && !cancel_after_start {
                input.input.state = LoopInputState::Failed;
                input.input.finished_at_ms = Some(now_ms());
            }
            if let Some(error) = &failure {
                input.input.error = Some(error.to_string());
            }
            save_input(&tx, &input)?;
        }
        tx.commit()?;
        if cancelled && !registered {
            return Err(failure.expect("unregistered execution has no successful receipt").into());
        }
        if cancel_after_start {
            // Cancellation can arrive during registration/acknowledgement. Its
            // original request also records a terminal receipt if registration
            // has not happened, so a late dispatcher cannot run cancelled work.
            self.executor.cancel_pending(request)?;
            let tx = write_transaction(&mut db)?;
            let mut input = get_input(&tx, id, input_id)?;
            if input.input.state == LoopInputState::Dispatching {
                input.input.state = LoopInputState::Running;
                save_input(&tx, &input)?;
            }
            tx.commit()?;
        }
        Ok(())
    }
    fn observe(&self, id: &str, input_id: &str) -> Result<()> {
        let mut db = self.store.connect()?;
        let observed_loop = require_loop(&db, id)?;
        if observed_loop.executor_id.as_deref() != Some(&self.executor_id) {
            return Ok(());
        }
        let before = input_cursor(&db, id, input_id)?;
        let Some(receipt) = self.executor.receipt(&before.execution_id)? else {
            return Ok(());
        };
        let chunk = self.executor.read_output(
            &before.execution_id,
            OutputStream::Stdout,
            before.offset,
            PARSE_PAGE,
        )?;
        let stopped = receipt.status.is_terminal() || receipt.status == ExecutionStatus::Unknown;
        if !stopped && chunk.next_offset == before.offset {
            return Ok(());
        }
        let mut event_start = before.event_start
            .unwrap_or_else(|| before.offset.saturating_sub(before.legacy_buffer_len));
        let mut events = Vec::new();
        let mut consume = |start, end| -> Result<()> {
            if end > start {
                events.push(loop_output::observe(
                    &self.executor, &before.execution_id, &observed_loop.profile.protocol,
                    start, end, before.offset, &chunk.data,
                )?);
            }
            Ok(())
        };
        if observed_loop.profile.protocol != LoopProtocol::ClaudeCodeJson {
            for (index, byte) in chunk.data.iter().enumerate() {
                if *byte == b'\n' {
                    let end = before.offset + index as u64;
                    consume(event_start, end)?;
                    event_start = end + 1;
                }
            }
        }
        if stopped && chunk.next_offset >= chunk.total_bytes && event_start < chunk.next_offset {
            consume(event_start, chunk.next_offset)?;
            event_start = chunk.next_offset;
        }
        // Event reads/parsing do not hold the domain writer transaction. A
        // concurrent observation can win; only its matching cursor commits.
        let tx = write_transaction(&mut db)?;
        let mut input = get_input(&tx, id, input_id)?;
        let mut row = require_loop(&tx, id)?;
        if input.offset != before.offset
            || !matches!(
                input.input.state,
                LoopInputState::Running | LoopInputState::Uncertain
            )
        {
            return Ok(());
        }
        input.offset = chunk.next_offset;
        input.event_start = Some(event_start);
        input.buffer.clear();
        for event in events {
            observe_event(&mut row, &mut input, event);
        }
        if stopped && input.offset >= chunk.total_bytes {
            input.input.state = match receipt.status {
                ExecutionStatus::Unknown => LoopInputState::Uncertain,
                ExecutionStatus::Cancelled => LoopInputState::Cancelled,
                ExecutionStatus::Completed
                    if input.native_outcome.as_deref() == Some("completed")
                        && row.thread_id.is_some()
                        && input.protocol_error.is_none()
                        && !receipt.stdout_truncated =>
                {
                    LoopInputState::Completed
                }
                _ => LoopInputState::Failed,
            };
            if input.input.state != LoopInputState::Uncertain {
                input.input.finished_at_ms = Some(now_ms());
            }
            input.input.error=input.protocol_error.clone().or_else(||receipt.error.clone()).or_else(|| {
                if input.input.state==LoopInputState::Failed {Some("CLI exited without a complete native turn/thread receipt".into())}
                else if input.input.state==LoopInputState::Uncertain {Some("execution supervisor was lost; native history is retained, but this input is not replayed".into())}
                else {None}
            });
        }
        save_loop(&tx, &row)?;
        save_input(&tx, &input)?;
        tx.commit()?;
        Ok(())
    }
    pub fn cancel(&self, id: &str, command_id: &str) -> Result<LoopAttachment> {
        let request = json(&serde_json::json!({"op":"loop_cancel","id":id}))?;
        let mut db = self.store.connect()?;
        let tx = write_transaction(&mut db)?;
        let local = require_loop(&tx, id)?.executor_id.as_deref() == Some(&self.executor_id);
        let old = replay::<Vec<String>>(&tx, command_id, &request)?;
        let executions = if let Some(ids) = old {
            ids
        } else {
            let mut row = require_loop(&tx, id)?;
            row.cancelled = true;
            save_loop(&tx, &row)?;
            let rows = {
                let mut q=tx.prepare(Sql {name:"agent_loop_select_loop_inputs_10",sqlite:"SELECT record FROM loop_inputs WHERE loop_id=?1 AND state IN ('queued','dispatching','running','uncertain')",postgres:"SELECT record FROM loop_inputs WHERE loop_id=$1 AND state IN ('queued','dispatching','running','uncertain')"})?;
                let rows = q
                    .query_map([id], |r| r.get::<_, String>(0))?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                rows
            };
            let mut ids = Vec::new();
            for raw in rows {
                let mut r: InputRecord = decode(raw)?;
                if r.input.state != LoopInputState::Queued {
                    ids.push(r.input.execution_id.clone());
                }
                r.cancel_requested = true;
                if r.input.state == LoopInputState::Queued {
                    r.input.state = LoopInputState::Cancelled;
                    r.input.finished_at_ms = Some(now_ms());
                }
                save_input(&tx, &r)?;
            }
            remember(&tx, command_id, &request, &ids)?;
            ids
        };
        tx.commit()?;
        self.store.changes.notification.notify_waiters();
        for execution in executions.into_iter().filter(|_| local) {
            if self.executor.receipt_snapshot(&execution)?.is_some() {
                self.executor.cancel(&execution)?;
            } else {
                let raw: Option<String> = db.query_row(Sql {
                    name: "agent_loop_cancel_execution_intent",
                    sqlite: "SELECT record FROM loop_inputs WHERE loop_id=?1 AND json_extract(record,'$.input.execution_id')=?2",
                    postgres: "SELECT record FROM loop_inputs WHERE loop_id=$1 AND record::jsonb#>>'{input,execution_id}'=$2",
                }, params![id, execution], |row| row.get(0)).optional()?;
                let input: InputRecord = decode(raw.ok_or_else(|| ControlError::NotFound(execution.clone()))?)?;
                let request = input.request.ok_or_else(|| ControlError::Conflict("dispatch intent has no execution request".into()))?;
                self.executor.cancel_pending(request)?;
            }
        }
        self.attach(id)
    }
}

fn observe_event(
    row: &mut LoopRecord,
    input: &mut InputRecord,
    event: serde_json::Result<loop_protocol::NativeEvent>,
) {
    let Ok(event) = event else {
        input.protocol_error = Some("CLI stdout contains an invalid JSON event".into());
        return;
    };
    if let Some(id) = event.thread_id {
        if id.is_empty()
            || id.len() > 256
            || id.starts_with('-')
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
        {
            input.protocol_error = Some("CLI returned an invalid thread id".into());
        } else if row.thread_id.as_ref().is_some_and(|old| old != &id) {
            input.protocol_error = Some("CLI resumed a different native thread".into());
        } else {
            row.thread_id = Some(id);
        }
    }
    match event.outcome {
        Some(Ok(())) => input.native_outcome = Some("completed".into()),
        Some(Err(error)) => {
            input.native_outcome = Some("failed".into());
            input.protocol_error = Some(error.chars().take(2048).collect());
        }
        None => {}
    }
}
fn find_loop(db: &Connection, id: &str) -> Result<Option<LoopRecord>> {
    db.query_row(
        Sql {
            name: "agent_loop_select_agent_loops_3",
            sqlite: "SELECT record FROM agent_loops WHERE id=?1",
            postgres: "SELECT record FROM agent_loops WHERE id=$1",
        },
        [id],
        |r| r.get::<_, String>(0),
    )
    .optional()?
    .map(decode)
    .transpose()
}
fn require_loop(db: &Connection, id: &str) -> Result<LoopRecord> {
    find_loop(db, id)?.ok_or_else(|| ControlError::NotFound(id.into()))
}
fn save_loop(db: &Connection, row: &LoopRecord) -> Result<()> {
    db.execute(
        Sql {
            name: "agent_loop_update_agent_loops_1",
            sqlite: "UPDATE agent_loops SET record=?2 WHERE id=?1",
            postgres: "UPDATE agent_loops SET record=$2 WHERE id=$1",
        },
        params![row.spec.id, json(row)?],
    )?;
    Ok(())
}
fn input_cursor(db: &Connection, id: &str, input: &str) -> Result<InputCursor> {
    db.query_row(Sql {
        name: "agent_loop_input_cursor",
        sqlite: "SELECT json_extract(record,'$.input.execution_id'),json_extract(record,'$.offset'),json_extract(record,'$.event_start'),COALESCE(json_array_length(record,'$.buffer'),0) FROM loop_inputs WHERE loop_id=?1 AND id=?2",
        postgres: "SELECT record::jsonb#>>'{input,execution_id}',(record::jsonb->>'offset')::bigint,(record::jsonb->>'event_start')::bigint,COALESCE(jsonb_array_length(record::jsonb->'buffer'),0) FROM loop_inputs WHERE loop_id=$1 AND id=$2",
    }, params![id, input], |row| Ok(InputCursor {
        execution_id: row.get(0)?, offset: row.get(1)?, event_start: row.get(2)?, legacy_buffer_len: row.get(3)?,
    })).optional()?.ok_or_else(|| ControlError::NotFound(input.into()))
}
fn get_input(db: &Connection, id: &str, input: &str) -> Result<InputRecord> {
    decode(
        db.query_row(
            Sql {
                name: "agent_loop_select_loop_inputs_11",
                sqlite: "SELECT record FROM loop_inputs WHERE loop_id=?1 AND id=?2",
                postgres: "SELECT record FROM loop_inputs WHERE loop_id=$1 AND id=$2",
            },
            params![id, input],
            |r| r.get::<_, String>(0),
        )
        .optional()?
        .ok_or_else(|| ControlError::NotFound(input.into()))?,
    )
}
fn save_input(db: &Connection, r: &InputRecord) -> Result<()> {
    let state = serde_json::to_value(r.input.state)?;
    db.execute(
        Sql {
            name: "agent_loop_update_loop_inputs_1",
            sqlite: "UPDATE loop_inputs SET record=?2,state=?3 WHERE id=?1",
            postgres: "UPDATE loop_inputs SET record=$2,state=$3 WHERE id=$1",
        },
        params![r.input.id, json(r)?, state.as_str().unwrap()],
    )?;
    Ok(())
}
