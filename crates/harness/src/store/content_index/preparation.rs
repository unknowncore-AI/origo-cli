use crate::{Harness, HarnessError, HarnessStoreConfig, Result};
use aros_storage::{BackendConfig, Cell, Connection, OptionalExtension, Sql};
use serde::Serialize;
use serde_json::json;

const PREPARATION_OWNER: i64 = 0x61726f735f696478;
const BATCH_ROWS: usize = 256;
const STARTUP_BATCHES: usize = 16;

#[derive(Clone, Debug, Serialize)]
pub struct ContentIndexProgress {
    pub phase: String,
    pub table: Option<String>,
    pub rows_indexed: u64,
    pub pending_rows: u64,
}

#[derive(Clone, Copy)]
struct Table {
    name: &'static str,
    key: &'static str,
    ordinal: Option<&'static str>,
    body: &'static str,
    result: Option<&'static str>,
    metadata_version: u32,
}

struct Position {
    key: String,
    ordinal: i64,
}

const TABLES: [Table; 7] = [
    Table {
        name: "events",
        key: "run_id",
        ordinal: Some("seq"),
        body: "event",
        result: None,
        metadata_version: 6,
    },
    Table {
        name: "tool_calls",
        key: "tool_call_id",
        ordinal: None,
        body: "call",
        result: Some("result"),
        metadata_version: 6,
    },
    Table {
        name: "run_messages",
        key: "run_id",
        ordinal: Some("ordinal"),
        body: "body",
        result: None,
        metadata_version: 6,
    },
    Table {
        name: "command_receipts",
        key: "command_id",
        ordinal: None,
        body: "request",
        result: None,
        metadata_version: 6,
    },
    Table {
        name: "job_results",
        key: "delivery_id",
        ordinal: None,
        body: "payload",
        result: None,
        metadata_version: 7,
    },
    Table {
        name: "model_operations",
        key: "operation_key",
        ordinal: None,
        body: "request",
        result: None,
        metadata_version: 7,
    },
    Table {
        name: "job_delivery_commands",
        key: "command_id",
        ordinal: None,
        body: "response",
        result: None,
        metadata_version: 7,
    },
];

const INDEXES: [(&str, &str, &str); 5] = [
    ("events_by_kind", "events", "(run_id,(index_data::jsonb->>'kind'),seq)"),
    ("events_by_attempt", "events", "(run_id,(index_data::jsonb#>>'{data,attempt_id}'),seq) WHERE index_data::jsonb->>'kind'='model_delta'"),
    ("tools_by_name", "tool_calls", "((index_data::jsonb->>'name_json'),row_order)"),
    ("tools_statistics", "tool_calls", "(run_id,(index_data::jsonb->>'name_json'),status,((index_data::jsonb->>'is_error')::boolean))"),
    ("purge_session_commands", "command_receipts", "((index_data::jsonb#>>'{request,scope,user_id}'),(index_data::jsonb#>>'{request,scope,workspace_id}'),(index_data::jsonb#>>'{request,session_id}')) WHERE index_data::jsonb->>'op'='purge'"),
];

