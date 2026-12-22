//! A returned response can outlive its model slot while storage retries.
//! Wait for those writes only. Calls still at the provider may run in parallel.
use super::{group_configuration, Harness, Result};
use crate::store::queries::RUN_BUDGET;
use aros_storage::{Connection, OptionalExtension};
use std::{future::Future, sync::Mutex};
use tokio::sync::{watch, Notify};

#[derive(Clone)]
pub(crate) enum Owner {
    Run(String),
    Group(String),
}

impl Owner {
    fn group(&self, db: &Connection) -> Result<Option<String>> {
        match self {
            Self::Group(id) => Ok(Some(id.clone())),
            Self::Run(id) => Ok(db.query_row(RUN_BUDGET, [id], |r| r.get(0)).optional()?),
        }
    }
}

#[derive(Default)]
pub(crate) struct Settlements {
    pending: Mutex<Vec<(Owner, watch::Receiver<()>)>>,
    pub(super) limit_removed: Notify,
}

impl Settlements {
    fn active(&self) -> std::sync::MutexGuard<'_, Vec<(Owner, watch::Receiver<()>)>> {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        pending.retain(|(_, done)| done.has_changed().is_ok());
        pending
    }

    // Dropping the sender releases all waiters, including on errors and cancellation.
    pub(crate) fn begin(&self, owner: Owner) -> watch::Sender<()> {
        let (sender, done) = watch::channel(());
        self.active().push((owner, done));
        sender
    }
}

impl Harness {
    pub(crate) async fn acquire_model<T, F: Future<Output = Result<T>>>(
        &self,
        owner: Owner,
        acquire: impl Fn() -> F,
    ) -> Result<T> {
        loop {
            let permit = acquire().await?;
            // Snapshot after acquiring the slot. Its previous holder registers
            // before releasing it. No database lock is held across the wait.
            let pending = self.inner.settlements.active().clone();
            if pending.is_empty() {
                return Ok(permit);
            }
            let limit_removed = self.inner.settlements.limit_removed.notified();
            let current = owner.clone();
            let wait = self
                .blocking(move |h| {
                    let db = h.inner.store.reader()?;
                    // A Run can join a group and a group can gain a limit in flight.
                    let Some(group) = current.group(&db)? else {
                        return Ok(None);
                    };
                    if group_configuration(&db, &group)?.max_total_tokens.is_none() {
                        return Ok(None);
                    }
                    for (other, done) in pending {
                        if other.group(&db)?.as_ref() == Some(&group) && done.has_changed().is_ok()
                        {
                            return Ok(Some(done));
                        }
                    }
                    Ok(None)
                })
                .await?;
            let Some(mut done) = wait else {
                return Ok(permit);
            };
            drop(permit);
            tokio::select! {
                _ = done.changed() => {}
                _ = limit_removed => {}
            }
        }
    }
}
