//! Offline, one-way transfer of this owner's relational ledger. A source marker
//! fences the old SQLite entry before destination commit. It is also the crash
//! recovery receipt: retry verifies the committed PG receipt, never reimports.
use crate::{Harness, HarnessError, Result};
use aros_execution::LocalExecutor;
use aros_storage::{BackendConfig, Cell, Connection, OptionalExtension, Sql, StoreConfig};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessMigrationReceipt {
    pub schema_version: u32,
    pub namespace: String,
    /// SHA-256 of the SQLite snapshot's typed relational rows, including order.
    /// Unlike hashing only the main file, this includes committed WAL content.
    pub source_sha256: String,
    pub rows: BTreeMap<String, u64>,
    pub completed_at: String,
}

#[derive(Serialize, Deserialize)]
struct Binding {
    schema_version: u32,
    namespace: String,
    executor_id: String,
    ledger_id: String,
    state: String,
    source_sha256: Option<String>,
}
fn marker(path: &Path) -> PathBuf {
    path.with_extension("postgres.json")
}
fn read_binding(path: &Path) -> Result<Option<Binding>> {
    match std::fs::read(marker(path)) {
        Ok(data) => {
            let binding: Binding = serde_json::from_slice(&data)?;
            if binding.schema_version != 1 {
                return Err(HarnessError::Configuration(
                    "unsupported Harness storage binding version".into(),
                ));
            }
            Ok(Some(binding))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}
fn save_binding(path: &Path, binding: &Binding) -> Result<()> {
    let target = marker(path);
    let temporary = target.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temporary)?;
    file.write_all(&serde_json::to_vec_pretty(binding)?)?;
    file.sync_all()?;
    drop(file);
    // Windows rename cannot replace an existing file. Persisting the intent
    // first remains the fence even if final replacement is interrupted.
    #[cfg(windows)]
    if target.exists() {
        replace_windows(&temporary, &target)?;
    } else {
        std::fs::rename(&temporary, &target)?;
    }
    #[cfg(not(windows))]
    std::fs::rename(&temporary, &target)?;
    #[cfg(unix)]
    File::open(
        target
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new(".")),
    )?
    .sync_all()?;
    Ok(())
}
#[cfg(windows)]
fn replace_windows(source: &Path, target: &Path) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
    };
    let source: Vec<u16> = source.as_os_str().encode_wide().chain(Some(0)).collect();
    let target: Vec<u16> = target.as_os_str().encode_wide().chain(Some(0)).collect();
    if unsafe {
        MoveFileExW(
            source.as_ptr(),
            target.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}
fn sqlite(path: &Path) -> Result<rusqlite::Connection> {
    let db = rusqlite::Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    db.busy_timeout(std::time::Duration::from_secs(5))?;
    Ok(db)
}
fn source_has_data(path: &Path) -> Result<bool> {
    if !path.exists() {
        return Ok(false);
    }
    let db = sqlite(path)?;
    for table in TABLES {
        if table.name == "harness_meta" || !has_table(&db, table.name)? {
            continue;
        }
        if db.query_row(
            &format!("SELECT EXISTS(SELECT 1 FROM {})", table.name),
            [],
            |r| r.get::<_, bool>(0),
        )? {
            return Ok(true);
        }
    }
    Ok(false)
}
fn same_binding(binding: &Binding, config: &StoreConfig, executor: &str) -> Result<()> {
    if binding.namespace != config.namespace || binding.executor_id != executor {
        return Err(HarnessError::Configuration(
            "Harness storage binding differs from the selected namespace or execution ledger"
                .into(),
        ));
    }
    Ok(())
}
pub(super) fn check_binding(
    path: &Path,
    config: &StoreConfig,
    executor: Option<&str>,
) -> Result<()> {
    let binding = read_binding(path)?;
    if matches!(config.backend, BackendConfig::Sqlite) {
        if binding.is_some() {
            return Err(HarnessError::Configuration("Harness SQLite authority was transferred to PostgreSQL; use that storage configuration or finish migrate-state".into()));
        }
        return Ok(());
    }
    if let Some(binding) = &binding {
        same_binding(binding, config, executor.unwrap_or_default())?;
        if binding.state != "active" {
            return Err(HarnessError::Configuration(
                "Harness migration is pending; rerun migrate-state to verify its committed receipt"
                    .into(),
            ));
        }
    }
    if source_has_data(path)?
        && binding
            .as_ref()
            .and_then(|v| v.source_sha256.as_ref())
            .is_none()
    {
        return Err(HarnessError::Configuration("Harness SQLite contains state; stop its owner and run migrate-state before selecting PostgreSQL".into()));
    }
    Ok(())
}
const MIGRATION_RECEIPT: Sql<'static> = Sql::new(
    "Harness migration receipt",
    "SELECT value FROM harness_meta WHERE key='sqlite_migration'",
    "SELECT value FROM harness_meta WHERE key='sqlite_migration'",
);
fn receipt(db: &Connection) -> Result<Option<HarnessMigrationReceipt>> {
    db.query_row(MIGRATION_RECEIPT, [], |row| row.get::<_, String>(0))
        .optional()?
        .map(|value| serde_json::from_str(&value).map_err(Into::into))
        .transpose()
}
fn ledger_id(db: &Connection) -> Result<String> {
    let previous: Option<String> = db
        .query_row(
            Sql::new(
                "Harness ledger identity",
                "",
                "SELECT value FROM harness_meta WHERE key='ledger_id'",
            ),
            [],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(id) = previous {
        return Ok(id);
    }
    let id = uuid::Uuid::new_v4().to_string();
    db.execute(
        Sql::new(
            "create Harness ledger identity",
            "",
            "INSERT INTO harness_meta(key,value) VALUES('ledger_id',$1)",
        ),
        [&id],
    )?;
    Ok(id)
}
fn verify_ledger(binding: &Binding, ledger: &str) -> Result<()> {
    if binding.ledger_id != ledger {
        return Err(HarnessError::Configuration("PostgreSQL connection resolves to a different Harness ledger; preserve the original destination and binding".into()));
    }
    Ok(())
}
pub(super) fn complete_binding(
    path: &Path,
    db: &Connection,
    config: &StoreConfig,
    executor: &str,
) -> Result<()> {
    let ledger_id = ledger_id(db)?;
    if let Some(binding) = read_binding(path)? {
        verify_ledger(&binding, &ledger_id)?;
        if let Some(source) = &binding.source_sha256 {
            if receipt(db)?.as_ref().is_none_or(|value| {
                value.source_sha256 != *source || value.namespace != config.namespace
            }) {
                return Err(HarnessError::Configuration(
                    "PostgreSQL Harness has no matching committed migration receipt".into(),
                ));
            }
        }
    } else {
        save_binding(
            path,
            &Binding {
                schema_version: 1,
                namespace: config.namespace.clone(),
                executor_id: executor.into(),
                ledger_id,
                state: "active".into(),
                source_sha256: None,
            },
        )?;
    }
    Ok(())
}

impl Harness {
    /// Transfer an offline SQLite ledger into an empty PostgreSQL namespace.
    /// Local execution/MCP/credential files stay at their existing paths.
    pub fn migrate_sqlite_to_postgres(
        source: impl AsRef<Path>,
        executor: &LocalExecutor,
        config: &StoreConfig,
    ) -> Result<HarnessMigrationReceipt> {
        let source = source.as_ref();
        let BackendConfig::Postgres(_) = &config.backend else {
            return Err(HarnessError::Configuration(
                "Harness migration requires PostgreSQL destination storage".into(),
            ));
        };
        let config = config.domain("harness");
        let _source_owner = super::lock_owner(source)?;
        let executor_id = executor
            .identity()
            .map_err(|error| HarnessError::Execution(error.to_string()))?;
        let existing_binding = read_binding(source)?;
        if let Some(binding) = &existing_binding {
            same_binding(binding, &config, &executor_id)?;
        }
        let mut input = sqlite(source)?;
        let snapshot = input.transaction()?;
        let version: String = snapshot.query_row(
            "SELECT value FROM harness_meta WHERE key='schema_version'",
            [],
            |row| row.get(0),
        )?;
        if !matches!(version.as_str(),"1"|"2"|"3"|"4"|"5"|"6"|"7") {
            return Err(HarnessError::Configuration(format!(
                "unsupported source Harness schema {version}"
            )));
        }
        let source_tables = snapshot
            .prepare(
                "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'",
            )?
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        if source_tables
            .iter()
            .any(|name| name != "run_directory" && !TABLES.iter().any(|table| table.name == name))
        {
            return Err(HarnessError::Configuration("source Harness contains tables without a migration mapping; no state was transferred".into()));
        }
        let (source_sha256, rows) = fingerprint(&snapshot)?;
        if existing_binding
            .as_ref()
            .and_then(|v| v.source_sha256.as_ref())
            .is_some_and(|old| *old != source_sha256)
        {
            return Err(HarnessError::Configuration("SQLite changed after migration intent; preserve both ledgers for explicit reconciliation".into()));
        }
        let mut output = Connection::open(source, &config)?;
        output
            .acquire_owner(0x61726f735f686172)
            .map_err(|error| match error {
                aros_storage::Error::AlreadyOwned => HarnessError::AlreadyOpen,
                other => other.into(),
            })?;
        // Pin an empty namespace identity before the import transaction. A
        // changed connection reference cannot turn an ambiguous commit into an
        // import against a different, empty database.
        output.execute_batch(super::queries::BASE_SCHEMA)?;
        let ledger_id = ledger_id(&output)?;
        if let Some(binding) = &existing_binding {
            verify_ledger(binding, &ledger_id)?;
        }
        // All imported rows and their receipt commit together. A lost reply
        // keeps the source intent and requires the same destination on retry.
        let tx = output.transaction()?;
        initialize_empty(&tx)?;
        super::bind_executor(&tx, &executor_id)?;
        if let Some(saved) = receipt(&tx)? {
            if saved.namespace != config.namespace || saved.source_sha256 != source_sha256 {
                return Err(HarnessError::Conflict(
                    "PostgreSQL Harness was migrated from a different source snapshot".into(),
                ));
            }
            tx.commit()?;
            save_binding(
                source,
                &Binding {
                    schema_version: 1,
                    namespace: config.namespace,
                    executor_id,
                    ledger_id,
                    state: "active".into(),
                    source_sha256: Some(source_sha256),
                },
            )?;
            return Ok(saved);
        }
        for table in TABLES.iter().filter(|t| t.name != "harness_meta") {
            let count: i64 = tx.query_row(
                Sql::new(
                    "empty migration destination",
                    "",
                    &format!("SELECT COUNT(*) FROM {}", table.name),
                ),
                [],
                |row| row.get(0),
            )?;
            if count != 0 {
                return Err(HarnessError::Conflict("PostgreSQL Harness destination already contains state; migration will not overwrite it".into()));
            }
        }
        save_binding(
            source,
            &Binding {
                schema_version: 1,
                namespace: config.namespace.clone(),
                executor_id: executor_id.clone(),
                ledger_id: ledger_id.clone(),
                state: "pending".into(),
                source_sha256: Some(source_sha256.clone()),
            },
        )?;
        // No SQLite writes are allowed after this point, even if the network
        // fails with an ambiguous COMMIT outcome.
        for table in TABLES {
            copy_table(&snapshot, &tx, table)?;
        }
        super::context::upgrade(&tx)?;
        super::content_index::upgrade(&tx, true)?;
        super::directory::initialize(&tx)?;
        restore_sequences(&snapshot, &tx)?;
        super::bind_executor(&tx, &executor_id)?;
        let saved = HarnessMigrationReceipt {
            schema_version: 1,
            namespace: config.namespace.clone(),
            source_sha256: source_sha256.clone(),
            rows,
            completed_at: super::now(),
        };
        tx.execute(
            Sql::new(
                "record Harness migration",
                "",
                "INSERT INTO harness_meta(key,value) VALUES('sqlite_migration',$1)",
            ),
            [serde_json::to_string(&saved)?],
        )?;
        tx.commit()?;
        save_binding(
            source,
            &Binding {
                schema_version: 1,
                namespace: config.namespace,
                executor_id,
                ledger_id,
                state: "active".into(),
                source_sha256: Some(source_sha256),
            },
        )?;
        Ok(saved)
    }
}

fn initialize_empty(db: &Connection) -> Result<()> {
    db.execute_batch(super::queries::BASE_SCHEMA)?;
    db.execute_batch(super::queries::JOB_SCHEMA)?;
    super::content_index::add_columns(db)?;
    for sql in [
        crate::import::queries::SCHEMA,
        super::queries::BUDGET_SCHEMA,
        super::queries::COST_SCHEMA,
        super::queries::CONTEXT_SCHEMA,
        super::directory::OWNERS_SCHEMA,
        crate::purge::SCHEMA,
    ] {
        db.execute_batch(sql)?;
    }
    crate::budgets::initialize(db)?;
    crate::purge::initialize(db)?;
    crate::domain_control::initialize(db)?;
    Ok(())
}
#[derive(Clone, Copy)]
struct Table {
    name: &'static str,
    columns: &'static str,
    order: &'static str,
    row_order: bool,
}
macro_rules! table {
    ($name:literal,$cols:literal,$order:literal) => {
        Table {
            name: $name,
            columns: $cols,
            order: $order,
            row_order: false,
        }
    };
    ($name:literal,$cols:literal,$order:literal, ordered) => {
        Table {
            name: $name,
            columns: $cols,
            order: $order,
            row_order: true,
        }
    };
}
// Explicit domain tables, columns and source ordering. No caller-supplied SQL,
// and no dialect substitution: import is a typed row transfer into native DDL.
const TABLES: &[Table] = &[
    table!("harness_meta", "key,value", "key"),
    table!("runs", "run_id,snapshot", "rowid", ordered),
    table!("research_run_bindings", "run_id,owner", "run_id"),
    table!("run_contexts", "run_id,kind,body", "run_id,kind"),
    table!("run_messages", "run_id,ordinal,body,index_data", "run_id,ordinal"),
    table!("run_imports", "source_id,source_sha256,run_id,payload,snapshot", "source_id"),
    table!("imported_attempt_usage", "attempt_id,run_id,source_id,source_attempt_id,status,input_tokens,output_tokens,total_tokens,payload,projection", "attempt_id"),
    table!("run_domains", "domain_key,state,revision,interruption", "domain_key"),
    table!(
        "run_domain_commands",
        "command_id,request,response",
        "command_id"
    ),
    table!("run_domain_pauses", "run_id,prior", "run_id"),
    table!(
        "command_receipts",
        "command_id,request,snapshot,index_data",
        "command_id"
    ),
    table!("events", "run_id,seq,event,index_data", "run_id,seq"),
    table!(
        "turns",
        "turn_id,run_id,ordinal,status,request,response,usage",
        "run_id,ordinal"
    ),
    table!("model_operations", "operation_key,request,budget_group_id,index_data", "operation_key"),
    table!(
        "model_attempts",
        "attempt_id,turn_id,status,started_at,finished_at,response,error,request,operation_key",
        "rowid",
        ordered
    ),
    table!("attempt_models", "attempt_id,config", "attempt_id"),
    table!(
        "tool_calls",
        "tool_call_id,run_id,turn_id,position,call,execution_id,status,result,index_data",
        "rowid",
        ordered
    ),
    table!(
        "inputs",
        "message_id,run_id,message,applied,ordinal",
        "run_id,ordinal,message_id"
    ),
    table!(
        "budget_groups",
        "group_id,scope,max_total_tokens,revision",
        "group_id"
    ),
    table!("budget_session_owners", "group_id,session_id", "group_id"),
    table!("run_budget_groups", "run_id,group_id", "run_id"),
    table!("run_closing_reservations", "run_id,context_version,model,remaining_tokens", "run_id"),
    table!("retired_run_usage", "run_id,scope,group_id,usage,costs,provisional_tokens", "run_id"),
    table!(
        "budget_commands",
        "command_id,request,response",
        "command_id"
    ),
    table!(
        "attempt_usage",
        "attempt_id,run_id,input_tokens,output_tokens,total_tokens,usage_source,estimated_total_tokens",
        "attempt_id"
    ),
    table!(
        "attempt_costs",
        "attempt_id,run_id,projection,reference_usage",
        "rowid",
        ordered
    ),
    table!(
        "context_archives",
        "run_id,context_version,turn_boundary,archive",
        "run_id,context_version"
    ),
    table!(
        "job_watches",
        "execution_id,run_id,tool_call_id",
        "execution_id"
    ),
    table!(
        "job_results",
        "sequence,delivery_id,execution_id,payload,index_data",
        "sequence"
    ),
    table!(
        "job_delivery_commands",
        "command_id,request,response,index_data",
        "command_id"
    ),
];
fn has_table(db: &rusqlite::Connection, name: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
        [name],
        |row| row.get(0),
    )?)
}
fn source_definition(db: &rusqlite::Connection, table: &Table) -> Result<Table> {
    let previous = match table.name {
        "run_messages" => Some(("index_data", "run_id,ordinal,body")),
        "events" => Some(("index_data", "run_id,seq,event")),
        "command_receipts" => Some(("index_data", "command_id,request,snapshot")),
        "tool_calls" => Some(("index_data", "tool_call_id,run_id,turn_id,position,call,execution_id,status,result")),
        "job_results" => Some(("index_data", "sequence,delivery_id,execution_id,payload")),
        "model_operations" => Some(("index_data", "operation_key,request,budget_group_id")),
        "job_delivery_commands" => Some(("index_data", "command_id,request,response")),
        "attempt_usage" => Some(("estimated_total_tokens", "attempt_id,run_id,input_tokens,output_tokens,total_tokens,usage_source")),
        "attempt_costs" => Some(("reference_usage", "attempt_id,run_id,projection")),
        "retired_run_usage" => Some(("provisional_tokens", "run_id,scope,group_id,usage,costs")),
        _ => None,
    };
    if let Some((column, columns)) = previous {
        if !db.query_row(&format!("SELECT EXISTS(SELECT 1 FROM pragma_table_info('{}') WHERE name=?1)", table.name),
            [column], |row| row.get::<_, bool>(0))? {
            return Ok(Table { columns, ..*table });
        }
    }
    if table.name == "run_domains" && !db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('run_domains') WHERE name='interruption')",
        [], |row| row.get::<_, bool>(0),
    )? {
        // Retain pre-field source fingerprints and their committed transfer receipt.
        return Ok(Table { columns: "domain_key,state,revision", ..*table });
    }
    Ok(*table)
}