impl Harness {
    pub fn prepare_postgres_content_index(
        storage: &HarnessStoreConfig,
        observer: &dyn Fn(ContentIndexProgress) -> Result<()>,
    ) -> Result<()> {
        if !matches!(storage.backend, BackendConfig::Postgres(_)) {
            return Err(HarnessError::Configuration(
                "Online content index preparation requires PostgreSQL".into(),
            ));
        }
        let mut db = Connection::open("", &storage.domain("harness"))?;
        db.acquire_owner(PREPARATION_OWNER)?;
        let mut progress = ContentIndexProgress {
            phase: "prepare".into(),
            table: None,
            rows_indexed: 0,
            pending_rows: 0,
        };
        let present: bool = db.query_row(Sql::new("existing content ledger", "",
            "SELECT EXISTS(SELECT 1 FROM information_schema.tables WHERE table_schema=current_schema() AND table_name='harness_meta')"), [], |row| row.get(0))?;
        if !present {
            progress.phase = "absent".into();
            return observer(progress);
        }
        let version: String =
            db.query_row(super::super::queries::SCHEMA_VERSION, [], |row| row.get(0))?;
        if version == "7" {
            let table = TABLES.into_iter().find(|table| table.name == "run_messages")
                .expect("native messages table");
            backfill_pass(&mut db, table, &mut progress, observer)?;
            progress.phase = "current".into();
            return observer(progress);
        }
        if !matches!(version.as_str(), "5" | "6") {
            return Err(HarnessError::Configuration(format!(
                "Online content index preparation requires Harness schema 5 or 6, found {version}"
            )));
        }
        let version = if version == "5" { 5 } else { 6 };
        observer(progress.clone())?;
        db.execute_batch(Sql::new(
            "content preparation lock timeout",
            "",
            "SET lock_timeout='1s'",
        ))?;
        super::add_columns(&db)?;
        for table in TABLES
            .into_iter()
            .filter(|table| version < table.metadata_version)
        {
            install_invalidator(&mut db, table)?;
            progress.phase = "pending_index".into();
            progress.table = Some(table.name.into());
            observer(progress.clone())?;
            let keys = table.ordinal.map_or(table.key.to_string(), |ordinal| {
                format!("{},{ordinal}", table.key)
            });
            concurrent_index(
                &db,
                &pending_name(table),
                table.name,
                &format!("({keys}) WHERE index_data IS NULL"),
            )?;
            backfill_pass(&mut db, table, &mut progress, observer)?;
        }
        for (name, table, definition) in INDEXES {
            progress.phase = "index".into();
            progress.table = Some(table.into());
            observer(progress.clone())?;
            if !metadata_index(&db, name)? {
                concurrent_index(&db, &staged_name(name), table, definition)?;
            }
        }
        for table in TABLES
            .into_iter()
            .filter(|table| version < table.metadata_version)
        {
            backfill_pass(&mut db, table, &mut progress, observer)?;
        }
        for table in TABLES
            .into_iter()
            .filter(|table| version < table.metadata_version)
        {
            let limit = STARTUP_BATCHES * BATCH_ROWS;
            let pending: u64 = db.query_row(Sql::new("content preparation pending tail", "", &format!(
                "SELECT COUNT(*) FROM (SELECT 1 FROM {} WHERE index_data IS NULL LIMIT {}) pending", table.name, limit + 1)), [], |row| row.get(0))?;
            if pending > limit as u64 {
                return Err(HarnessError::Conflict(format!(
                    "Content preparation has more than {limit} pending rows in {}; repeat preparation before stopping the existing service", table.name)));
            }
            progress.pending_rows += pending;
        }
        db.execute_batch(Sql::new("content preparation ready", "",
            "INSERT INTO harness_meta(key,value) VALUES('content_index_prepared','7') ON CONFLICT(key) DO UPDATE SET value=excluded.value"))?;
        progress.phase = "ready".into();
        progress.table = None;
        observer(progress)
    }
}

fn pending_name(table: Table) -> String {
    format!("{}_content_pending", table.name)
}

fn staged_name(index: &str) -> String {
    format!("{index}_content_ready")
}

fn index_state(db: &Connection, name: &str) -> Result<Option<(bool, String)>> {
    Ok(db.query_row(Sql::new("content index state", "",
        "SELECT i.indisvalid,pg_get_indexdef(i.indexrelid) FROM pg_index i JOIN pg_class c ON c.oid=i.indexrelid JOIN pg_namespace n ON n.oid=c.relnamespace WHERE n.nspname=current_schema() AND c.relname=$1"),
        [name], |row| Ok((row.get(0)?, row.get(1)?))).optional()?)
}

fn metadata_index(db: &Connection, name: &str) -> Result<bool> {
    Ok(index_state(db, name)?
        .is_some_and(|(valid, definition)| valid && definition.contains("index_data")))
}

fn concurrent_index(db: &Connection, name: &str, table: &str, definition: &str) -> Result<()> {
    db.execute_batch(Sql::new(
        "content concurrent index lock wait",
        "",
        "SET lock_timeout=0",
    ))?;
    if let Some((valid, _)) = index_state(db, name)? {
        if valid {
            db.execute_batch(Sql::new(
                "content preparation DDL timeout",
                "",
                "SET lock_timeout='1s'",
            ))?;
            return Ok(());
        }
        db.execute_batch(Sql::new(
            "remove incomplete content index",
            "",
            &format!("DROP INDEX CONCURRENTLY {name}"),
        ))?;
    }
    db.execute_batch(Sql::new(
        "build content index online",
        "",
        &format!("CREATE INDEX CONCURRENTLY {name} ON {table}{definition}"),
    ))?;
    db.execute_batch(Sql::new(
        "content preparation DDL timeout",
        "",
        "SET lock_timeout='1s'",
    ))?;
    Ok(())
}

fn install_invalidator(db: &mut Connection, table: Table) -> Result<()> {
    let present: bool = db.query_row(Sql::new("content invalidator present", "",
        "SELECT EXISTS(SELECT 1 FROM pg_trigger WHERE tgrelid=$1::text::regclass AND tgname='content_index_changed' AND NOT tgisinternal)"),
        [table.name], |row| row.get(0))?;
    if present {
        return Ok(());
    }
    let tx = db.transaction()?;
    let sources = table.result.map_or(table.body.to_string(), |result| {
        format!("{},{result}", table.body)
    });
    tx.execute_batch(Sql::new(
        "content source invalidation function",
        "",
        "
        CREATE OR REPLACE FUNCTION invalidate_content_index() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN NEW.index_data := NULL; RETURN NEW; END $$",
    ))?;
    tx.execute_batch(Sql::new(
        "content source invalidation",
        "",
        &format!(
            "DROP TRIGGER IF EXISTS content_index_changed ON {name};
         CREATE TRIGGER content_index_changed BEFORE UPDATE OF {sources} ON {name}
         FOR EACH ROW EXECUTE FUNCTION invalidate_content_index()",
            name = table.name
        ),
    ))?;
    tx.commit()?;
    Ok(())
}

