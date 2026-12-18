//! Explicit one-way source cut. Destination commit and source closure are two
//! transactions; a retained digest/receipt makes the gap recoverable.
use crate::store::{
    decode, initialize, json, now_ms, sqlite_config, validate_owner, ControlError, Result,
};
use aros_execution::LocalExecutor;
use aros_protocol::Scope;
use aros_storage::{params, BackendConfig, Connection, OptionalExtension, Sql, StoreConfig};
use rusqlite::OptionalExtension as SqliteOptional;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, path::Path, time::Duration};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MigrationReceipt {
    pub namespace: String,
    pub source_sha256: String,
    pub rows: BTreeMap<String, u64>,
    pub execution_owner_id: String,
    pub source_cut_at_ms: u64,
    pub already_applied: bool,
}

const TABLES: [(&str,&str);5] = [
    ("control_commands","SELECT command_id,request,result FROM control_commands ORDER BY command_id"),
    ("schedules","SELECT id,snapshot,next_due_ms,enabled FROM schedules ORDER BY id"),
    ("schedule_firings","SELECT seq,id,schedule_id,snapshot,state,retry_at_ms,lease_until_ms FROM schedule_firings ORDER BY seq"),
    ("agent_loops","SELECT id,record FROM agent_loops ORDER BY id"),
    ("loop_inputs","SELECT sequence,id,loop_id,state,record FROM loop_inputs ORDER BY sequence"),
];

fn table_exists(db: &rusqlite::Connection, name: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
        [name],
        |row| row.get(0),
    )?)
}
fn source_marker(db: &rusqlite::Connection) -> Result<Option<MigrationReceipt>> {
    if !table_exists(db, "control_storage_migration")? {
        return Ok(None);
    }
    db.query_row(
        "SELECT receipt FROM control_storage_migration WHERE id=1",
        [],
        |row| row.get::<_, String>(0),
    )
    .optional()?
    .map(decode)
    .transpose()
}
fn target_marker(db: &Connection) -> Result<Option<MigrationReceipt>> {
    db.query_row(
        Sql::new(
            "control_migration_receipt",
            "SELECT receipt FROM control_storage_migration WHERE id=1",
            "SELECT receipt FROM control_storage_migration WHERE id=1",
        ),
        [],
        |row| row.get::<_, String>(0),
    )
    .optional()?
    .map(decode)
    .transpose()
}

pub(crate) fn check_source(
    path: &Path,
    owner: &Scope,
    config: &StoreConfig,
    target: &Connection,
) -> Result<()> {
    if !path.exists() {
        return Ok(());
    }
    let source =
        rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    source.busy_timeout(Duration::from_secs(5))?;
    if table_exists(&source, "control_owner")? {
        let saved: Scope = decode(source.query_row(
            "SELECT scope FROM control_owner WHERE id=1",
            [],
            |row| row.get(0),
        )?)?;
        if saved != *owner {
            return Err(ControlError::Scope);
        }
    }
    if let Some(marker) = source_marker(&source)? {
        let saved = target_marker(target)?;
        if marker.namespace == config.namespace
            && saved
                .as_ref()
                .is_some_and(|value| value.source_sha256 == marker.source_sha256)
        {
            return Ok(());
        }
        return Err(ControlError::Conflict("Control migration source is bound to a different or missing PostgreSQL destination receipt".into()));
    }
    for (table, _) in TABLES {
        if table_exists(&source, table)?
            && source.query_row(
                &format!("SELECT EXISTS(SELECT 1 FROM {table} LIMIT 1)"),
                [],
                |row| row.get::<_, bool>(0),
            )?
        {
            return Err(ControlError::Conflict("existing Control SQLite state requires explicit migrate-state before PostgreSQL can be opened".into()));
        }
    }
    Ok(())
}