fn select_source(db: &rusqlite::Connection, table: &Table) -> Result<Option<String>> {
    if !has_table(db, table.name)? {
        return Ok(None);
    }
    let columns = db
        .prepare(&format!("PRAGMA table_info({})", table.name))?
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    if columns
        .iter()
        .any(|name| !table.columns.split(',').any(|column| column == name))
    {
        return Err(HarnessError::Configuration(format!(
            "source Harness table {} contains columns without a migration mapping",
            table.name
        )));
    }
    let mut selected = Vec::new();
    for column in table.columns.split(',') {
        if columns.iter().any(|name| name == column) {
            selected.push(column);
        } else if (table.name == "model_attempts" && matches!(column,"request"|"operation_key"))
            || (table.name == "attempt_usage" && column == "usage_source")
        {
            selected.push("NULL");
        } else {
            return Err(HarnessError::Configuration(format!(
                "source Harness table {} is missing column {column}",
                table.name
            )));
        }
    }
    if table.row_order {
        selected.push("rowid");
    }
    Ok(Some(format!(
        "SELECT {} FROM {} ORDER BY {}",
        selected.join(","),
        table.name,
        table.order
    )))
}
fn hash_bytes(hash: &mut Sha256, bytes: &[u8]) {
    hash.update((bytes.len() as u64).to_le_bytes());
    hash.update(bytes);
}
fn fingerprint(db: &rusqlite::Connection) -> Result<(String, BTreeMap<String, u64>)> {
    let mut hash = Sha256::new();
    hash.update(b"aros-harness-relational-source-v1");
    let mut counts = BTreeMap::new();
    for table in TABLES {
        // Already-transferred older SQLite ledgers retain their original receipt.
        if matches!(table.name,"budget_session_owners"|"run_contexts"|"run_messages"|"research_run_bindings"|"run_closing_reservations") && !has_table(db, table.name)? {
            continue;
        }
        let table = source_definition(db, table)?;
        hash_bytes(&mut hash, table.name.as_bytes());
        hash_bytes(&mut hash, table.columns.as_bytes());
        let mut count = 0_u64;
        if let Some(select) = select_source(db, &table)? {
            let mut query = db.prepare(&select)?;
            let width = query.column_count();
            let mut rows = query.query([])?;
            while let Some(row) = rows.next()? {
                hash.update(b"row");
                for column in 0..width {
                    match row.get::<_, Cell>(column)? {
                        Cell::Null => hash.update(b"n"),
                        Cell::Integer(value) => {
                            hash.update(b"i");
                            hash.update(value.to_le_bytes());
                        }
                        Cell::Real(value) => {
                            hash.update(b"r");
                            hash.update(value.to_bits().to_le_bytes());
                        }
                        Cell::Text(value) => {
                            hash.update(b"t");
                            hash_bytes(&mut hash, value.as_bytes());
                        }
                        Cell::Blob(value) => {
                            hash.update(b"b");
                            hash_bytes(&mut hash, &value);
                        }
                    }
                }
                count += 1;
            }
        }
        hash.update(count.to_le_bytes());
        counts.insert(table.name.into(), count);
    }
    // AUTOINCREMENT can be ahead of max(sequence) after ignored inserts.
    let sequence = source_job_sequence(db)?;
    hash.update(sequence.to_le_bytes());
    Ok((format!("{:x}", hash.finalize()), counts))
}
fn copy_table(
    source: &rusqlite::Connection,
    destination: &Connection,
    table: &Table,
) -> Result<()> {
    let table = source_definition(source, table)?;
    let Some(select) = select_source(source, &table)? else {
        return Ok(());
    };
    let mut query = source.prepare(&select)?;
    let width = query.column_count();
    let mut rows = query.query([])?;
    let columns = if table.row_order {
        format!("{},row_order", table.columns)
    } else {
        table.columns.into()
    };
    let mut batch = Vec::new();
    while let Some(row) = rows.next()? {
        for column in 0..width {
            batch.push(row.get::<_, Cell>(column)?);
        }
        if batch.len() >= width * 64 {
            insert_batch(
                destination,
                &table,
                &columns,
                width,
                std::mem::take(&mut batch),
            )?;
        }
    }
    if !batch.is_empty() {
        insert_batch(destination, &table, &columns, width, batch)?;
    }
    Ok(())
}
fn insert_batch(
    db: &Connection,
    table: &Table,
    columns: &str,
    width: usize,
    values: Vec<Cell>,
) -> Result<()> {
    let values_sql = (0..values.len() / width)
        .map(|row| {
            format!(
                "({})",
                (1..=width)
                    .map(|col| format!("${}", row * width + col))
                    .collect::<Vec<_>>()
                    .join(",")
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    let conflict = if table.name == "harness_meta" {
        " ON CONFLICT(key) DO UPDATE SET value=excluded.value"
    } else {
        ""
    };
    db.execute(
        Sql::new(
            "import Harness rows",
            "",
            &format!(
                "INSERT INTO {}({columns}) VALUES {values_sql}{conflict}",
                table.name
            ),
        ),
        values,
    )?;
    Ok(())
}
fn source_job_sequence(db: &rusqlite::Connection) -> Result<i64> {
    if !has_table(db, "sqlite_sequence")? {
        return Ok(0);
    }
    Ok(db.query_row(
        "SELECT COALESCE(MAX(seq),0) FROM sqlite_sequence WHERE name='job_results'",
        [],
        |row| row.get(0),
    )?)
}
fn restore_sequences(source: &rusqlite::Connection, destination: &Connection) -> Result<()> {
    for (table, column, minimum) in [
        ("runs", "row_order", 0),
        ("model_attempts", "row_order", 0),
        ("tool_calls", "row_order", 0),
        ("attempt_costs", "row_order", 0),
        ("job_results", "sequence", source_job_sequence(source)?),
    ] {
        destination.query_row(Sql::new("restore Harness sequence","",&format!("SELECT setval(pg_get_serial_sequence('{table}','{column}'),GREATEST(COALESCE(MAX({column}),0),$1::bigint,1),GREATEST(COALESCE(MAX({column}),0),$1::bigint)>0) FROM {table}")),[minimum],|row|row.get::<_,i64>(0))?;
    }
    Ok(())
}