fn backfill_pass(
    db: &mut Connection,
    table: Table,
    progress: &mut ContentIndexProgress,
    observer: &dyn Fn(ContentIndexProgress) -> Result<()>,
) -> Result<()> {
    let before = progress.rows_indexed;
    let ordinal = table.ordinal.unwrap_or("0::bigint");
    let order = table
        .ordinal
        .map_or(format!("{} DESC", table.key), |ordinal| {
            format!("{} DESC,{ordinal} DESC", table.key)
        });
    let through = db
        .query_row(
            Sql::new(
                "content preparation boundary",
                "",
                &format!(
                    "SELECT {},{ordinal} FROM {} WHERE index_data IS NULL ORDER BY {order} LIMIT 1",
                    table.key, table.name
                ),
            ),
            [],
            |row| {
                Ok(Position {
                    key: row.get(0)?,
                    ordinal: row.get(1)?,
                })
            },
        )
        .optional()?;
    let Some(through) = through else {
        return Ok(());
    };
    let mut after = None;
    progress.phase = "backfill".into();
    progress.table = Some(table.name.into());
    loop {
        let tx = db.transaction()?;
        let (count, position) = backfill_batch(&tx, table, Some((&through, after.as_ref())))?;
        tx.commit()?;
        let Some(position) = position else {
            break;
        };
        after = Some(position);
        progress.rows_indexed += count as u64;
        observer(progress.clone())?;
    }
    if progress.rows_indexed != before {
        progress.phase = "vacuum".into();
        observer(progress.clone())?;
        db.execute_batch(Sql::new(
            "content maintenance lock wait",
            "",
            "SET lock_timeout=0",
        ))?;
        db.execute_batch(Sql::new(
            "content metadata cleanup",
            "",
            &format!("VACUUM (ANALYZE, TRUNCATE FALSE) {} (index_data)", table.name),
        ))?;
        db.execute_batch(Sql::new(
            "content preparation DDL timeout",
            "",
            "SET lock_timeout='1s'",
        ))?;
    }
    Ok(())
}

fn backfill_batch(
    db: &Connection,
    table: Table,
    range: Option<(&Position, Option<&Position>)>,
) -> Result<(usize, Option<Position>)> {
    let Table {
        name,
        key,
        ordinal,
        body,
        result,
        ..
    } = table;
    let ordinal_value = ordinal.unwrap_or("0::bigint");
    let result = result.unwrap_or("NULL::text");
    let order = ordinal.map_or(key.to_string(), |ordinal| format!("{key},{ordinal}"));
    let lock = if range.is_some() {
        "FOR UPDATE SKIP LOCKED"
    } else {
        "FOR UPDATE"
    };
    let mut parameters = Vec::new();
    let mut predicate = String::new();
    if let Some((through, after)) = range {
        for (position, comparison) in
            std::iter::once((through, "<=")).chain(after.map(|after| (after, ">")))
        {
            parameters.push(Cell::Text(position.key.clone()));
            let key_parameter = parameters.len();
            if let Some(ordinal) = ordinal {
                parameters.push(Cell::Integer(position.ordinal));
                predicate.push_str(&format!(
                    " AND ({key},{ordinal}){comparison}(${key_parameter},${})",
                    parameters.len()
                ));
            } else {
                predicate.push_str(&format!(" AND {key}{comparison}${key_parameter}"));
            }
        }
    }
    let rows = db.query(Sql::new("read pending content metadata", "", &format!(
        "SELECT {key},{ordinal_value},{body},{result} FROM {name} WHERE index_data IS NULL{predicate} ORDER BY {order} LIMIT {BATCH_ROWS} {lock}")), parameters)?;
    if rows.is_empty() {
        return Ok((0, None));
    }
    let mut values = Vec::with_capacity(rows.len());
    let mut last = None;
    for row in rows {
        let id: String = row.get(0)?;
        let ordinal: i64 = row.get(1)?;
        let raw: String = row.get(2)?;
        let result: Option<String> = row.get(3)?;
        values.push(json!({ "id": id, "ordinal": ordinal, "index_data": super::project(name, &raw, result.as_deref())? }));
        last = Some(Position { key: id, ordinal });
    }
    let position = ordinal.map_or(String::new(), |ordinal| {
        format!(" AND target.{ordinal}=item.ordinal")
    });
    let count = db.execute(Sql::new("write content metadata batch", "", &format!(
        "UPDATE {name} target SET index_data=item.index_data FROM jsonb_to_recordset($1::jsonb) AS item(id text,ordinal bigint,index_data text) WHERE target.{key}=item.id{position}")), [serde_json::to_string(&values)?])?;
    Ok((count, last))
}

