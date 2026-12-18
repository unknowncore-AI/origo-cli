//! Backend selection is installation state, never part of a research request.
use crate::{content::sync_directory, *};
use aros_storage::{BackendConfig, Sql};
use std::io::Write;

const MARKER: &str = "universe-storage.json";
pub(crate) const SETTING: Sql<'static> = Sql::new(
    "Universe setting",
    "SELECT value FROM settings WHERE key=?1",
    "SELECT value FROM settings WHERE key=$1",
);
pub(crate) const INSERT_SETTING: Sql<'static> = Sql::new(
    "insert Universe setting",
    "INSERT INTO settings(key,value) VALUES(?1,?2)",
    "INSERT INTO settings(key,value) VALUES($1,$2)",
);
pub(crate) const SCHEMA_VERSION: &str = "aros.catalog_schema";
pub(crate) const POSTGRES_SCHEMA_VERSION: &str = "11";
pub(crate) const CONTENT_ROOT: &str = "aros.content_root";
pub(crate) const MIGRATION: &str = "aros.sqlite_migration";

#[derive(Serialize, Deserialize, PartialEq, Debug)]
pub(crate) struct Marker {
    pub format_version: u32,
    pub kind: String,
    pub namespace: String,
    pub origin: String,
}

pub(crate) fn marker(root: &Path) -> Result<Option<Marker>> {
    match fs::read(root.join(MARKER)) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

pub(crate) fn activate(root: &Path, value: &Marker) -> Result<()> {
    if let Some(old) = marker(root)? {
        if old != *value {
            return Err(Error::Conflict(
                "Universe backend identity differs from its saved activation".into(),
            ));
        }
        return Ok(());
    }
    let mut staged = tempfile::NamedTempFile::new_in(root)?;
    serde_json::to_writer(&mut staged, value)?;
    staged.flush()?;
    staged.as_file().sync_all()?;
    match staged.persist_noclobber(root.join(MARKER)) {
        Ok(_) => {}
        Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {
            if marker(root)?.as_ref() != Some(value) {
                return Err(Error::Conflict(
                    "Universe backend activation changed concurrently".into(),
                ));
            }
        }
        Err(error) => return Err(error.error.into()),
    }
    sync_directory(root)?;
    Ok(())
}

pub(crate) fn check_marker(root: &Path, config: &StoreConfig, origin: Option<&str>) -> Result<()> {
    if let Some(saved) = marker(root)? {
        if saved.format_version != 1
            || !matches!(config.backend, BackendConfig::Postgres(_))
            || saved.kind != "postgres"
            || saved.namespace != config.domain("universe").namespace
            || origin.is_some_and(|value| value != saved.origin)
        {
            return Err(Error::Conflict(
                "Universe storage is already activated elsewhere; environment changes are not a migration".into(),
            ));
        }
    }
    Ok(())
}

pub(crate) fn root_key(root: &Path) -> Result<String> {
    root.canonicalize()?
        .to_str()
        .map(str::to_owned)
        .ok_or_else(|| Error::Invalid("Universe content root must have a UTF-8 path".into()))
}

pub(crate) fn open(root: &Path, origin: Option<&str>, config: StoreConfig) -> Result<Store> {
    if origin.is_some_and(|value| value.trim().is_empty()) {
        return Err(Error::Invalid("origin must not be empty".into()));
    }
    fs::create_dir_all(root)?;
    check_marker(root, &config, origin)?;
    match &config.backend {
        BackendConfig::Sqlite => {
            let connection = open_sqlite(root, origin)?;
            let stored = connection.query_row(Q::Origin.sql(), [], |r| r.get(0))?;
            Ok(Store {
                connection,
                origin: stored,
                content: ContentStore::open(root),
                root: root.to_owned(),
                storage: config,
            })
        }
        BackendConfig::Postgres(_) => {
            if config.namespace.is_empty() {
                return Err(Error::Invalid(
                    "PostgreSQL Universe needs the deployment-derived namespace".into(),
                ));
            }
            let saved = marker(root)?;
            if saved.is_none() && root.join("universe.sqlite3").exists() {
                return Err(Error::Conflict(
                    "An existing SQLite Universe requires explicit migrate-state; refusing an empty PostgreSQL catalog".into(),
                ));
            }
            let mut connection =
                Connection::open(root.join("universe.sqlite3"), &config.domain("universe"))?;
            let initialized: bool = connection.query_row(
                Sql::new(
                    "Universe schema existence",
                    "",
                    "SELECT to_regclass(current_schema() || '.settings') IS NOT NULL",
                ),
                [],
                |r| r.get(0),
            )?;
            if !initialized {
                if saved.is_some() {
                    return Err(Error::Conflict(
                        "The activated PostgreSQL Universe is absent; refusing reinitialization"
                            .into(),
                    ));
                }
                ContentStore::open(root).initialize()?;
                let transaction =
                    connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
                transaction.query_row(Q::WriterLock.sql(), [], |_| Ok(()))?;
                transaction.execute_batch(Sql::new(
                    "Universe PostgreSQL schema",
                    "",
                    include_str!("schema_postgres.sql"),
                ))?;
                let existing: Option<String> = transaction
                    .query_row(Q::Origin.sql(), [], |r| r.get(0))
                    .optional()?;
                if existing.is_none() {
                    let selected = origin
                        .map(str::to_owned)
                        .unwrap_or_else(|| Uuid::new_v4().to_string());
                    transaction.execute(INSERT_SETTING, ["origin", &selected])?;
                    crate::search::install_postgres(&transaction)?;
                    crate::collections::install(&transaction)?;
                    crate::search_fields::install(&transaction)?;
                    crate::library::install(&transaction)?;
                    crate::library_collections::install(&transaction)?;
                    transaction.execute(INSERT_SETTING, [SCHEMA_VERSION, POSTGRES_SCHEMA_VERSION])?;
                    transaction.execute(INSERT_SETTING, [CONTENT_ROOT, &root_key(root)?])?;
                }
                transaction.commit()?;
            }
            let stored: String = connection.query_row(Q::Origin.sql(), [], |r| r.get(0))?;
            check_pg_catalog(&connection, root, origin)?;
            let schema: String = connection.query_row(SETTING, [SCHEMA_VERSION], |r| r.get(0))?;
            if schema != POSTGRES_SCHEMA_VERSION || !crate::search::phrase_matcher_current(&connection)? {
                let transaction =
                    connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
                transaction.query_row(Q::WriterLock.sql(), [], |_| Ok(()))?;
                upgrade_pg_catalog(&transaction, root)?;
                crate::search::install_phrase_matcher(&transaction)?;
                transaction.commit()?;
            }
            activate(
                root,
                &Marker {
                    format_version: 1,
                    kind: "postgres".into(),
                    namespace: config.domain("universe").namespace,
                    origin: stored.clone(),
                },
            )?;
            Ok(Store {
                connection,
                origin: stored,
                content: ContentStore::open(root),
                root: root.to_owned(),
                storage: config,
            })
        }
    }
}

pub(crate) fn check_pg_catalog(
    connection: &Connection,
    root: &Path,
    origin: Option<&str>,
) -> Result<()> {
    let stored: String = connection.query_row(Q::Origin.sql(), [], |r| r.get(0))?;
    if origin.is_some_and(|value| value != stored) {
        return Err(Error::Conflict("store origin cannot change".into()));
    }
    let schema: String = connection.query_row(SETTING, [SCHEMA_VERSION], |r| r.get(0))?;
    if !matches!(schema.as_str(), "3" | "4" | "5" | "6" | "7" | "8" | "9" | "10" | "11") {
        return Err(Error::Invalid(
            "unsupported PostgreSQL Universe schema".into(),
        ));
    }
    let content: String = connection.query_row(SETTING, [CONTENT_ROOT], |r| r.get(0))?;
    if content != root_key(root)? || !root.join("content").is_dir() {
        return Err(Error::Conflict(
            "PostgreSQL catalog requires its recorded immutable content directory".into(),
        ));
    }
    Ok(())
}

/// Called under the catalog writer transaction; a concurrent opener may already
/// have completed the upgrade. Retained content and library state stay owned
/// by their existing identities while derived projections can be rebuilt.
pub(crate) fn upgrade_pg_catalog(connection: &Connection, root: &Path) -> Result<()> {
    let schema: String = connection.query_row(SETTING, [SCHEMA_VERSION], |r| r.get(0))?;
    if schema == "3" {
        crate::search::install_postgres(connection)?;
        crate::search::rebuild(connection)?;
    } else if !matches!(schema.as_str(), "4" | "5" | "6" | "7" | "8" | "9" | "10" | "11") {
        return Err(Error::Invalid("unsupported PostgreSQL Universe schema".into()));
    }
    if matches!(schema.as_str(), "3" | "4") {
        crate::collections::rebuild(connection, &ContentStore::open(root))?;
    }
    if matches!(schema.as_str(), "3" | "4" | "5" | "6" | "7") {
        if schema != "3" { crate::search::install_postgres(connection)?; }
        crate::search_fields::rebuild(connection, &ContentStore::open(root))?;
        crate::search::complete_bodies(connection, &ContentStore::open(root))?;
    }
    if !matches!(schema.as_str(), "9" | "10" | "11") {
        crate::library::install(connection)?;
    }
    if !matches!(schema.as_str(), "10" | "11") {
        crate::library_collections::rebuild(connection)?;
    }
    if matches!(schema.as_str(), "8" | "9" | "10") {
        crate::search::install_index_keys(connection)?;
    }
    if schema != POSTGRES_SCHEMA_VERSION {
        connection.execute(Sql::new("Universe schema version", "", "UPDATE settings SET value=$2 WHERE key=$1"),
                           [SCHEMA_VERSION, POSTGRES_SCHEMA_VERSION])?;
    }
    Ok(())
}

pub(crate) fn open_sqlite(root: &Path, origin: Option<&str>) -> Result<Connection> {
    let mut connection = Connection::open_sqlite(root.join("universe.sqlite3"))?;
    connection.execute_batch(Sql::new(
        "SQLite busy timeout",
        "PRAGMA busy_timeout=10000",
        "",
    ))?;
    let version = Sql::new("SQLite Universe version", "PRAGMA user_version", "");
    let schema: i64 = connection.query_row(version, [], |r| r.get(0))?;
    check_schema(schema)?;
    if schema == 0 {
        ContentStore::open(root).initialize()?;
    }
    if schema != 10 {
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current: i64 = transaction.query_row(version, [], |r| r.get(0))?;
        check_schema(current)?;
        if current == 0 {
            transaction.execute_batch(Sql::new(
                "SQLite Universe schema",
                include_str!("schema.sql"),
                "",
            ))?;
            let initial = origin
                .map(str::to_owned)
                .unwrap_or_else(|| Uuid::new_v4().to_string());
            transaction.execute(INSERT_SETTING, ["origin", &initial])?;
        } else if current == 2 {
            transaction.execute_batch(Sql::new(
                "Universe v2 migration",
                include_str!("migrate_v2.sql"),
                "",
            ))?;
            transaction.execute_batch(Sql::new(
                "SQLite Universe schema",
                include_str!("schema.sql"),
                "",
            ))?;
            transaction.execute_batch(Sql::new(
                "Universe v2 data",
                include_str!("copy_v2.sql"),
                "",
            ))?;
        }
        if current < 4 {
            crate::search::rebuild(&transaction)?;
        }
        if current < 5 {
            crate::collections::rebuild(&transaction, &ContentStore::open(root))?;
        }
        if current < 8 {
            crate::search_fields::rebuild(&transaction, &ContentStore::open(root))?;
            crate::search::complete_bodies(&transaction, &ContentStore::open(root))?;
        }
        if current < 9 {
            crate::library::install(&transaction)?;
        }
        if current < 10 {
            crate::library_collections::rebuild(&transaction)?;
            transaction.execute_batch(Sql::new(
                "SQLite Universe version",
                "PRAGMA user_version=10",
                "",
            ))?;
        }
        transaction.commit()?;
    }
    let stored: String = connection.query_row(Q::Origin.sql(), [], |r| r.get(0))?;
    if origin.is_some_and(|value| value != stored) {
        return Err(Error::Conflict("store origin cannot change".into()));
    }
    Ok(connection)
}
