//! Shared admission for native work on one host. This owns queue/lease state,
//! never execution outcomes; receipts and native backends retain that authority.
pub(crate) mod binding;
mod account;
mod config;
pub(crate) mod native;
mod scheduler;
#[cfg(test)]
mod tests;
use crate::{process::open_lock, storage, BackendConfig, ExecutionError, Result};
use aros_protocol::{
    ExecutionReceipt, ExecutionRequest, ExecutionResourceBinding, ExecutionResources,
};
use config::Settings;
pub use config::{LocalGpuCapacity, LocalResourceCapacity, LocalResourcePoolConfig, UserEnvironmentResources};
use fs2::FileExt;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

fn invalid(message: impl Into<String>) -> ExecutionError {
    io::Error::new(io::ErrorKind::InvalidInput, message.into()).into()
}
fn sql(error: rusqlite::Error) -> ExecutionError {
    io::Error::other(format!("resource pool: {error}")).into()
}
fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}

#[derive(Debug)]
pub struct LocalResourcePool {
    root: PathBuf,
    settings: Settings,
    _configuration: fs::File,
    db: Mutex<Connection>,
    signal: (Mutex<u64>, Condvar),
    reconciled: Mutex<Option<Instant>>,
    #[cfg(target_os = "linux")]
    account_samples: Mutex<HashMap<String, account::CpuSample>>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct LocalResourceUsage {
    pub processes: u32,
    pub cpu_millis: u64,
    pub memory_bytes: u64,
    pub gpus: Vec<LocalGpuCapacity>,
}

#[derive(Clone, Debug, Serialize)]
pub struct LocalResourceSnapshot {
    pub pool_id: String,
    pub capacity: LocalResourceCapacity,
    pub defaults: ExecutionResources,
    pub used: LocalResourceUsage,
    pub queued: u64,
    /// Lost supervisor/native control uncertainty still consumes capacity.
    pub uncertain: u64,
    pub enforcement: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Need {
    #[serde(default)]
    accounting_version: u8,
    cpu_millis: u64,
    memory_bytes: u64,
    gpu_count: u32,
    gpu_memory_bytes: Option<u64>,
}

impl Need {
    fn for_request(settings: &Settings, request: &ExecutionRequest) -> Result<Self> {
        fn reservation(requested: Option<u64>, limit: Option<u64>, default: u64) -> u64 {
            requested.or(limit).unwrap_or(default)
        }
        let explicit = request.resources.clone().unwrap_or_default();
        let shared = settings.user_environment.is_some() && request.resources.is_none();
        let cpu_limit = request.limits.cpu_cores.map(|v| (v * 1000.0).ceil() as u64);
        let need = Self {
            accounting_version: 1,
            cpu_millis: if shared { 0 } else {
                reservation(explicit.cpu_millis, cpu_limit, settings.default_cpu_millis)
            },
            memory_bytes: if shared { 0 } else {
                reservation(explicit.memory_bytes, request.limits.memory_bytes, settings.default_memory_bytes)
            },
            gpu_count: explicit.gpu_count.unwrap_or(0),
            gpu_memory_bytes: explicit.gpu_memory_bytes,
        };
        if explicit.cpu_millis == Some(0)
            || explicit.memory_bytes == Some(0)
            || (!shared && (need.cpu_millis == 0 || need.memory_bytes == 0))
            || need.gpu_memory_bytes == Some(0)
            || (need.gpu_count == 0 && need.gpu_memory_bytes.is_some())
            || settings.user_environment.as_ref().is_some_and(|user| {
                cpu_limit.is_some_and(|limit| limit > user.cpu_millis)
                    || request.limits.memory_bytes.is_some_and(|limit| limit > user.memory_bytes)
            })
            || scheduler::allocate(settings, &need, &[], "").is_none()
        {
            return Err(invalid("resource request is invalid or exceeds the configured pool capacity"));
        }
        Ok(need)
    }
}
struct GrantPlan {
    revision: i64,
    binding: ExecutionResourceBinding,
}

struct Record {
    seq: i64,
    id: String,
    user_id: String,
    directory: PathBuf,
    backend: BackendConfig,
    need: Need,
    created_ms: i64,
    ready: bool,
    allocation: Option<ExecutionResourceBinding>,
    uncertain: bool,
}
const COLUMNS: &str = "seq,id,user_id,directory,backend,need,created_ms,ready,allocation,uncertain";
fn rows(db: &Connection) -> Result<Vec<Record>> {
    selected_rows(db, false)
}

fn selected_rows(db: &Connection, legacy: bool) -> Result<Vec<Record>> {
    let filter = if legacy { "WHERE coalesce(json_extract(need,'$.accounting_version'),0)=0" } else { "" };
    let mut query = db
        .prepare(&format!("SELECT {COLUMNS} FROM leases {filter} ORDER BY seq"))
        .map_err(sql)?;
    let raw = query
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, i64>(6)?,
                r.get::<_, bool>(7)?,
                r.get::<_, Option<String>>(8)?,
                r.get::<_, bool>(9)?,
            ))
        })
        .map_err(sql)?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(sql)?;
    raw.into_iter()
        .map(
            |(
                seq,
                id,
                user_id,
                directory,
                backend,
                need,
                created_ms,
                ready,
                allocation,
                uncertain,
            )| {
                Ok(Record {
                    seq,
                    id,
                    user_id,
                    directory: directory.into(),
                    backend: serde_json::from_str(&backend)?,
                    need: serde_json::from_str(&need)?,
                    created_ms,
                    ready,
                    allocation: allocation.map(|v| serde_json::from_str(&v)).transpose()?,
                    uncertain,
                })
            },
        )
        .collect()
}

