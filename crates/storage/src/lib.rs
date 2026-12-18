//! Native relational storage for domain-owned repositories. SQL and migrations
//! remain with each owner; this crate never translates SQL or advances domain
//! state. One connection's transaction stays on one underlying database session.
mod config;
mod postgres;
mod values;
pub use config::{BackendConfig, PostgresConfig, StoreConfig, TlsMode};
pub use rusqlite::{params, types::FromSql};
use std::{cell::Cell as Flag, path::Path, time::{Duration, Instant}, sync::{Arc, atomic::{AtomicBool, Ordering}}};
pub use values::{Cell, OptionalExtension, Params, Row, RowIndex, Rows};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("SQLite operation failed: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("database query returned no rows")]
    NoRows,
    #[error("storage configuration: {0}")]
    Configuration(&'static str),
    #[error("PostgreSQL {operation} failed (SQLSTATE {code})")]
    Postgres {
        operation: &'static str,
        code: String,
    },
    #[error("PostgreSQL {operation} failed: {source}")]
    PostgresClient {
        operation: &'static str,
        #[source]
        source: tokio_postgres::Error,
    },
    #[error(
        "PostgreSQL session unavailable during {0}; reconnect and ownership recovery are required"
    )]
    Unavailable(&'static str),
    #[error("PostgreSQL {0} exceeded the database request time limit")]
    Timeout(&'static str),
    #[error("storage namespace is already owned by another runtime")]
    AlreadyOwned,
    #[error("I/O operation failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("transaction rollback failed: {0}")]
    Rollback(#[source] Box<Error>),
}
pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub fn is_transaction_contention(&self) -> bool {
        match self {
            Self::Sqlite(rusqlite::Error::SqliteFailure(error, _)) => {
                error.code == rusqlite::ErrorCode::DatabaseBusy
            }
            Self::Postgres { code, .. } => matches!(code.as_str(), "40001" | "40P01" | "55P03"),
            _ => false,
        }
    }
}

/// Each repository provides both native statements, including native parameter
/// markers and conflict/JSON semantics. The name is diagnostic, never data.
#[derive(Clone, Copy)]
pub struct Sql<'a> {
    pub name: &'static str,
    pub sqlite: &'a str,
    pub postgres: &'a str,
}
impl<'a> Sql<'a> {
    pub const fn new(name: &'static str, sqlite: &'a str, postgres: &'a str) -> Self {
        Self {
            name,
            sqlite,
            postgres,
        }
    }
}

pub enum TransactionBehavior {
    Deferred,
    Immediate,
    Exclusive,
}
enum Driver {
    Sqlite(rusqlite::Connection),
    Postgres(postgres::Worker),
}
pub struct Connection {
    driver: Driver,
    in_transaction: Flag<bool>,
}

/// Observe the original database session without locking a busy connection.
/// Clones never reconnect or acquire ownership. PostgreSQL session loss remains
/// visible after the server returns; a new owner must open a new Connection.
#[derive(Clone)]
pub struct SessionHealth(Option<Arc<AtomicBool>>);
impl SessionHealth {
    pub fn is_alive(&self) -> bool {
        self.0.as_ref().is_none_or(|alive| alive.load(Ordering::Acquire))
    }
}

