//! Host discovery and model boundaries share one job-output observer. Only
//! native IO is background work; the existing inbox transaction publishes it.
use crate::{scheduling::Scheduler, Harness, HarnessError, Result};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, Weak,
    },
};
use tokio::sync::Notify;

pub(crate) struct Observations {
    slots: Mutex<HashMap<String, Weak<Slot>>>,
    admission: Scheduler,
    finished: Arc<Notify>,
}

impl Default for Observations {
    fn default() -> Self {
        Self {
            slots: Mutex::default(),
            admission: Scheduler::with_options(crate::HarnessOptions {
                concurrent_models: 16,
                concurrent_models_per_user: 2,
                ..Default::default()
            }),
            finished: Arc::new(Notify::new()),
        }
    }
}

pub(crate) struct Slot {
    pub lock: Mutex<()>,
    finished: Arc<Notify>,
}
impl Drop for Slot {
    fn drop(&mut self) {
        self.finished.notify_waiters();
    }
}

impl Observations {
    pub fn slot(&self, id: &str) -> Result<Arc<Slot>> {
        let mut slots = self.slots.lock().map_err(|_| HarnessError::LockPoisoned)?;
        slots.retain(|_, slot| slot.strong_count() != 0);
        if let Some(slot) = slots.get(id).and_then(Weak::upgrade) {
            return Ok(slot);
        }
        let slot = Arc::new(Slot {
            lock: Mutex::new(()),
            finished: self.finished.clone(),
        });
        slots.insert(id.into(), Arc::downgrade(&slot));
        Ok(slot)
    }

    fn scheduled(&self, id: &str, closing: &AtomicBool) -> Result<Option<Arc<Slot>>> {
        let mut slots = self.slots.lock().map_err(|_| HarnessError::LockPoisoned)?;
        // Pair admission with join's slot read, so shutdown cannot miss a
        // request which passed an earlier, unlocked closing observation.
        if closing.load(Ordering::Acquire) {
            return Ok(None);
        }
        slots.retain(|_, slot| slot.strong_count() != 0);
        if slots.get(id).is_some_and(|slot| slot.strong_count() != 0) {
            return Ok(None);
        }
        let slot = Arc::new(Slot {
            lock: Mutex::new(()),
            finished: self.finished.clone(),
        });
        slots.insert(id.into(), Arc::downgrade(&slot));
        Ok(Some(slot))
    }
}

impl Harness {
    pub fn recovered_execution_run_ids(&self) -> Result<Vec<String>> {
        let db = self.inner.store.reader()?;
        let mut query = db.prepare(crate::store::queries::RECOVERED_EXECUTION_RUN_IDS)?;
        Ok(query.query_map([], |row| row.get(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// Attach only the executions already admitted by a retained Run. This does
    /// not dispatch tools or keep Host startup waiting for a long calculation.
    pub fn observe_recovered_executions(&self, id: &str) -> Result<()> {
        let key = format!("recovered-run:{id}");
        let Some(slot) = self.inner.job_observations.scheduled(&key, &self.inner.shutting_down)? else {
            return Ok(());
        };
        let runtime = tokio::runtime::Handle::try_current().map_err(|error| {
            HarnessError::Configuration(format!("execution observation needs an async runtime: {error}"))
        })?;
        let owner = self.clone();
        let id = id.to_owned();
        runtime.spawn(async move {
            let _claim = slot;
            if let Err(error) = owner.collect_recovered_executions(&id).await {
                tracing::error!(run_id=%id, %error, "Recovered execution observation failed");
            }
        });
        Ok(())
    }

    /// Observe a job from an async runtime's blocking worker. Local receipts
    /// stay immediate; remote output is coalesced with Host/model observations.
    pub fn observe_job(&self, id: &str) -> Result<()> {
        let receipt = self
            .inner
            .executor
            .receipt_observed(id)
            .map_err(|error| HarnessError::Execution(error.to_string()))?;
        let Some(receipt) = receipt.filter(|receipt| receipt.status.is_terminal()) else {
            return Ok(());
        };
        let backend = receipt.backend_id.unwrap_or_else(|| "local".into());
        if backend == "local" {
            return self.refresh_job(id);
        }
        let runtime = tokio::runtime::Handle::try_current().map_err(|error| {
            HarnessError::Configuration(format!("job observation needs an async runtime: {error}"))
        })?;
        let Some(slot) = self
            .inner
            .job_observations
            .scheduled(id, &self.inner.shutting_down)?
        else {
            return Ok(());
        };
        let owner = Arc::downgrade(&self.inner);
        let observations = self.inner.job_observations.clone();
        let executor = self.inner.executor.clone();
        let id = id.to_owned();
        runtime.spawn(async move {
            let work_id = id.clone();
            let result: Result<()> = async {
                let _permit = observations.admission.acquire(&backend, aros_protocol::DomainKind::Standalone).await?;
                tokio::task::spawn_blocking(move || {
                    let _claim = slot.lock.lock().map_err(|_| HarnessError::LockPoisoned)?;
                    let Some(inner) = owner.upgrade() else {
                        return Ok(());
                    };
                    // Queued observation is rebuildable work. Shutdown drains
                    // only IO already begun, not every terminal job in history.
                    if inner.shutting_down.load(Ordering::Acquire) {
                        return Ok(());
                    }
                    let prepared = Harness { inner }.prepare_job_result(&work_id)?;
                    let Some(mut result) = prepared else {
                        return Ok(());
                    };
                    // No Harness/Store owner is held across a remote read. If a
                    // caller drops its Harness, a new owner can collect this
                    // same terminal receipt later without redispatching work.
                    Self::read_job_output(&executor, &mut result);
                    if let Some(inner) = owner.upgrade() {
                        Harness { inner }.publish_job_result(result)?;
                    }
                    Ok(())
                })
                .await
                .map_err(|error| HarnessError::Execution(format!("job output worker: {error}")))?
            }
            .await;
            if let Err(error) = result {
                tracing::error!(execution_id=%id, %error, "Job output observation failed");
            }
        });
        Ok(())
    }

    /// Drain only observations already admitted or queued by this owner.
    pub async fn join_job_observations(&self) {
        loop {
            let finished = self.inner.job_observations.finished.notified();
            tokio::pin!(finished);
            finished.as_mut().enable();
            let active = self
                .inner
                .job_observations
                .slots
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .values()
                .any(|slot| slot.strong_count() != 0);
            if !active {
                return;
            }
            finished.await;
        }
    }
}

#[cfg(test)]
mod tests;