impl LocalResourcePool {
    pub fn open(
        default_state_root: impl AsRef<Path>,
        config: LocalResourcePoolConfig,
    ) -> Result<Self> {
        if config.state_root.as_ref().is_some_and(|p| !p.is_absolute()) {
            return Err(invalid("resource state_root must be absolute"));
        }
        let root = config
            .state_root
            .as_deref()
            .unwrap_or(default_state_root.as_ref());
        let (root, mut db) = open_database(root)?;
        let configuration = open_lock(&root.join("configuration.lock"))?;
        let exclusive = match FileExt::try_lock_exclusive(&configuration) {
            Ok(()) => true,
            Err(error) if crate::platform::lock_is_contended(&error) => {
                FileExt::lock_shared(&configuration)?;
                false
            }
            Err(error) => return Err(error.into()),
        };
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        let previous: Option<String> = tx
            .query_row("SELECT settings FROM pool WHERE singleton=1", [], |r| {
                r.get(0)
            })
            .optional()
            .map_err(sql)?;
        let previous: Option<Settings> = previous.map(|v| serde_json::from_str(&v)).transpose()?;
        let mut settings = config.resolve(previous.as_ref())?;
        // An automatic default may change between product versions. Existing
        // owners and jobs finish with their shared capacity; an idle reopen
        // adopts the new default. Explicit deployment changes still require
        // the normal configuration handover below.
        if config.max_processes == 0 {
            if let Some(previous) = &previous {
                if previous.capacity.max_processes != settings.capacity.max_processes {
                    let occupied: bool = tx
                        .query_row("SELECT EXISTS(SELECT 1 FROM leases)", [], |r| r.get(0))
                        .map_err(sql)?;
                    if !exclusive || occupied {
                        settings.capacity.max_processes = previous.capacity.max_processes;
                    }
                }
            }
        }
        if previous.as_ref().is_some_and(|p| p != &settings) {
            if previous
                .as_ref()
                .is_some_and(|p| p.pool_id != settings.pool_id)
            {
                return Err(invalid(
                    "resource pool_id is immutable; existing execution bindings refer to it",
                ));
            }
            let occupied: bool = tx
                .query_row("SELECT EXISTS(SELECT 1 FROM leases)", [], |r| r.get(0))
                .map_err(sql)?;
            if !exclusive || occupied {
                return Err(invalid("resource pool configuration differs while pool handles or unfinished leases remain; stop owners and reconcile workloads before changing capacity"));
            }
            tx.execute(
                "UPDATE pool SET settings=?1,revision=revision+1 WHERE singleton=1",
                [serde_json::to_string(&settings)?],
            )
            .map_err(sql)?;
        }
        tx.execute(
            "INSERT OR IGNORE INTO pool(singleton,settings) VALUES(1,?1)",
            [serde_json::to_string(&settings)?],
        )
        .map_err(sql)?;
        migrate_reservations(&tx, &settings)?;
        tx.commit().map_err(sql)?;
        if exclusive {
            // LockFileEx cannot downgrade an overlapping lock on Windows.
            // Re-read under the shared lock if another opener wins this gap.
            FileExt::unlock(&configuration)?;
            FileExt::lock_shared(&configuration)?;
            let actual: String = db
                .query_row("SELECT settings FROM pool WHERE singleton=1", [], |r| {
                    r.get(0)
                })
                .map_err(sql)?;
            if serde_json::from_str::<Settings>(&actual)? != settings {
                return Err(invalid("resource capacity changed during open; reopen with the current deployment configuration"));
            }
        }
        Ok(Self {
            root,
            settings,
            _configuration: configuration,
            db: Mutex::new(db),
            signal: (Mutex::new(0), Condvar::new()),
            reconciled: Mutex::new(None),
            #[cfg(target_os = "linux")]
            account_samples: Mutex::new(HashMap::new()),
        })
    }

