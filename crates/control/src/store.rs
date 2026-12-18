use aros_protocol::Scope;
use aros_storage::{
    BackendConfig, Connection, OptionalExtension, Sql, StoreConfig, Transaction,
    TransactionBehavior,
};
use serde::{de::DeserializeOwned, Serialize};
use sha2::{Digest, Sha256};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

pub type Result<T> = std::result::Result<T, ControlError>;

#[derive(Debug, thiserror::Error)]
pub enum ControlError {
    #[error("invalid request: {0}")]
    Invalid(String),
    #[error("conflict: {0}")]
    Conflict(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("scope does not belong to this workspace owner")]
    Scope,
    #[error(transparent)]
    Sql(#[from] rusqlite::Error),
    #[error(transparent)]
    Storage(#[from] aros_storage::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Execution(#[from] aros_execution::ExecutionError),
}

#[derive(Clone)]
pub(crate) struct Store {
    pub path: PathBuf,
    pub owner: Scope,
    pub config: StoreConfig,
    idle: Arc<Mutex<Vec<Connection>>>,
    pub changes: Arc<crate::changes::Changes>,
}

impl Store {
    pub fn open_with_storage(
        path: impl AsRef<Path>,
        owner: Scope,
        config: StoreConfig,
    ) -> Result<Self> {
        validate_owner(&owner)?;
        let config = config.domain("control");
        if let Some(parent) = path.as_ref().parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        let db = initialize(path.as_ref(), &owner, &config)?;
        let changes = crate::changes::open(path.as_ref(), &config)?;
        let store = Self {
            path: path.as_ref().to_path_buf(),
            owner,
            config,
            idle: Arc::new(Mutex::new(Vec::new())),
            changes,
        };
        match &store.config.backend {
            BackendConfig::Sqlite => check_sqlite_writable(&db)?,
            BackendConfig::Postgres(_) => {
                crate::migration::check_source(&store.path, &store.owner, &store.config, &db)?
            }
        }
        store.idle.lock().unwrap().push(db);
        Ok(store)
    }
    pub fn connect(&self) -> Result<Lease> {
        let cached = self
            .idle
            .lock()
            .unwrap()
            .pop()
            .filter(Connection::is_usable);
        let connection = match cached {
            Some(connection) => connection,
            None => Connection::open(&self.path, &self.config)?,
        };
        let db = Lease {
            connection: Some(connection),
            idle: self.idle.clone(),
        };
        if matches!(self.config.backend, BackendConfig::Sqlite) {
            check_sqlite_writable(&db)?;
        }
        Ok(db)
    }
    pub fn scope(&self, scope: &Scope) -> Result<()> {
        if scope.user_id != self.owner.user_id || scope.workspace_id != self.owner.workspace_id {
            return Err(ControlError::Scope);
        }
        if scope.project_id.as_ref().is_some_and(|s| s.is_empty()) {
            return Err(ControlError::Invalid("project_id must not be empty".into()));
        }
        Ok(())
    }
}

/// Reuse driver sessions between polling/API operations. A failed session is
/// discarded; reconnect only happens for a new independent operation, never
/// by replaying a failed transaction or process dispatch.
pub(crate) struct Lease {
    connection: Option<Connection>,
    idle: Arc<Mutex<Vec<Connection>>>,
}
impl std::ops::Deref for Lease {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        self.connection.as_ref().unwrap()
    }
}
impl std::ops::DerefMut for Lease {
    fn deref_mut(&mut self) -> &mut Connection {
        self.connection.as_mut().unwrap()
    }
}
impl Drop for Lease {
    fn drop(&mut self) {
        let connection = self.connection.take().unwrap();
        let mut idle = self.idle.lock().unwrap();
        if connection.is_usable() && idle.len() < 4 {
            idle.push(connection);
        }
    }
}

pub(crate) fn sqlite_config() -> StoreConfig {
    StoreConfig {
        backend: BackendConfig::Sqlite,
        namespace: "control".into(),
    }
}

pub(crate) fn validate_owner(owner: &Scope) -> Result<()> {
    if owner.user_id.is_empty() || owner.workspace_id.is_empty() || owner.project_id.is_some() {
        return Err(ControlError::Invalid(
            "store owner requires user/workspace, without a project restriction".into(),
        ));
    }
    Ok(())
}

pub(crate) fn initialize(path: &Path, owner: &Scope, config: &StoreConfig) -> Result<Connection> {
    validate_owner(owner)?;
    let mut db = Connection::open(path, config)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let _: String = tx.query_row(
        Sql {
            name: "control_schema_lock",
            sqlite: "SELECT 'locked'",
            postgres:
                "SELECT 'locked' FROM pg_advisory_xact_lock(hashtextextended(current_schema(),0))",
        },
        [],
        |row| row.get(0),
    )?;
    tx.execute_batch(Sql {
        name: "control_schema_v1",
        sqlite: include_str!("../sql/001_sqlite.sql"),
        postgres: include_str!("../sql/001_postgres.sql"),
    })?;
    let encoded = json(owner)?;
    tx.execute(
        Sql {
            name: "control_owner_create",
            sqlite: "INSERT INTO control_owner VALUES(1,?1) ON CONFLICT(id) DO NOTHING",
            postgres: "INSERT INTO control_owner VALUES(1,$1) ON CONFLICT(id) DO NOTHING",
        },
        [&encoded],
    )?;
    let saved: String = tx.query_row(
        Sql {
            name: "control_owner_verify",
            sqlite: "SELECT scope FROM control_owner WHERE id=1",
            postgres: "SELECT scope FROM control_owner WHERE id=1 FOR UPDATE",
        },
        [],
        |row| row.get(0),
    )?;
    if saved != encoded {
        return Err(ControlError::Scope);
    }
    tx.commit()?;
    Ok(db)
}

/// SQLite has one writer for this control ledger. The PG owner row provides
/// the same short transaction ordering without locking other users or domains.
pub(crate) fn write_transaction(db: &mut Connection) -> Result<Transaction<'_>> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let _: String = tx.query_row(
        Sql {
            name: "control_write_lock",
            sqlite: "SELECT scope FROM control_owner WHERE id=1",
            postgres: "SELECT scope FROM control_owner WHERE id=1 FOR UPDATE",
        },
        [],
        |row| row.get(0),
    )?;
    // A migrated SQLite source must never acquire a new write after the source
    // cut. PG keeps its import receipt in the same-shaped metadata table.
    let target: Option<String> = tx
        .query_row(
            Sql {
                name: "control_source_closed",
                sqlite: "SELECT target_namespace FROM control_storage_migration WHERE id=1",
                postgres: "SELECT target_namespace FROM control_storage_migration WHERE FALSE",
            },
            [],
            |row| row.get(0),
        )
        .optional()?;
    if target.is_some() {
        return Err(ControlError::Conflict(
            "Control SQLite state was migrated; open its configured PostgreSQL destination".into(),
        ));
    }
    Ok(tx)
}