fn has_rows(db: &Connection, table: Table, pending: bool) -> Result<bool> {
    let predicate = if pending {
        " WHERE index_data IS NULL"
    } else {
        ""
    };
    Ok(db.query_row(
        Sql::new(
            "pending content metadata",
            "",
            &format!("SELECT EXISTS(SELECT 1 FROM {}{predicate})", table.name),
        ),
        [],
        |row| row.get(0),
    )?)
}

fn needs_preparation() -> HarnessError {
    HarnessError::Configuration("Retained PostgreSQL content indexes need online preparation. Run `aros-server --config <config> prepare-state-indexes` with the existing service running, then activate the new Runtime. Research history has not been changed.".into())
}

pub(crate) fn finish(db: &Connection) -> Result<()> {
    let acquired: bool = db.query_row(
        Sql::new(
            "content preparation handoff",
            "",
            "SELECT pg_try_advisory_xact_lock(hashtextextended(current_schema(),$1))",
        ),
        [PREPARATION_OWNER],
        |row| row.get(0),
    )?;
    if !acquired {
        return Err(HarnessError::Conflict("PostgreSQL content preparation is still running; finish it before activating the new Runtime".into()));
    }
    let prepared = db
        .query_row(
            Sql::new(
                "content preparation state",
                "",
                "SELECT value FROM harness_meta WHERE key='content_index_prepared'",
            ),
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .as_deref()
        == Some("7");
    let version = db
        .query_row(super::super::queries::SCHEMA_VERSION, [], |row| {
            row.get::<_, String>(0)
        })?
        .parse::<u32>()
        .map_err(|_| HarnessError::Configuration("invalid Harness schema version".into()))?;
    // Versions 1 and 2 have just been split into version 3. The online
    // preparer requires version 5 or later, so finish these older layouts
    // under the existing exclusive upgrade transaction.
    let offline_upgrade = matches!(version, 3 | 4);
    if !prepared && matches!(version, 5 | 6) {
        for table in TABLES {
            if has_rows(db, table, false)? {
                return Err(needs_preparation());
            }
        }
    }
    for table in TABLES
        .into_iter()
        .filter(|table| version < table.metadata_version)
    {
        if prepared {
            if !metadata_index(db, &pending_name(table))? {
                return Err(needs_preparation());
            }
            for _ in 0..STARTUP_BATCHES {
                if backfill_batch(db, table, None)?.0 == 0 {
                    break;
                }
            }
        }
        if has_rows(db, table, true)? {
            if !offline_upgrade {
                return Err(needs_preparation());
            }
            super::backfill(db)?;
            break;
        }
    }
    for (name, table, definition) in INDEXES {
        if metadata_index(db, name)? {
            continue;
        }
        let staged = staged_name(name);
        if metadata_index(db, &staged)? {
            db.execute_batch(Sql::new(
                "activate prepared content index",
                "",
                &format!("DROP INDEX IF EXISTS {name}; ALTER INDEX {staged} RENAME TO {name}"),
            ))?;
        } else {
            let source = TABLES.iter().find(|source| source.name == table).unwrap();
            if !offline_upgrade && has_rows(db, *source, false)? {
                return Err(needs_preparation());
            }
            db.execute_batch(Sql::new(
                "initialize content index",
                "",
                &format!("DROP INDEX IF EXISTS {name}; CREATE INDEX {name} ON {table}{definition}"),
            ))?;
        }
    }
    if prepared {
        for table in TABLES {
            db.execute_batch(Sql::new(
                "finish content preparation",
                "",
                &format!(
                    "DROP TRIGGER IF EXISTS content_index_changed ON {}; DROP INDEX IF EXISTS {}",
                    table.name,
                    pending_name(table)
                ),
            ))?;
        }
        db.execute_batch(Sql::new("finish content preparation state", "",
            "DROP FUNCTION IF EXISTS invalidate_content_index(); DELETE FROM harness_meta WHERE key='content_index_prepared'"))?;
    }
    Ok(())
}

pub(crate) fn create_indexes(db: &Connection) -> Result<()> {
    for (name, table, definition) in INDEXES {
        db.execute_batch(Sql::new(
            "import content metadata index",
            "",
            &format!("CREATE INDEX IF NOT EXISTS {name} ON {table}{definition}"),
        ))?;
    }
    Ok(())
}