impl Connection {
    pub fn session_health(&self) -> SessionHealth {
        SessionHealth(match &self.driver {
            Driver::Sqlite(_) => None,
            Driver::Postgres(worker) => Some(worker.liveness()),
        })
    }
    pub fn open(path: impl AsRef<Path>, config: &StoreConfig) -> Result<Self> {
        match &config.backend {
            BackendConfig::Sqlite => Self::open_sqlite(path),
            BackendConfig::Postgres(config_pg) => Self::open_postgres(config_pg, &config.namespace),
        }
    }
    pub fn open_sqlite(path: impl AsRef<Path>) -> Result<Self> {
        Self::sqlite(rusqlite::Connection::open(path)?)
    }
    pub fn open_in_memory() -> Result<Self> {
        Self::sqlite(rusqlite::Connection::open_in_memory()?)
    }
    fn sqlite(connection: rusqlite::Connection) -> Result<Self> {
        let busy_timeout = Duration::from_secs(5);
        connection.busy_timeout(busy_timeout)?;
        connection.execute_batch("PRAGMA foreign_keys=ON;")?;
        initialize_sqlite_journal(&connection, busy_timeout)?;
        Ok(Self {
            driver: Driver::Sqlite(connection),
            in_transaction: Flag::new(false),
        })
    }
    pub fn open_postgres(config: &PostgresConfig, namespace: &str) -> Result<Self> {
        Ok(Self {
            driver: Driver::Postgres(postgres::Worker::open(config, namespace)?),
            in_transaction: Flag::new(false),
        })
    }
    pub fn is_postgres(&self) -> bool {
        matches!(self.driver, Driver::Postgres(_))
    }
    /// Suitable for return to a domain-owned idle pool. A fenced PG worker is
    /// never reused; an unclosed transaction is not an idle connection.
    pub fn is_usable(&self) -> bool {
        if self.in_transaction.get() {
            return false;
        }
        match &self.driver {
            Driver::Sqlite(connection) => connection.is_autocommit(),
            Driver::Postgres(worker) => worker.is_usable(),
        }
    }
    /// The lease is session-scoped. A failed PG session is never silently
    /// replaced, so it cannot execute another statement after losing ownership.
    /// SQLite's owning domain keeps its existing file lifetime lock.
    pub fn acquire_owner(&self, key: i64) -> Result<()> {
        if let Driver::Postgres(worker) = &self.driver {
            worker.acquire_owner(key)?;
        }
        Ok(())
    }
    pub fn execute(&self, sql: Sql<'_>, parameters: impl Params) -> Result<usize> {
        let parameters = parameters.values()?;
        match &self.driver {
            Driver::Sqlite(connection) => {
                Ok(connection.prepare_cached(sql.sqlite)?
                    .execute(rusqlite::params_from_iter(parameters))?)
            }
            Driver::Postgres(worker) => worker.execute(sql, parameters),
        }
    }
    pub fn execute_batch(&self, sql: Sql<'_>) -> Result<()> {
        match &self.driver {
            Driver::Sqlite(connection) => Ok(connection.execute_batch(sql.sqlite)?),
            Driver::Postgres(worker) => worker.batch(sql),
        }
    }
    pub fn query(&self, sql: Sql<'_>, parameters: impl Params) -> Result<Vec<Row>> {
        let parameters = parameters.values()?;
        match &self.driver {
            Driver::Sqlite(connection) => {
                let mut statement = connection.prepare_cached(sql.sqlite)?;
                let columns = statement
                    .column_names()
                    .into_iter()
                    .map(str::to_owned)
                    .collect::<Vec<_>>();
                let count = columns.len();
                let mut rows = statement.query(rusqlite::params_from_iter(parameters))?;
                let mut values = Vec::new();
                while let Some(row) = rows.next()? {
                    values.push(Row {
                        columns: columns.clone(),
                        values: (0..count)
                            .map(|i| row.get(i))
                            .collect::<std::result::Result<Vec<Cell>, _>>()?,
                    });
                }
                Ok(values)
            }
            Driver::Postgres(worker) => worker.query(sql, parameters),
        }
    }
    pub fn query_row<T>(
        &self,
        sql: Sql<'_>,
        parameters: impl Params,
        map: impl FnOnce(&Row) -> Result<T>,
    ) -> Result<T> {
        let rows = self.query(sql, parameters)?;
        map(rows.first().ok_or(Error::NoRows)?)
    }
    pub fn prepare<'a>(&'a self, sql: Sql<'_>) -> Result<Statement<'a>> {
        Ok(Statement {
            connection: self,
            name: sql.name,
            sqlite: sql.sqlite.into(),
            postgres: sql.postgres.into(),
        })
    }
    pub fn transaction(&mut self) -> Result<Transaction<'_>> {
        self.transaction_with_behavior(TransactionBehavior::Deferred)
    }
    /// Keep one committed view across multiple queries. Domain read pools
    /// separately make their connections read-only; this selects isolation,
    /// without obtaining writer ownership or changing the connection policy.
    pub fn snapshot_transaction(&mut self) -> Result<Transaction<'_>> {
        self.begin_transaction(Sql::new(
            "begin snapshot transaction", "BEGIN", "BEGIN ISOLATION LEVEL REPEATABLE READ",
        ))
    }
    pub fn transaction_with_behavior(
        &mut self,
        behavior: TransactionBehavior,
    ) -> Result<Transaction<'_>> {
        let sql=match behavior {
            TransactionBehavior::Deferred=>Sql::new("begin transaction","BEGIN","BEGIN"),
            TransactionBehavior::Immediate=>Sql::new("begin write transaction","BEGIN IMMEDIATE","BEGIN"),
            TransactionBehavior::Exclusive if self.is_postgres()=>return Err(Error::Configuration("PostgreSQL exclusive admission must use an explicit owner row or advisory lock")),
            TransactionBehavior::Exclusive=>Sql::new("begin exclusive transaction","BEGIN EXCLUSIVE",""),
        };
        self.begin_transaction(sql)
    }
    fn begin_transaction(&mut self, sql: Sql<'_>) -> Result<Transaction<'_>> {
        if self.in_transaction.get() {
            return Err(Error::Configuration(
                "nested transactions require an explicit owner savepoint",
            ));
        }
        self.execute_batch(sql)?;
        self.in_transaction.set(true);
        Ok(Transaction {
            connection: self,
            finished: false,
        })
    }
}

