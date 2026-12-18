use crate::store::*;
use crate::{
    FiringState, ResearchOperation, ScheduleFiring, ScheduleSnapshot, ScheduleSpec, ScheduleTarget,
    ScheduleTrigger,
};
use aros_protocol::{DomainKind, Scope};
use aros_storage::{params, Connection, OptionalExtension, Sql, StoreConfig};
use serde_json::Value;
use std::{path::Path, sync::Arc};

#[path = "schedule_calendar.rs"]
mod calendar;
use calendar::Calendar;

const LEASE_MS: u64 = 60_000;

pub trait ScheduleFiringExt {
    fn command_id(&self) -> String;
    fn run_id(&self) -> String;
}

impl ScheduleFiringExt for ScheduleFiring {
    fn command_id(&self) -> String {
        format!("schedule-{}", self.id)
    }
    fn run_id(&self) -> String {
        format!("scheduled-{}", self.id)
    }
}

#[derive(Clone)]
pub struct ScheduleStore {
    store: Store,
}

impl ScheduleStore {
    pub fn open(path: impl AsRef<Path>, owner: Scope) -> Result<Self> {
        Self::open_with_storage(path, owner, sqlite_config())
    }
    pub fn open_with_storage(
        path: impl AsRef<Path>,
        owner: Scope,
        config: StoreConfig,
    ) -> Result<Self> {
        let store = Store::open_with_storage(path, owner, config)?;
        Ok(Self { store })
    }
    pub fn owner(&self) -> &Scope {
        &self.store.owner
    }
    pub fn change_notify(&self) -> Arc<tokio::sync::Notify> {
        self.store.changes.notification.clone()
    }
    pub fn observes_external_changes(&self) -> bool {
        self.store.changes.observes_external_changes()
    }
    pub fn next_wake_at_ms(&self) -> Result<Option<u64>> {
        let db = self.store.connect()?;
        Ok(db.query_row(Sql {
            name: "schedule_next_wake",
            sqlite: "SELECT MIN(due) FROM (SELECT s.next_due_ms AS due FROM schedules s WHERE s.enabled=1 AND s.next_due_ms IS NOT NULL AND NOT EXISTS(SELECT 1 FROM schedule_firings f WHERE f.schedule_id=s.id AND f.state IN ('pending','dispatching')) UNION ALL SELECT CASE WHEN f.state='pending' THEN f.retry_at_ms ELSE f.lease_until_ms END AS due FROM schedule_firings f JOIN schedules s ON s.id=f.schedule_id WHERE s.enabled=1 AND f.state IN ('pending','dispatching'))",
            postgres: "SELECT MIN(due) FROM (SELECT s.next_due_ms AS due FROM schedules s WHERE s.enabled=TRUE AND s.next_due_ms IS NOT NULL AND NOT EXISTS(SELECT 1 FROM schedule_firings f WHERE f.schedule_id=s.id AND f.state IN ('pending','dispatching')) UNION ALL SELECT CASE WHEN f.state='pending' THEN f.retry_at_ms ELSE f.lease_until_ms END AS due FROM schedule_firings f JOIN schedules s ON s.id=f.schedule_id WHERE s.enabled=TRUE AND f.state IN ('pending','dispatching')) pending_wakes",
        }, [], |row| row.get(0))?)
    }
    pub fn validate(&self, spec: &ScheduleSpec) -> Result<()> {
        valid_id(&spec.id)?;
        self.store.scope(&spec.scope)?;
        if spec.title.trim().is_empty() || spec.title.len() > 1024 {
            return Err(ControlError::Invalid("title requires 1..1024 bytes".into()));
        }
        if let Some(id) = &spec.session_id {
            valid_id(id)?;
        }
        match &spec.trigger {
            ScheduleTrigger::Once { at_ms } => timestamp(*at_ms)?,
            ScheduleTrigger::Interval {
                start_at_ms,
                every_ms,
            } => {
                timestamp(*start_at_ms)?;
                if !(1_000..=31_536_000_000).contains(every_ms) {
                    return Err(ControlError::Invalid(
                        "interval must be between 1 second and 365 days".into(),
                    ));
                }
            }
            ScheduleTrigger::Calendar {
                start_at_ms,
                timezone,
                hour,
                minute,
                weekdays,
            } => {
                timestamp(*start_at_ms)?;
                Calendar::new(timezone, *hour, *minute, weekdays)?.first(*start_at_ms)?;
            }
        }
        match &spec.target {
            ScheduleTarget::Run { spec: run } => {
                if run.scope != spec.scope || run.domain.session_id != spec.session_id {
                    return Err(ControlError::Scope);
                }
                if run.domain.kind != DomainKind::Standalone
                    || run.domain.step_id.is_some()
                    || run.domain.loop_id.is_some()
                {
                    return Err(ControlError::Invalid("scheduled Run must be standalone; research commands own Loop/Step admission".into()));
                }
            }
            ScheduleTarget::Research { operation, payload } => {
                let object = payload.as_object().ok_or_else(|| {
                    ControlError::Invalid("research payload must be an object".into())
                })?;
                if object.contains_key("command_id")
                    || object.contains_key("scope")
                    || object.contains_key("session_id")
                    || object.contains_key("workspace_root")
                {
                    return Err(ControlError::Invalid(
                        "command_id, scope, session_id and workspace_root are supplied by the schedule owner"
                            .into(),
                    ));
                }
                match operation {
                    ResearchOperation::Task => {
                        if !object
                            .get("text")
                            .and_then(Value::as_str)
                            .is_some_and(|s| !s.trim().is_empty())
                        {
                            return Err(ControlError::Invalid(
                                "task requires nonblank text".into(),
                            ));
                        }
                        if spec.session_id.is_some() {
                            if object.contains_key("template") {
                                return Err(ControlError::Invalid(
                                    "an existing session task must not supply template".into(),
                                ));
                            }
                        } else if !payload
                            .pointer("/template/model/model")
                            .and_then(Value::as_str)
                            .is_some_and(|s| !s.trim().is_empty())
                        {
                            return Err(ControlError::Invalid(
                                "a new session task requires template.model.model".into(),
                            ));
                        }
                    }
                    ResearchOperation::CreateSession if spec.session_id.is_some() => {
                        return Err(ControlError::Invalid(
                            "create_session has no existing session".into(),
                        ));
                    }
                    ResearchOperation::Message
                    | ResearchOperation::StartLoop
                    | ResearchOperation::Spirit
                        if spec.session_id.is_none() =>
                    {
                        return Err(ControlError::Invalid(
                            "research operation requires session_id".into(),
                        ));
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }
    pub fn put(
        &self,
        spec: ScheduleSpec,
        expected_revision: Option<u64>,
        command_id: &str,
        now: u64,
    ) -> Result<ScheduleSnapshot> {
        self.validate(&spec)?;
        timestamp(now)?;
        let request = json(
            &serde_json::json!({"op":"schedule_put","spec":spec,"expected_revision":expected_revision}),
        )?;
        let mut db = self.store.connect()?;
        let tx = write_transaction(&mut db)?;
        if let Some(saved) = replay(&tx, command_id, &request)? {
            return Ok(saved);
        }
        let prior = find(&tx, &spec.id)?;
        if prior.as_ref().map(|p| p.revision) != expected_revision {
            return Err(ControlError::Conflict("schedule revision changed".into()));
        }
        if prior.as_ref().is_some_and(|p| p.deleted_at_ms.is_some()) {
            return Err(ControlError::Conflict("schedule was deleted".into()));
        }
        if prior
            .as_ref()
            .is_some_and(|p| p.spec.scope != spec.scope || p.spec.session_id != spec.session_id)
        {
            return Err(ControlError::Scope);
        }
        let first = match &spec.trigger {
            ScheduleTrigger::Once { at_ms } => Some(*at_ms),
            ScheduleTrigger::Interval { start_at_ms, .. } => Some(*start_at_ms),
            ScheduleTrigger::Calendar {
                start_at_ms,
                timezone,
                hour,
                minute,
                weekdays,
            } => Calendar::new(timezone, *hour, *minute, weekdays)?.first(*start_at_ms)?,
        };
        // Editing a title/target does not rearm a completed one-shot or replay
        // already consumed intervals. Accepted firings keep their frozen target.
        let next = prior
            .as_ref()
            .filter(|p| p.spec.trigger == spec.trigger)
            .map_or(first, |p| p.next_due_ms);
        let snapshot = ScheduleSnapshot {
            revision: prior.as_ref().map_or(1, |p| p.revision + 1),
            created_at_ms: prior.as_ref().map_or(now, |p| p.created_at_ms),
            updated_at_ms: now,
            next_due_ms: next,
            deleted_at_ms: None,
            spec,
        };
        save(&tx, &snapshot)?;
        remember(&tx, command_id, &request, &snapshot)?;
        tx.commit()?;
        self.store.changes.notification.notify_waiters();
        Ok(snapshot)
    }
    pub fn set_enabled(
        &self,
        id: &str,
        enabled: bool,
        expected_revision: u64,
        command_id: &str,
        now: u64,
    ) -> Result<ScheduleSnapshot> {
        timestamp(now)?;
        let request = json(
            &serde_json::json!({"op":"schedule_enabled","id":id,"enabled":enabled,"expected_revision":expected_revision}),
        )?;
        let mut db = self.store.connect()?;
        let tx = write_transaction(&mut db)?;
        if let Some(saved) = replay(&tx, command_id, &request)? {
            return Ok(saved);
        }
        let mut value = require(&tx, id)?;
        if value.revision != expected_revision {
            return Err(ControlError::Conflict("schedule revision changed".into()));
        }
        if value.deleted_at_ms.is_some() {
            return Err(ControlError::Conflict("schedule was deleted".into()));
        }
        // Pausing retains the occurrence and pending delivery. Resume continues
        // their identities, including a one-shot whose dispatch was interrupted.
        value.spec.enabled = enabled;
        value.revision += 1;
        value.updated_at_ms = now;
        save(&tx, &value)?;
        remember(&tx, command_id, &request, &value)?;
        tx.commit()?;
        self.store.changes.notification.notify_waiters();
        Ok(value)
    }
    pub fn delete(
        &self,
        id: &str,
        expected_revision: u64,
        command_id: &str,
        now: u64,
    ) -> Result<ScheduleSnapshot> {
        timestamp(now)?;
        let request = json(
            &serde_json::json!({"op":"schedule_delete","id":id,"expected_revision":expected_revision}),
        )?;
        let mut db = self.store.connect()?;
        let tx = write_transaction(&mut db)?;
        if let Some(saved) = replay(&tx, command_id, &request)? {
            return Ok(saved);
        }
        let mut value = require(&tx, id)?;
        if value.revision != expected_revision {
            return Err(ControlError::Conflict("schedule revision changed".into()));
        }
        if value.deleted_at_ms.is_none() {
            value.deleted_at_ms = Some(now);
            value.spec.enabled = false;
            value.next_due_ms = None;
            value.updated_at_ms = now;
            value.revision += 1;
            save(&tx, &value)?;
            let pending = {
                let mut q = tx.prepare(Sql {
                    name: "schedule_delete_pending",
                    sqlite: "SELECT snapshot FROM schedule_firings WHERE schedule_id=?1 AND state IN ('pending','dispatching')",
                    postgres: "SELECT snapshot FROM schedule_firings WHERE schedule_id=$1 AND state IN ('pending','dispatching')",
                })?;
                let rows = q
                    .query_map([id], |row| row.get::<_, String>(0))?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                rows
            };
            for raw in pending {
                let mut firing: ScheduleFiring = decode(raw)?;
                firing.error = Some(
                    if firing.state == FiringState::Dispatching {
                        "schedule deleted; an in-flight command may still be accepted"
                    } else {
                        "schedule deleted before dispatch"
                    }
                    .into(),
                );
                firing.state = FiringState::Cancelled;
                // Retain the lease so a response already in flight can still
                // record acceptance. Deleted schedules never reclaim it.
                save_firing(&tx, &firing)?;
            }
        }
        remember(&tx, command_id, &request, &value)?;
        tx.commit()?;
        self.store.changes.notification.notify_waiters();
        Ok(value)
    }

    /// Recheck the lease and cancellation after any remote scope lookup.
    /// This is not atomic with destination acceptance; an in-flight response
    /// remains recordable when deletion happens after this check.
    pub fn authorize_dispatch(&self, id: &str, lease: &str) -> Result<()> {
        let db = self.store.connect()?;
        let firing = require_firing(&db, id)?;
        if firing.state != FiringState::Dispatching || firing.lease_token.as_deref() != Some(lease)
        {
            return Err(ControlError::Conflict(
                "delivery was cancelled or its lease superseded".into(),
            ));
        }
        Ok(())
    }
    pub fn get(&self, id: &str) -> Result<ScheduleSnapshot> {
        let connection = self.store.connect()?;
        require(&connection, id)
    }
    pub fn list(
        &self,
        project_id: Option<&str>,
        session_id: Option<&str>,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<ScheduleSnapshot>> {
        page_limit(limit)?;
        let db = self.store.connect()?;
        let mut q=db.prepare(Sql {name:"schedule_select_schedules_1",sqlite:"SELECT snapshot FROM schedules WHERE id>?1 AND json_extract(snapshot,'$.deleted_at_ms') IS NULL AND (?2 IS NULL OR json_extract(snapshot,'$.spec.scope.project_id')=?2) AND (?3 IS NULL OR json_extract(snapshot,'$.spec.session_id')=?3) ORDER BY id LIMIT ?4",postgres:"SELECT snapshot FROM schedules WHERE id>$1 AND (snapshot::jsonb ->> 'deleted_at_ms') IS NULL AND ($2::text IS NULL OR (snapshot::jsonb #>> '{spec,scope,project_id}')=$2) AND ($3::text IS NULL OR (snapshot::jsonb #>> '{spec,session_id}')=$3) ORDER BY id LIMIT $4"})?;
        let rows = q.query_map(
            params![after.unwrap_or(""), project_id, session_id, limit as i64],
            |r| r.get::<_, String>(0),
        )?;
        rows.map(|r| decode(r?)).collect()
    }
    pub fn history(
        &self,
        id: &str,
        before_seq: Option<u64>,
        limit: usize,
    ) -> Result<Vec<ScheduleFiring>> {
        page_limit(limit)?;
        let db = self.store.connect()?;
        require(&db, id)?;
        let mut q=db.prepare(Sql {name:"schedule_select_schedule_firings_1",sqlite:"SELECT snapshot FROM schedule_firings WHERE schedule_id=?1 AND seq<?2 ORDER BY seq DESC LIMIT ?3",postgres:"SELECT snapshot FROM schedule_firings WHERE schedule_id=$1 AND seq<$2 ORDER BY seq DESC LIMIT $3"})?;
        let rows = q.query_map(
            params![id, before_seq.unwrap_or(i64::MAX as u64), limit as i64],
            |r| r.get::<_, String>(0),
        )?;
        rows.map(|r| decode(r?)).collect()
    }
    /// Reserve at most one coalesced occurrence per due schedule, then lease
    /// deliveries. An expired lease retries the exact target/command identity.
    pub fn claim_due(&self, now: u64, limit: usize) -> Result<Vec<ScheduleFiring>> {
        timestamp(now)?;
        page_limit(limit)?;
        let lease_end = now
            .checked_add(LEASE_MS)
            .filter(|n| *n <= i64::MAX as u64)
            .ok_or_else(|| ControlError::Invalid("lease timestamp overflows".into()))?;
        let mut db = self.store.connect()?;
        let tx = write_transaction(&mut db)?;
        let due = {
            let mut q=tx.prepare(Sql {name:"schedule_select_schedules_2",sqlite:"SELECT s.snapshot FROM schedules s WHERE enabled=1 AND next_due_ms<=?1 AND NOT EXISTS(SELECT 1 FROM schedule_firings f WHERE f.schedule_id=s.id AND f.state IN ('pending','dispatching')) ORDER BY next_due_ms,id LIMIT ?2",postgres:"SELECT s.snapshot FROM schedules s WHERE enabled=TRUE AND next_due_ms<=$1 AND NOT EXISTS(SELECT 1 FROM schedule_firings f WHERE f.schedule_id=s.id AND f.state IN ('pending','dispatching')) ORDER BY next_due_ms,id LIMIT $2"})?;
            let rows = q
                .query_map(params![now, limit as i64], |r| r.get::<_, String>(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            rows
        };
        for raw in due {
            let mut value: ScheduleSnapshot = decode(raw)?;
            if value.next_due_ms.is_none_or(|due| due > now) { continue; }
            let due = value.next_due_ms.unwrap();
            let (missed, next) = advance_due(&value.spec.trigger, due, now)?;
            let id = identity(&(&value.spec.id, value.revision, due))?;
            let mut firing = ScheduleFiring {
                seq: 0,
                id: id.clone(),
                schedule_id: value.spec.id.clone(),
                revision: value.revision,
                scope: value.spec.scope.clone(),
                session_id: value.spec.session_id.clone(),
                scheduled_at_ms: due,
                missed_intervals: missed,
                target: value.spec.target.clone(),
                state: FiringState::Pending,
                attempts: 0,
                retry_at_ms: now,
                lease_token: None,
                lease_until_ms: None,
                receipt: None,
                error: None,
            };
            firing.seq = tx.query_row(Sql {name:"schedule_insert_schedule_firings_1",sqlite:"INSERT INTO schedule_firings(id,schedule_id,snapshot,state,retry_at_ms) VALUES(?1,?2,'','pending',?3) RETURNING seq",postgres:"INSERT INTO schedule_firings(id,schedule_id,snapshot,state,retry_at_ms) VALUES($1,$2,'','pending',$3) RETURNING seq"},params![id,value.spec.id,now],|row|row.get(0))?;
            save_firing(&tx, &firing)?;
            value.next_due_ms = next;
            value.updated_at_ms = now;
            save(&tx, &value)?;
        }
        // An already admitted delivery retains its frozen target/command and
        // lease. Renewal resumes it; expired periods create no new firings.
        let pending = {
            let mut q=tx.prepare(Sql {name:"schedule_select_schedule_firings_2",sqlite:"SELECT f.snapshot FROM schedule_firings f JOIN schedules s ON s.id=f.schedule_id WHERE s.enabled=1 AND ((f.state='pending' AND f.retry_at_ms<=?1) OR (f.state='dispatching' AND f.lease_until_ms<=?1)) ORDER BY f.seq LIMIT ?2",postgres:"SELECT f.snapshot FROM schedule_firings f JOIN schedules s ON s.id=f.schedule_id WHERE s.enabled=TRUE AND ((f.state='pending' AND f.retry_at_ms<=$1) OR (f.state='dispatching' AND f.lease_until_ms<=$1)) ORDER BY f.seq LIMIT $2"})?;
            let rows = q
                .query_map(params![now, limit as i64], |r| r.get::<_, String>(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            rows
        };
        let mut result = Vec::new();
        for raw in pending {
            let mut f: ScheduleFiring = decode(raw)?;
            f.state = FiringState::Dispatching;
            f.attempts = f.attempts.saturating_add(1);
            f.lease_token = Some(uuid::Uuid::new_v4().to_string());
            f.lease_until_ms = Some(lease_end);
            save_firing(&tx, &f)?;
            result.push(f);
        }
        tx.commit()?;
        Ok(result)
    }
    pub fn delivered(&self, id: &str, lease: &str, receipt: Value) -> Result<ScheduleFiring> {
        self.finish(id, lease, Some(receipt), None, None)
    }
    pub fn rejected(&self, id: &str, lease: &str, error: &str) -> Result<ScheduleFiring> {
        self.finish(id, lease, None, Some(error), None)
    }
    pub fn retry(&self, id: &str, lease: &str, error: &str, now: u64) -> Result<ScheduleFiring> {
        timestamp(now)?;
        self.finish(id, lease, None, Some(error), Some(now))
    }
    fn finish(
        &self,
        id: &str,
        lease: &str,
        receipt: Option<Value>,
        error: Option<&str>,
        retry: Option<u64>,
    ) -> Result<ScheduleFiring> {
        let mut db = self.store.connect()?;
        let tx = write_transaction(&mut db)?;
        let mut f = require_firing(&tx, id)?;
        if f.lease_token.as_deref() != Some(lease)
            || !matches!(f.state, FiringState::Dispatching | FiringState::Cancelled)
        {
            return Err(ControlError::Conflict(
                "delivery lease was superseded".into(),
            ));
        }
        f.state = if receipt.is_some() {
            FiringState::Delivered
        } else if f.state == FiringState::Cancelled {
            FiringState::Cancelled
        } else if retry.is_some() {
            FiringState::Pending
        } else {
            FiringState::Failed
        };
        f.receipt = receipt;
        f.error = error.map(|e| e.chars().take(2048).collect());
        f.lease_until_ms = None;
        f.lease_token = None;
        if let Some(now) = retry {
            f.retry_at_ms = now
                .saturating_add((1_000u64 << f.attempts.min(6)).min(60_000))
                .min(i64::MAX as u64);
        }
        save_firing(&tx, &f)?;
        tx.commit()?;
        self.store.changes.notification.notify_waiters();
        Ok(f)
    }
}

fn advance_due(trigger: &ScheduleTrigger, due: u64, now: u64) -> Result<(u64, Option<u64>)> {
    match trigger {
        ScheduleTrigger::Once { .. } => Ok((0, None)),
        ScheduleTrigger::Interval { every_ms, .. } => {
            let missed = (now - due) / every_ms;
            let next = due.checked_add((missed + 1).checked_mul(*every_ms)
                .ok_or_else(|| ControlError::Invalid("interval overflows".into()))?)
                .filter(|next| *next <= i64::MAX as u64);
            Ok((missed, next))
        }
        ScheduleTrigger::Calendar { timezone, hour, minute, weekdays, .. } => {
            Calendar::new(timezone, *hour, *minute, weekdays)?.coalesce(due, now)
        }
    }
}

fn require_firing(db: &Connection, id: &str) -> Result<ScheduleFiring> {
    let raw = db
        .query_row(
            Sql {
                name: "schedule_select_schedule_firings_3",
                sqlite: "SELECT snapshot FROM schedule_firings WHERE id=?1",
                postgres: "SELECT snapshot FROM schedule_firings WHERE id=$1",
            },
            [id],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .ok_or_else(|| ControlError::NotFound(id.into()))?;
    decode(raw)
}

fn find(db: &Connection, id: &str) -> Result<Option<ScheduleSnapshot>> {
    db.query_row(
        Sql {
            name: "schedule_select_schedules_3",
            sqlite: "SELECT snapshot FROM schedules WHERE id=?1",
            postgres: "SELECT snapshot FROM schedules WHERE id=$1",
        },
        [id],
        |r| r.get::<_, String>(0),
    )
    .optional()?
    .map(decode)
    .transpose()
}
fn require(db: &Connection, id: &str) -> Result<ScheduleSnapshot> {
    find(db, id)?.ok_or_else(|| ControlError::NotFound(id.into()))
}
fn save(db: &Connection, v: &ScheduleSnapshot) -> Result<()> {
    db.execute(Sql {name:"schedule_insert_schedules_1",sqlite:"INSERT INTO schedules VALUES(?1,?2,?3,?4) ON CONFLICT(id) DO UPDATE SET snapshot=excluded.snapshot,next_due_ms=excluded.next_due_ms,enabled=excluded.enabled",postgres:"INSERT INTO schedules VALUES($1,$2,$3,$4) ON CONFLICT(id) DO UPDATE SET snapshot=excluded.snapshot,next_due_ms=excluded.next_due_ms,enabled=excluded.enabled"},params![v.spec.id,json(v)?,v.next_due_ms,v.spec.enabled])?;
    Ok(())
}
fn save_firing(db: &Connection, f: &ScheduleFiring) -> Result<()> {
    let state = match f.state {
        FiringState::Pending => "pending",
        FiringState::Dispatching => "dispatching",
        FiringState::Delivered => "delivered",
        FiringState::Failed => "failed",
        FiringState::Cancelled => "cancelled",
    };
    db.execute(Sql {name:"schedule_update_schedule_firings_1",sqlite:"UPDATE schedule_firings SET snapshot=?2,state=?3,retry_at_ms=?4,lease_until_ms=?5 WHERE id=?1",postgres:"UPDATE schedule_firings SET snapshot=$2,state=$3,retry_at_ms=$4,lease_until_ms=$5 WHERE id=$1"},params![f.id,json(f)?,state,f.retry_at_ms,f.lease_until_ms])?;
    Ok(())
}
