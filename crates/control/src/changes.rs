use crate::store::{ControlError, Result};
use aros_storage::{BackendConfig, StoreConfig};
use rusqlite::{Connection, OpenFlags};
use std::{
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::{atomic::{AtomicBool, Ordering}, Arc, Condvar, Mutex, OnceLock, Weak},
    time::{Duration, Instant},
};
use tokio::sync::Notify;

const INTERVAL: Duration = Duration::from_millis(100);
const WORKERS: usize = 2;

pub(crate) struct Changes {
    pub notification: Arc<Notify>,
    path: Option<PathBuf>,
    reader: Mutex<Option<Reader>>,
    checking: AtomicBool,
}

struct Reader {
    connection: Connection,
    version: Option<i64>,
}

impl Changes {
    fn new(path: Option<PathBuf>) -> Self {
        Self { notification: Arc::new(Notify::new()), path, reader: Mutex::new(None), checking: AtomicBool::new(false) }
    }

    pub fn observes_external_changes(&self) -> bool { self.path.is_some() }

    fn check(&self) {
        let result = (|| -> rusqlite::Result<bool> {
            let mut reader = self.reader.lock().unwrap();
            if reader.is_none() {
                let connection = Connection::open_with_flags(
                    self.path.as_ref().expect("only SQLite is registered"),
                    OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                )?;
                connection.busy_timeout(Duration::ZERO)?;
                *reader = Some(Reader { connection, version: None });
            }
            let reader = reader.as_mut().unwrap();
            let version = reader.connection.query_row("PRAGMA data_version", [], |row| row.get::<_, i64>(0))?;
            let changed = reader.version != Some(version);
            reader.version = Some(version);
            Ok(changed)
        })();
        if !matches!(result, Ok(false)) { self.notification.notify_waiters(); }
    }
}

struct Queued {
    path: PathBuf,
    source: Weak<Changes>,
    due: Instant,
}

#[derive(Default)]
struct State {
    sources: HashMap<PathBuf, Weak<Changes>>,
    queue: VecDeque<Queued>,
    workers: usize,
}

#[derive(Default)]
struct Observer {
    state: Mutex<State>,
    ready: Condvar,
}

static OBSERVER: OnceLock<Arc<Observer>> = OnceLock::new();

pub(crate) fn open(path: &Path, config: &StoreConfig) -> Result<Arc<Changes>> {
    if !matches!(config.backend, BackendConfig::Sqlite) {
        return Ok(Arc::new(Changes::new(None)));
    }
    let path = path.canonicalize()?;
    let observer = OBSERVER.get_or_init(|| Arc::new(Observer::default()));
    let mut state = observer.state.lock().unwrap();
    if let Some(source) = state.sources.get(&path).and_then(Weak::upgrade) { return Ok(source); }
    while state.workers < WORKERS {
        let worker = observer.clone();
        std::thread::Builder::new().name("aros-control-changes".into())
            .spawn(move || worker.run()).map_err(ControlError::Io)?;
        state.workers += 1;
    }
    let source = Arc::new(Changes::new(Some(path.clone())));
    let weak = Arc::downgrade(&source);
    state.sources.insert(path.clone(), weak.clone());
    state.queue.push_back(Queued { path, source: weak, due: Instant::now() });
    observer.ready.notify_all();
    Ok(source)
}

impl Observer {
    fn run(&self) {
        loop {
            let source = {
                let mut state = self.state.lock().unwrap();
                loop {
                    let Some(entry) = state.queue.front() else {
                        state = self.ready.wait(state).unwrap();
                        continue;
                    };
                    let Some(source) = entry.source.upgrade() else {
                        let removed = state.queue.pop_front().unwrap();
                        if state.sources.get(&removed.path).is_some_and(|source| source.strong_count() == 0) {
                            state.sources.remove(&removed.path);
                        }
                        continue;
                    };
                    let now = Instant::now();
                    if entry.due > now {
                        let remaining = entry.due - now;
                        drop(source);
                        state = self.ready.wait_timeout(state, remaining).unwrap().0;
                        continue;
                    }
                    let mut entry = state.queue.pop_front().unwrap();
                    entry.due = now + INTERVAL;
                    state.queue.push_back(entry);
                    if source.checking.swap(true, Ordering::AcqRel) { continue; }
                    break source;
                }
            };
            source.check();
            source.checking.store(false, Ordering::Release);
        }
    }
}