/// Journal mode is persistent database state. Readers of an initialized WAL
/// database must not request its write lock on each open. Concurrent first
/// opens can still race from rollback mode: SQLite may bypass its busy handler
/// for that lock upgrade, so only this idempotent transition is reconsidered.
fn initialize_sqlite_journal(connection: &rusqlite::Connection, timeout: Duration) -> rusqlite::Result<()> {
    let started = Instant::now();
    loop {
        connection.busy_timeout(timeout.saturating_sub(started.elapsed()))?;
        let result = (|| {
            let mode: String = connection.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
            if mode != "wal" && mode != "memory" {
                connection.execute_batch("PRAGMA journal_mode=WAL;")?;
            }
            Ok(())
        })();
        match result {
            Err(rusqlite::Error::SqliteFailure(error, _))
                if error.code == rusqlite::ErrorCode::DatabaseBusy && started.elapsed() < timeout => {
                    std::thread::sleep(Duration::from_millis(1));
                }
            Ok(()) => {
                connection.busy_timeout(timeout)?;
                return Ok(());
            }
            result => return result,
        }
    }
}

pub struct Statement<'a> {
    connection: &'a Connection,
    name: &'static str,
    sqlite: String,
    postgres: String,
}
impl Statement<'_> {
    fn sql(&self) -> Sql<'_> {
        Sql::new(self.name, &self.sqlite, &self.postgres)
    }
    pub fn query(&mut self, parameters: impl Params) -> Result<Rows> {
        Ok(Rows {
            rows: self.connection.query(self.sql(), parameters)?.into_iter(),
        })
    }
    pub fn query_map<T>(
        &mut self,
        parameters: impl Params,
        mut map: impl FnMut(&Row) -> Result<T>,
    ) -> Result<std::vec::IntoIter<Result<T>>> {
        Ok(self
            .connection
            .query(self.sql(), parameters)?
            .iter()
            .map(&mut map)
            .collect::<Vec<_>>()
            .into_iter())
    }
    pub fn execute(&mut self, parameters: impl Params) -> Result<usize> {
        self.connection.execute(self.sql(), parameters)
    }
    pub fn query_row<T>(
        &mut self,
        parameters: impl Params,
        map: impl FnOnce(&Row) -> Result<T>,
    ) -> Result<T> {
        self.connection.query_row(self.sql(), parameters, map)
    }
}

pub struct Transaction<'a> {
    connection: &'a Connection,
    finished: bool,
}
impl std::ops::Deref for Transaction<'_> {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        self.connection
    }
}
impl Transaction<'_> {
    pub fn commit(mut self) -> Result<()> {
        if let Err(error) = self.connection.execute_batch(Sql::new("commit transaction", "COMMIT", "COMMIT")) {
            self.rollback()?;
            return Err(error);
        }
        self.finished = true;
        self.connection.in_transaction.set(false);
        Ok(())
    }
    pub fn rollback(mut self) -> Result<()> {
        self.connection
            .execute_batch(Sql::new("rollback transaction", "ROLLBACK", "ROLLBACK"))
            .map_err(|error| Error::Rollback(Box::new(error)))?;
        self.finished = true;
        self.connection.in_transaction.set(false);
        Ok(())
    }
}
impl Drop for Transaction<'_> {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.connection.execute_batch(Sql::new(
                "rollback transaction",
                "ROLLBACK",
                "ROLLBACK",
            ));
            self.connection.in_transaction.set(false);
        }
    }
}
