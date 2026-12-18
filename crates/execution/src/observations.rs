//! Background native observations for receipts and shared resource leases.
//! Existing owner locks and ledgers stay authoritative; this queue coalesces IO.
use crate::{BackendConfig, LocalExecutor, Result};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex, OnceLock},
    thread,
};

// Bound control connections, not research concurrency. One unavailable backend
// leaves workers available for other hosts; workspace/user aliases share this
// connection key so one server cannot occupy the entire observer pool.
const WORKERS: usize = 8;
const PER_BACKEND: usize = 2;

struct Observation {
    work: Work,
    key: Key,
    backend: String,
}

enum Work {
    Receipt { executor: LocalExecutor, id: String },
    Cancel { executor: LocalExecutor, id: String },
    Control { executor: LocalExecutor, id: String, sequence: u64 },
    Resource { pool: PathBuf, id: String },
}

#[derive(Clone, Hash, PartialEq, Eq)]
enum Key {
    Receipt(PathBuf),
    Resource(PathBuf, String),
}

#[derive(Default)]
struct Queue {
    waiting: VecDeque<Observation>,
    pending: HashSet<Key>,
    followup: HashMap<Key, Observation>,
    active: HashMap<String, usize>,
    workers: usize,
}

#[derive(Default)]
struct Observers {
    queue: Mutex<Queue>,
    changed: Condvar,
}

pub(crate) fn refresh(executor: &LocalExecutor, id: &str) -> Result<()> {
    receipt(executor, id, false)
}

pub(crate) fn cancel(executor: &LocalExecutor, id: &str) -> Result<()> {
    receipt(executor, id, true)
}

pub(crate) fn control(executor: &LocalExecutor, id: &str, sequence: u64) -> Result<()> {
    let path = executor.execution_dir(id)?;
    let Some(backend) = backend_key(&executor.stored_backend(&path)?)? else { return Ok(()); };
    enqueue(Observation {
        work: Work::Control { executor: executor.clone(), id: id.into(), sequence },
        key: Key::Receipt(path),
        backend,
    })
}

fn receipt(executor: &LocalExecutor, id: &str, cancel: bool) -> Result<()> {
    let path = executor.execution_dir(id)?;
    let Some(backend) = backend_key(&executor.stored_backend(&path)?)? else {
        return Ok(());
    };
    enqueue(Observation {
        work: if cancel {
            Work::Cancel { executor: executor.clone(), id: id.into() }
        } else {
            Work::Receipt { executor: executor.clone(), id: id.into() }
        },
        key: Key::Receipt(path),
        backend,
    })
}

pub(crate) fn refresh_resource(pool: &Path, id: &str, backend: &BackendConfig) -> Result<()> {
    let Some(backend) = backend_key(backend)? else {
        return Ok(());
    };
    enqueue(Observation {
        work: Work::Resource {
            pool: pool.into(),
            id: id.into(),
        },
        key: Key::Resource(pool.into(), id.into()),
        backend,
    })
}

fn backend_key(backend: &BackendConfig) -> Result<Option<String>> {
    Ok(Some(match backend {
        BackendConfig::Local { .. } => return Ok(None),
        BackendConfig::Ssh {
            program,
            target,
            options,
            managed,
            ..
        } => serde_json::to_string(&("ssh", program, target, options, managed.as_ref().map(|value| (&value.transport, &value.username, value.port))))?,
        BackendConfig::Container {
            engine, endpoint, ..
        } => serde_json::to_string(&("container", engine, endpoint))?,
    }))
}

fn enqueue(item: Observation) -> Result<()> {
    static POOL: OnceLock<Arc<Observers>> = OnceLock::new();
    let observers = POOL.get_or_init(|| Arc::new(Observers::default()));
    let mut queue = observers.queue.lock().unwrap();
    if !queue.pending.insert(item.key.clone()) {
        if matches!(&item.work, Work::Cancel { .. } | Work::Control { .. }) {
            // A status request may already have crossed its native boundary.
            // Deliver this durable cancellation after it completes; ordinary
            // refreshes stay coalesced and never replace a queued cancellation.
            queue.followup.insert(item.key.clone(), item);
        }
        return Ok(());
    }
    if queue.workers < WORKERS {
        let pool = observers.clone();
        // Start at most one new worker per newly requested observation. Thread
        // allocation failures remain visible to the caller; intent is not lost.
        if let Err(error) = thread::Builder::new()
            .name("execution-observer".into())
            .spawn(move || observe(pool))
        {
            queue.pending.remove(&item.key);
            return Err(error.into());
        }
        queue.workers += 1;
    }
    if matches!(&item.work, Work::Cancel { .. } | Work::Control { .. }) {
        queue.waiting.push_front(item);
    } else {
        queue.waiting.push_back(item);
    }
    observers.changed.notify_all();
    Ok(())
}

fn observe(observers: Arc<Observers>) {
    loop {
        let item = {
            let mut queue = observers.queue.lock().unwrap();
            loop {
                let ready = queue.waiting.iter().position(|item| {
                    queue.active.get(&item.backend).copied().unwrap_or(0) < PER_BACKEND
                });
                if let Some(index) = ready {
                    let item = queue.waiting.remove(index).unwrap();
                    *queue.active.entry(item.backend.clone()).or_default() += 1;
                    break item;
                }
                queue = observers.changed.wait(queue).unwrap();
            }
        };
        match item.work {
            Work::Receipt { executor, id } => {
                let _ = executor.receipt(&id);
            }
            Work::Control { executor, id, sequence } => {
                let _ = executor.deliver_control(&id, sequence);
            }
            Work::Cancel { executor, id } => {
                // Intent already exists. Unlike an ordinary snapshot refresh,
                // delivery must wait for an external holder of the owner lock.
                // Its backend still occupies only its fair control-IO share.
                let _ = executor.cancel(&id);
            }
            Work::Resource { pool, id } => {
                let _ = crate::resources::LocalResourcePool::observe_lease(&pool, &id);
            }
        }
        let mut queue = observers.queue.lock().unwrap();
        if let Some(next) = queue.followup.remove(&item.key) {
            // A user cancellation takes the next available control slot,
            // ahead of periodic status refreshes, retaining backend fairness.
            queue.waiting.push_front(next);
        } else {
            queue.pending.remove(&item.key);
        }
        if let Some(count) = queue.active.get_mut(&item.backend) {
            *count -= 1;
            if *count == 0 {
                queue.active.remove(&item.backend);
            }
        }
        observers.changed.notify_all();
    }
}