fn bind_legacy(source: &rusqlite::Connection, executor_id: &str) -> Result<()> {
    let mut after = String::new();
    loop {
        let rows = {
            let mut statement=source.prepare("SELECT id,record FROM agent_loops WHERE id>?1 AND json_extract(record,'$.executor_id') IS NULL ORDER BY id LIMIT 100")?;
            let rows = statement
                .query_map([&after], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            rows
        };
        if rows.is_empty() {
            return Ok(());
        }
        for (id, raw) in rows {
            let mut record: serde_json::Value = serde_json::from_str(&raw)?;
            record["executor_id"] = executor_id.into();
            source.execute(
                "UPDATE agent_loops SET record=?2 WHERE id=?1",
                rusqlite::params![id, json(&record)?],
            )?;
            after = id;
        }
    }
}

fn visit_rows(
    source: &rusqlite::Connection,
    query: &str,
    mut visit: impl FnMut(Vec<aros_storage::Cell>) -> Result<()>,
) -> Result<u64> {
    let mut statement = source.prepare(query)?;
    let width = statement.column_count();
    let mut rows = statement.query([])?;
    let mut count = 0;
    while let Some(row) = rows.next()? {
        let cells = (0..width)
            .map(|column| row.get(column))
            .collect::<std::result::Result<Vec<aros_storage::Cell>, _>>()?;
        visit(cells)?;
        count += 1;
    }
    Ok(count)
}

fn hash_cells(digest: &mut Sha256, cells: &[aros_storage::Cell]) -> Result<()> {
    let values = cells
        .iter()
        .map(|cell| match cell {
            aros_storage::Cell::Null => serde_json::Value::Null,
            aros_storage::Cell::Integer(value) => serde_json::json!(value),
            aros_storage::Cell::Text(value) => serde_json::json!(value),
            _ => unreachable!("control tables contain only integer/text/null columns"),
        })
        .collect::<Vec<_>>();
    digest.update(json(&values)?.as_bytes());
    digest.update(b"\n");
    Ok(())
}

/// Import all Control records from a locked SQLite source into an empty PG
/// domain, preserving sequences, receipts, leases and native continuation. The
/// config is the tenant's base namespace; this function adds `_control` once.
pub fn migrate_sqlite_to_postgres(
    source: impl AsRef<Path>,
    owner: Scope,
    config: StoreConfig,
    executor: &LocalExecutor,
) -> Result<MigrationReceipt> {
    validate_owner(&owner)?;
    if !matches!(config.backend, BackendConfig::Postgres(_)) {
        return Err(ControlError::Invalid(
            "Control migration requires a PostgreSQL destination".into(),
        ));
    }
    let config = config.domain("control");
    let path = source.as_ref();
    if let Some(parent) = path.parent().filter(|path| !path.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    // Initialize legacy empty/missing domains without starting workers. This
    // helper deliberately bypasses the normal closed-source admission check.
    drop(initialize(path, &owner, &sqlite_config())?);
    let mut source = rusqlite::Connection::open(path)?;
    source.busy_timeout(Duration::from_secs(5))?;
    let source = source.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let mut target = initialize(path, &owner, &config)?;
    if let Some(mut receipt) = source_marker(&source)? {
        let target = target_marker(&target)?;
        if receipt.namespace != config.namespace
            || target
                .as_ref()
                .is_none_or(|saved| saved.source_sha256 != receipt.source_sha256)
        {
            return Err(ControlError::Conflict(
                "Control source already migrated to a different destination".into(),
            ));
        }
        receipt.already_applied = true;
        return Ok(receipt);
    }
    let executor_id = executor.identity()?;
    bind_legacy(&source, &executor_id)?;
    let mut digest = Sha256::new();
    digest.update(json(&owner)?.as_bytes());
    let mut counts = BTreeMap::new();
    for (table, query) in TABLES {
        digest.update(table.as_bytes());
        digest.update(b"\n");
        counts.insert(
            table.into(),
            visit_rows(&source, query, |cells| hash_cells(&mut digest, &cells))?,
        );
    }
    let sequences: Vec<(String, i64)> = {
        let mut statement=source.prepare("SELECT name,seq FROM sqlite_sequence WHERE name IN ('schedule_firings','loop_inputs') ORDER BY name")?;
        let rows = statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        rows
    };
    digest.update(json(&sequences)?.as_bytes());
    let source_sha256 = format!("{:x}", digest.finalize());
    let tx = crate::store::write_transaction(&mut target)?;
    let mut receipt = if let Some(mut saved) = target_marker(&tx)? {
        if saved.source_sha256 != source_sha256 {
            return Err(ControlError::Conflict("Control destination contains a different source cut; source changed after the destination commit".into()));
        }
        saved.already_applied = true;
        saved
    } else {
        let rows:i64=tx.query_row(Sql::new("control_target_empty","","SELECT (SELECT COUNT(*) FROM control_commands)+(SELECT COUNT(*) FROM schedules)+(SELECT COUNT(*) FROM schedule_firings)+(SELECT COUNT(*) FROM agent_loops)+(SELECT COUNT(*) FROM loop_inputs)"),[],|row|row.get(0))?;
        if rows != 0 {
            return Err(ControlError::Conflict(
                "Control migration destination already contains non-imported state".into(),
            ));
        }
        for (table, query) in TABLES {
            let insert=match table {
                "control_commands"=>"INSERT INTO control_commands(command_id,request,result) VALUES($1,$2,$3)",
                "schedules"=>"INSERT INTO schedules(id,snapshot,next_due_ms,enabled) VALUES($1,$2,$3,$4)",
                "schedule_firings"=>"INSERT INTO schedule_firings(seq,id,schedule_id,snapshot,state,retry_at_ms,lease_until_ms) VALUES($1,$2,$3,$4,$5,$6,$7)",
                "agent_loops"=>"INSERT INTO agent_loops(id,record) VALUES($1,$2)",
                "loop_inputs"=>"INSERT INTO loop_inputs(sequence,id,loop_id,state,record) VALUES($1,$2,$3,$4,$5)",
                _=>unreachable!(),
            };
            visit_rows(&source, query, |cells| {
                tx.execute(Sql::new("control_import_row", "", insert), cells)?;
                Ok(())
            })?;
        }
        for (table, sequence) in &sequences {
            let sequence_name = if table == "loop_inputs" {
                "loop_inputs_sequence_seq"
            } else {
                "schedule_firings_seq_seq"
            };
            let _: i64 = tx.query_row(
                Sql::new(
                    "control_import_sequence",
                    "",
                    "SELECT setval($1::text::regclass,$2,$3)",
                ),
                params![sequence_name, (*sequence).max(1), *sequence > 0],
                |row| row.get(0),
            )?;
        }
        let receipt = MigrationReceipt {
            namespace: config.namespace.clone(),
            source_sha256,
            rows: counts,
            execution_owner_id: executor_id,
            source_cut_at_ms: now_ms(),
            already_applied: false,
        };
        tx.execute(
            Sql::new(
                "control_import_receipt",
                "",
                "INSERT INTO control_storage_migration VALUES(1,$1,$2,$3)",
            ),
            params![receipt.namespace, receipt.source_sha256, json(&receipt)?],
        )?;
        receipt
    };
    tx.commit()?;
    // If this write/commit fails, the next explicit call recognizes the PG
    // receipt and finishes source closure without reinserting domain records.
    source.execute(
        "INSERT INTO control_storage_migration VALUES(1,?1,?2,?3)",
        rusqlite::params![receipt.namespace, receipt.source_sha256, json(&receipt)?],
    )?;
    source.commit()?;
    receipt.namespace = config.namespace;
    Ok(receipt)
}