fn check_sqlite_writable(db: &Connection) -> Result<()> {
    let target: Option<String> = db
        .query_row(
            Sql {
                name: "control_source_closed_read",
                sqlite: "SELECT target_namespace FROM control_storage_migration WHERE id=1",
                postgres: "SELECT target_namespace FROM control_storage_migration WHERE FALSE",
            },
            [],
            |row| row.get(0),
        )
        .optional()?;
    if target.is_some() {
        return Err(ControlError::Conflict(
            "Control SQLite state was migrated; open its configured PostgreSQL destination".into(),
        ));
    }
    Ok(())
}

pub(crate) fn json(value: &impl Serialize) -> Result<String> {
    Ok(serde_json::to_string(value)?)
}
pub(crate) fn decode<T: DeserializeOwned>(value: String) -> Result<T> {
    Ok(serde_json::from_str(&value)?)
}
pub(crate) fn identity(value: &impl Serialize) -> Result<String> {
    Ok(format!("{:x}", Sha256::digest(json(value)?.as_bytes())))
}
pub(crate) fn valid_id(id: &str) -> Result<()> {
    if id.is_empty()
        || id.len() > 128
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
    {
        return Err(ControlError::Invalid(
            "id must contain 1-128 ASCII letters, digits, hyphens or underscores".into(),
        ));
    }
    Ok(())
}
pub(crate) fn page_limit(limit: usize) -> Result<()> {
    if !(1..=200).contains(&limit) {
        return Err(ControlError::Invalid("limit must be 1..200".into()));
    }
    Ok(())
}
pub(crate) fn timestamp(value: u64) -> Result<()> {
    if value > i64::MAX as u64 {
        return Err(ControlError::Invalid(
            "timestamp exceeds signed 64-bit Unix milliseconds".into(),
        ));
    }
    Ok(())
}
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as u64
}

pub(crate) fn replay<T: DeserializeOwned>(
    db: &Connection,
    command: &str,
    request: &str,
) -> Result<Option<T>> {
    if command.trim().is_empty() || command.len() > 512 || command.chars().any(char::is_control) {
        return Err(ControlError::Invalid(
            "command_id requires 1..512 bytes without control characters".into(),
        ));
    }
    let row: Option<(String, String)> = db
        .query_row(
            Sql {
                name: "control_command_replay",
                sqlite: "SELECT request,result FROM control_commands WHERE command_id=?1",
                postgres: "SELECT request,result FROM control_commands WHERE command_id=$1",
            },
            [command],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    match row {
        Some((saved, result)) if saved == request => Ok(Some(decode(result)?)),
        Some(_) => Err(ControlError::Conflict(
            "command_id already has a different request".into(),
        )),
        None => Ok(None),
    }
}
pub(crate) fn remember(
    db: &Connection,
    command: &str,
    request: &str,
    value: &impl Serialize,
) -> Result<()> {
    db.execute(
        Sql {
            name: "control_command_remember",
            sqlite: "INSERT INTO control_commands VALUES(?1,?2,?3)",
            postgres: "INSERT INTO control_commands VALUES($1,$2,$3)",
        },
        aros_storage::params![command, request, json(value)?],
    )?;
    Ok(())
}