    fn reopen(root: &Path) -> Result<Self> {
        let (root, mut db) = open_database(root)?;
        let configuration = open_lock(&root.join("configuration.lock"))?;
        FileExt::lock_shared(&configuration)?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(sql)?;
        let settings: String = tx
            .query_row("SELECT settings FROM pool WHERE singleton=1", [], |r| {
                r.get(0)
            })
            .map_err(sql)?;
        let settings = serde_json::from_str(&settings)?;
        migrate_reservations(&tx, &settings)?;
        tx.commit().map_err(sql)?;
        Ok(Self {
            root,
            settings,
            _configuration: configuration,
            db: Mutex::new(db),
            signal: (Mutex::new(0), Condvar::new()),
            reconciled: Mutex::new(None),
            #[cfg(target_os = "linux")]
            account_samples: Mutex::new(HashMap::new()),
        })
    }

    pub fn snapshot(&self) -> Result<LocalResourceSnapshot> {
        self.reconcile()?;
        let records = rows(&self.db.lock().unwrap())?;
        let mut used = LocalResourceUsage::default();
        let mut gpu_used = HashMap::<String, u64>::new();
        let active: Vec<_> = records.iter().filter_map(|r| r.allocation.as_ref()).collect();
        (used.cpu_millis, used.memory_bytes) = scheduler::cpu_memory_usage(&self.settings, &active);
        for binding in active {
            used.processes += 1;
            for gpu in &binding.gpus {
                *gpu_used.entry(gpu.device_id.clone()).or_default() += gpu.memory_bytes;
            }
        }
        used.gpus = self
            .settings
            .capacity
            .gpus
            .iter()
            .map(|gpu| LocalGpuCapacity {
                device_id: gpu.device_id.clone(),
                memory_bytes: gpu_used.get(&gpu.device_id).copied().unwrap_or(0),
            })
            .collect();
        Ok(LocalResourceSnapshot {
            pool_id: self.settings.pool_id.clone(),
            capacity: self.settings.capacity.clone(),
            defaults: ExecutionResources {
                cpu_millis: Some(self.settings.default_cpu_millis),
                memory_bytes: Some(self.settings.default_memory_bytes),
                gpu_count: Some(0),
                gpu_memory_bytes: None,
            },
            used,
            queued: records.iter().filter(|r| r.allocation.is_none()).count() as u64,
            uncertain: records.iter().filter(|r| r.uncertain).count() as u64,
            enforcement: if self.settings.user_environment.is_some() {
                "container_user_cgroup"
            } else {
                "reservations_only"
            }.into(),
        })
    }

