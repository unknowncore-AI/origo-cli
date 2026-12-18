//! Immutable installed definitions and future-selection switches. Executions
//! keep their own frozen definition; this database never changes job receipts.
use super::{EnvironmentConfig, EnvironmentConfigExt};
use crate::{ExecutionError, Result};
use aros_protocol::ExecutionEnvironmentRef;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use std::{io, path::Path, time::Duration};

#[derive(Clone)]
pub(super) struct Entry {
    pub definition: EnvironmentConfig,
    pub enabled: bool,
    // Explicit deployment configuration may reference a shared installation
    // outside the user's workspace. Public registrations cannot grant this.
    pub deployed: bool,
}

fn sql(error: rusqlite::Error) -> ExecutionError {
    io::Error::other(error.to_string()).into()
}

pub(super) fn conflict() -> ExecutionError {
    io::Error::new(
        io::ErrorKind::AlreadyExists,
        "environment backend/id/version already identifies a different immutable definition; use a new version",
    ).into()
}

fn read(state: &Path) -> Result<Option<Connection>> {
    let path = state.join("environments.sqlite3");
    if !path.exists() {
        return Ok(None);
    }
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(sql)?;
    db.busy_timeout(Duration::from_secs(5)).map_err(sql)?;
    let version: u64 = db
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(sql)?;
    if version == 0 {
        return Ok(None);
    } // A first registration has not committed.
    if version != 1 {
        return Err(io::Error::other("unsupported environment registry schema version").into());
    }
    Ok(Some(db))
}

fn decode(row: &rusqlite::Row<'_>) -> rusqlite::Result<(String, bool, bool)> {
    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
}

fn entry(row: (String, bool, bool)) -> Result<Entry> {
    Ok(Entry {
        definition: serde_json::from_str(&row.0)?,
        enabled: row.1,
        deployed: row.2,
    })
}

pub(super) fn exact(state: &Path, reference: &ExecutionEnvironmentRef) -> Result<Option<Entry>> {
    let Some(db) = read(state)? else {
        return Ok(None);
    };
    db.query_row(
        "SELECT definition,enabled,deployed FROM environments WHERE manifest_sha256=?1 AND id=?2 AND version=?3",
        params![reference.manifest_sha256,reference.id,reference.version], decode,
    ).optional().map_err(sql)?.map(entry).transpose()
}

pub(super) fn identity(state: &Path, definition: &EnvironmentConfig) -> Result<Option<Entry>> {
    let Some(db) = read(state)? else {
        return Ok(None);
    };
    let reference = definition.reference()?;
    db.query_row(
        "SELECT definition,enabled,deployed FROM environments WHERE backend_id=?1 AND id=?2 AND version=?3",
        params![definition.backend_id(),reference.id,reference.version], decode,
    ).optional().map_err(sql)?.map(entry).transpose()
}

pub(super) fn selection(
    state: &Path,
    backend_id: Option<&str>,
    id: &str,
    version: &str,
) -> Result<Vec<Entry>> {
    let Some(db) = read(state)? else {
        return Ok(Vec::new());
    };
    let mut statement = db.prepare(
        "SELECT definition,enabled,deployed FROM environments WHERE id=?1 AND version=?2 AND (?3 IS NULL OR backend_id=?3)",
    ).map_err(sql)?;
    let rows = statement.query_map(params![id, version, backend_id], decode).map_err(sql)?;
    rows.map(|row| entry(row.map_err(sql)?)).collect()
}

pub(super) fn list(state: &Path) -> Result<Vec<Entry>> {
    let Some(db) = read(state)? else {
        return Ok(Vec::new());
    };
    let mut statement = db
        .prepare(
            "SELECT definition,enabled,deployed FROM environments ORDER BY backend_id,id,version",
        )
        .map_err(sql)?;
    let rows = statement.query_map([], decode).map_err(sql)?;
    rows.map(|row| entry(row.map_err(sql)?)).collect()
}

/// Caller holds dispatch.lock, also used when new executions freeze a version.
/// `enabled=None` preserves an existing switch; registration never re-enables.
pub(super) fn save(
    state: &Path,
    definition: &EnvironmentConfig,
    deployed: bool,
    enabled: Option<bool>,
) -> Result<Entry> {
    let mut db = Connection::open(state.join("environments.sqlite3")).map_err(sql)?;
    db.busy_timeout(Duration::from_secs(5)).map_err(sql)?;
    db.execute_batch("PRAGMA journal_mode=WAL;").map_err(sql)?;
    let tx = db.transaction().map_err(sql)?;
    let version: u64 = tx
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(sql)?;
    if version == 0 {
        tx.execute_batch(
            "CREATE TABLE environments (
            backend_id TEXT NOT NULL, id TEXT NOT NULL, version TEXT NOT NULL,
            manifest_sha256 TEXT NOT NULL UNIQUE, definition TEXT NOT NULL,
            enabled INTEGER NOT NULL, deployed INTEGER NOT NULL,
            PRIMARY KEY(backend_id,id,version)
        ); PRAGMA user_version=1;",
        )
        .map_err(sql)?;
    } else if version != 1 {
        return Err(io::Error::other("unsupported environment registry schema version").into());
    }
    let reference = definition.reference()?;
    let existing = tx.query_row(
        "SELECT definition,enabled,deployed FROM environments WHERE backend_id=?1 AND id=?2 AND version=?3",
        params![definition.backend_id(),reference.id,reference.version], decode,
    ).optional().map_err(sql)?.map(entry).transpose()?;
    if existing
        .as_ref()
        .is_some_and(|e| e.definition != *definition)
    {
        return Err(conflict());
    }
    let enabled = enabled.unwrap_or_else(|| existing.as_ref().is_none_or(|e| e.enabled));
    let deployed = deployed || existing.as_ref().is_some_and(|e| e.deployed);
    tx.execute(
        "INSERT INTO environments(backend_id,id,version,manifest_sha256,definition,enabled,deployed)
        VALUES(?1,?2,?3,?4,?5,?6,?7) ON CONFLICT(backend_id,id,version) DO UPDATE SET enabled=excluded.enabled,deployed=excluded.deployed",
        params![definition.backend_id(),reference.id,reference.version,reference.manifest_sha256,serde_json::to_string(definition)?,enabled,deployed],
    ).map_err(sql)?;
    tx.commit().map_err(sql)?;
    Ok(Entry {
        definition: definition.clone(),
        enabled,
        deployed,
    })
}