    fn normalize(&self, request: &ExecutionRequest) -> Result<Need> {
        let need = Need::for_request(&self.settings, request)?;
        if request.env.keys().any(|k| {
            matches!(
                k.as_str(),
                "CUDA_VISIBLE_DEVICES"
                    | "NVIDIA_VISIBLE_DEVICES"
                    | "AROS_RESOURCE_CPU_MILLIS"
                    | "AROS_RESOURCE_MEMORY_BYTES"
            )
        }) {
            return Err(invalid("resource-owned environment cannot be overridden; select GPUs using resources.gpu_count"));
        }
        Ok(need)
    }

    fn enqueue(
        self: &Arc<Self>,
        user_id: &str,
        request: &ExecutionRequest,
        directory: &Path,
        backend: &BackendConfig,
    ) -> Result<ResourceLease> {
        let need = self.normalize(request)?;
        let id = format!(
            "{:x}",
            Sha256::digest(format!("{user_id}\0{}", directory.display()).as_bytes())
        );
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(sql)?;
        let existing: Option<(String, String, String, Option<String>)> = tx.query_row(
            "SELECT user_id,directory,backend,allocation FROM leases WHERE id=?1", [&id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        ).optional().map_err(sql)?;
        if let Some((user, path, stored_backend, allocation)) = existing {
            if user != user_id || Path::new(&path) != directory
                || serde_json::from_str::<serde_json::Value>(&stored_backend)? != serde_json::to_value(backend)?
                || allocation.is_some()
            {
                return Err(invalid("resource request already has a different owner or allocation"));
            }
            tx.execute("UPDATE leases SET need=?2,uncertain=0 WHERE id=?1", params![id, serde_json::to_string(&need)?]).map_err(sql)?;
            tx.execute("UPDATE pool SET revision=revision+1 WHERE singleton=1", []).map_err(sql)?;
        } else {
            tx.execute(
                "INSERT INTO leases(id,user_id,directory,backend,need,created_ms) VALUES(?1,?2,?3,?4,?5,?6)",
                params![id,user_id,directory.to_string_lossy(),serde_json::to_string(backend)?,serde_json::to_string(&need)?,now_ms()],
            ).map_err(sql)?;
        }
        tx.commit().map_err(sql)?;
        drop(db);
        self.notify();
        Ok(ResourceLease {
            pool: self.clone(),
            id,
            directory: directory.into(),
            backend: backend.clone(),
        })
    }

    fn plan(&self, id: &str, seen_revision: &mut Option<i64>) -> Result<Option<GrantPlan>> {
        self.reconcile()?;
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction().map_err(sql)?;
        let revision: i64 = tx
            .query_row("SELECT revision FROM pool WHERE singleton=1", [], |r| {
                r.get(0)
            })
            .map_err(sql)?;
        // Unchanged waiters read one scalar; no queue/receipt rescans.
        if *seen_revision == Some(revision) {
            return Ok(None);
        }
        *seen_revision = Some(revision);
        let records = rows(&tx)?;
        let own = records
            .iter()
            .find(|r| r.id == id)
            .ok_or_else(|| invalid("resource request lost its queue identity"))?;
        if let Some(binding) = &own.allocation {
            return Ok(Some(GrantPlan {
                revision,
                binding: binding.clone(),
            }));
        }
        let fairness = {
            let mut statement = tx
                .prepare("SELECT user_id,last_grant FROM fairness")
                .map_err(sql)?;
            let values = statement
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
                .map_err(sql)?;
            values
                .collect::<std::result::Result<HashMap<_, _>, _>>()
                .map_err(sql)?
        };
        tx.commit().map_err(sql)?;
        drop(db);
        // Candidate ranking only uses this snapshot. Queue insertion, release
        // and cancellation must not wait for it; commit checks its revision.
        Ok(
            scheduler::for_request(&self.settings, records, fairness, now_ms(), id)
                .map(|binding| GrantPlan { revision, binding }),
        )
    }

    fn release_unstarted_allocation(&self, user_id: &str, directory: &Path) -> Result<()> {
        self.db.lock().unwrap().execute(
            "UPDATE leases SET allocation=NULL,ready=0,uncertain=0 WHERE user_id=?1 AND directory=?2",
            params![user_id, directory.to_string_lossy()],
        ).map_err(sql)?;
        self.notify();
        Ok(())
    }

    fn waiting_for_resources(&self, user_id: &str, directory: &Path) -> Result<bool> {
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction().map_err(sql)?;
        let need: Option<String> = tx.query_row(
            "SELECT need FROM leases WHERE user_id=?1 AND directory=?2 AND ready=1 AND allocation IS NULL",
            params![user_id, directory.to_string_lossy()],
            |row| row.get(0),
        ).optional().map_err(sql)?;
        let Some(need) = need else { return Ok(false); };
        let mut statement = tx.prepare("SELECT allocation FROM leases WHERE allocation IS NOT NULL")
            .map_err(sql)?;
        let active = statement.query_map([], |row| row.get::<_, String>(0)).map_err(sql)?
            .collect::<std::result::Result<Vec<_>, _>>().map_err(sql)?;
        let active = active.iter().map(|value| serde_json::from_str(value))
            .collect::<std::result::Result<Vec<ExecutionResourceBinding>, _>>()?;
        Ok(scheduler::allocate(&self.settings, &serde_json::from_str(&need)?,
            &active.iter().collect::<Vec<_>>(), user_id).is_none())
    }

    /// Native backend-slot acquisition happens outside SQLite. Publish the
    /// computed allocation only while its complete scheduling snapshot matches.
    fn commit(&self, plan: &GrantPlan) -> Result<bool> {
        let mut db = self.db.lock().unwrap();
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        let revision: i64 = tx
            .query_row("SELECT revision FROM pool WHERE singleton=1", [], |r| {
                r.get(0)
            })
            .map_err(sql)?;
        if revision != plan.revision {
            return Ok(false);
        }
        let updated = tx
            .execute(
                "UPDATE leases SET allocation=?2 WHERE id=?1 AND allocation IS NULL",
                params![plan.binding.lease_id, serde_json::to_string(&plan.binding)?],
            )
            .map_err(sql)?;
        if updated != 0 {
            tx.execute(
                "UPDATE pool SET grant_seq=grant_seq+1 WHERE singleton=1",
                [],
            )
            .map_err(sql)?;
            tx.execute("INSERT INTO fairness(user_id,last_grant) SELECT ?1,grant_seq FROM pool WHERE singleton=1 ON CONFLICT(user_id) DO UPDATE SET last_grant=excluded.last_grant", [&plan.binding.user_id]).map_err(sql)?;
        }
        tx.commit().map_err(sql)?;
        Ok(true)
    }

    fn remove(&self, id: &str) -> Result<()> {
        self.db
            .lock()
            .unwrap()
            .execute("DELETE FROM leases WHERE id=?1", [id])
            .map_err(sql)?;
        self.notify();
        Ok(())
    }
    fn uncertain(&self, id: &str) -> Result<()> {
        self.db
            .lock()
            .unwrap()
            .execute(
                "UPDATE leases SET uncertain=1 WHERE id=?1 AND allocation IS NOT NULL AND uncertain=0",
                [id],
            )
            .map_err(sql)?;
        Ok(())
    }

    /// Observe only outstanding leases, never completed execution history.
    /// Remote native IO uses the shared observer queue; owner locks exclude dispatch.
    fn reconcile(&self) -> Result<()> {
        let Ok(mut last) = self.reconciled.try_lock() else {
            return Ok(());
        };
        if last.is_some_and(|t| t.elapsed() < Duration::from_secs(1)) {
            return Ok(());
        }
        *last = Some(Instant::now());
        let records = rows(&self.db.lock().unwrap())?;
        for record in records {
            let owner = open_lock(&record.directory.join("owner.lock"))?;
            match FileExt::try_lock_exclusive(&owner) {
                Ok(()) => {
                    if record.allocation.is_some()
                        && matches!(record.backend, BackendConfig::Container { .. })
                    {
                        self.uncertain(&record.id)?;
                        drop(owner);
                        crate::observations::refresh_resource(
                            &self.root,
                            &record.id,
                            &record.backend,
                        )?;
                    } else if record.allocation.is_none()
                        || native::finished(&record.directory, &record.backend).unwrap_or(false)
                    {
                        self.remove(&record.id)?;
                    } else {
                        self.uncertain(&record.id)?;
                    }
                }
                Err(error) if crate::platform::lock_is_contended(&error) => (),
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    pub(crate) fn observe_lease(root: &Path, id: &str) -> Result<()> {
        let pool = Self::reopen(root)?;
        let stored: Option<(String, String)> = pool
            .db
            .lock()
            .unwrap()
            .query_row(
                "SELECT directory,backend FROM leases WHERE id=?1 AND allocation IS NOT NULL",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(sql)?;
        let Some((directory, backend)) = stored else {
            return Ok(());
        };
        let directory = PathBuf::from(directory);
        let backend: BackendConfig = serde_json::from_str(&backend)?;
        let owner = open_lock(&directory.join("owner.lock"))?;
        match FileExt::try_lock_exclusive(&owner) {
            Ok(()) => {
                if native::finished(&directory, &backend).unwrap_or(false) {
                    pool.remove(id)?;
                } else {
                    pool.uncertain(id)?;
                }
            }
            Err(error) if crate::platform::lock_is_contended(&error) => (),
            Err(error) => return Err(error.into()),
        }
        Ok(())
    }
    pub(crate) fn notify(&self) {
        let mut epoch = self.signal.0.lock().unwrap();
        *epoch = epoch.wrapping_add(1);
        self.signal.1.notify_all();
    }
    fn wait(&self, previous: u64) {
        let epoch = self.signal.0.lock().unwrap();
        if *epoch == previous {
            let _ = self
                .signal
                .1
                .wait_timeout(epoch, Duration::from_millis(250))
                .unwrap();
        }
    }
}

fn migrate_reservations(db: &Connection, settings: &Settings) -> Result<()> {
    if settings.user_environment.is_none() {
        return Ok(());
    }
    let mut changed = false;
    for record in selected_rows(db, true)? {
        let Ok(request) = storage::read_json::<ExecutionRequest>(&record.directory.join("request.json")) else {
            continue;
        };
        let mut need = record.need;
        need.accounting_version = 1;
        if request.resources.is_none() {
            need.cpu_millis = 0;
            need.memory_bytes = 0;
        }
        let allocation = record.allocation.map(|mut binding| {
            binding.cpu_millis = need.cpu_millis;
            binding.memory_bytes = need.memory_bytes;
            binding
        });
        db.execute(
            "UPDATE leases SET need=?2,allocation=?3 WHERE id=?1",
            params![record.id, serde_json::to_string(&need)?, allocation.as_ref().map(serde_json::to_string).transpose()?],
        ).map_err(sql)?;
        changed = true;
    }
    if changed {
        db.execute("UPDATE pool SET revision=revision+1 WHERE singleton=1", []).map_err(sql)?;
    }
    Ok(())
}

fn open_database(root: &Path) -> Result<(PathBuf, Connection)> {
    fs::create_dir_all(root)?;
    let root = fs::canonicalize(root)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
    }
    let db = Connection::open(root.join("resources.sqlite3")).map_err(sql)?;
    db.busy_timeout(Duration::from_secs(5)).map_err(sql)?;
    db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;
        CREATE TABLE IF NOT EXISTS pool(singleton INTEGER PRIMARY KEY CHECK(singleton=1),settings TEXT NOT NULL,grant_seq INTEGER NOT NULL DEFAULT 0,revision INTEGER NOT NULL DEFAULT 0);
        CREATE TABLE IF NOT EXISTS leases(seq INTEGER PRIMARY KEY AUTOINCREMENT,id TEXT UNIQUE NOT NULL,user_id TEXT NOT NULL,directory TEXT NOT NULL,backend TEXT NOT NULL,need TEXT NOT NULL,created_ms INTEGER NOT NULL,ready INTEGER NOT NULL DEFAULT 0,allocation TEXT,uncertain INTEGER NOT NULL DEFAULT 0);
        CREATE TABLE IF NOT EXISTS fairness(user_id TEXT PRIMARY KEY,last_grant INTEGER NOT NULL);
        CREATE INDEX IF NOT EXISTS leases_legacy_accounting ON leases(seq) WHERE coalesce(json_extract(need,'$.accounting_version'),0)=0;
        CREATE TRIGGER IF NOT EXISTS leases_insert_revision AFTER INSERT ON leases BEGIN UPDATE pool SET revision=revision+1 WHERE singleton=1; END;
        CREATE TRIGGER IF NOT EXISTS leases_delete_revision AFTER DELETE ON leases BEGIN UPDATE pool SET revision=revision+1 WHERE singleton=1; END;
        CREATE TRIGGER IF NOT EXISTS leases_update_revision AFTER UPDATE OF ready,allocation ON leases WHEN old.ready != new.ready OR old.allocation IS NOT new.allocation BEGIN UPDATE pool SET revision=revision+1 WHERE singleton=1; END;
        PRAGMA user_version=1;").map_err(sql)?;
    Ok((root, db))
}

pub(crate) struct ResourceLease {
    pool: Arc<LocalResourcePool>,
    id: String,
    directory: PathBuf,
    backend: BackendConfig,
}
impl ResourceLease {
    fn set_ready(&self, ready: bool) -> Result<()> {
        self.pool
            .db
            .lock()
            .unwrap()
            .execute(
                "UPDATE leases SET ready=?2 WHERE id=?1 AND ready<>?2",
                params![self.id, ready],
            )
            .map_err(sql)?;
        self.pool.notify();
        Ok(())
    }

    pub(crate) fn while_blocked(&self, wait: impl FnOnce() -> Result<()>) -> Result<()> {
        self.set_ready(false)?;
        wait()?;
        self.set_ready(true)
    }

    pub(crate) fn acquire<T>(
        &self,
        receipt: &mut ExecutionReceipt,
        mut acquire_slot: impl FnMut() -> Result<Option<T>>,
    ) -> Result<Option<T>> {
        self.set_ready(true)?;
        let mut seen_revision = None;
        loop {
            if crate::job_control::pause_requested(&self.directory)? {
                self.while_blocked(|| crate::job_control::await_admission(&self.directory, receipt))?;
                seen_revision = None;
            }
            let epoch = *self.pool.signal.0.lock().unwrap();
            if self.directory.join("cancel").exists() {
                return Ok(None);
            }
            if let Some(plan) = self.pool.plan(&self.id, &mut seen_revision)? {
                // A GPU/memory wait owns neither a native execution slot nor
                // an allocation. Native IO never holds the pool database lock.
                if let Some(slot) = acquire_slot()? {
                    if self.directory.join("cancel").exists() {
                        return Ok(None);
                    }
                    if crate::job_control::pause_requested(&self.directory)? {
                        drop(slot);
                        seen_revision = None;
                        continue;
                    }
                    if self.pool.commit(&plan)? {
                        receipt.resources = Some(plan.binding);
                        storage::write_json(&self.directory.join("receipt.json"), receipt)?;
                        self.pool.notify();
                        return Ok(Some(slot));
                    }
                }
                // Legacy owners may release a file slot without a pool revision.
                // A competing allocation can also invalidate the initial plan.
                seen_revision = None;
            }
            self.pool.wait(epoch);
        }
    }
}
impl Drop for ResourceLease {
    fn drop(&mut self) {
        // Before launch and after ordinary process cleanup the witness is safe.
        // Containers are always checked natively, including on error returns.
        if native::finished(&self.directory, &self.backend).unwrap_or(false) {
            let _ = self.pool.remove(&self.id);
        } else {
            let _ = self.pool.uncertain(&self.id);
        }
    }
}
