//! An explicit, restartable transfer of the catalog, not a second object owner.
use crate::{catalog, *};
use aros_storage::{BackendConfig, Cell, Sql};
use std::io::Read;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct MigrationReceipt {
    pub format_version: u32,
    /// Source catalog schema included in the receipt digest. The destination
    /// may subsequently upgrade its derived indexes without changing this cut.
    pub catalog_schema: u32,
    pub origin: String,
    /// The selected base namespace with the Universe suffix already applied.
    pub namespace: String,
    pub content_root: String,
    pub source_sha256: String,
    pub rows: BTreeMap<String, u64>,
    pub last_version_seq: i64,
    pub verified_content_files: u64,
}

struct Table {
    name: &'static str,
    // The first result column is a local scan cursor, not copied into PostgreSQL.
    read: Sql<'static>,
    insert: Sql<'static>,
}

const TABLES: &[Table] = &[
    Table {
        name: "settings",
        read: Sql::new("migration settings", "SELECT rowid,key,value FROM settings WHERE rowid>?1 ORDER BY rowid LIMIT 32", ""),
        insert: catalog::INSERT_SETTING,
    },
    Table {
        name: "contents",
        read: Sql::new("migration contents", "SELECT rowid,sha256,size_bytes FROM contents WHERE rowid>?1 ORDER BY rowid LIMIT 32", ""),
        insert: Sql::new("migrate content", "", "INSERT INTO contents(sha256,size_bytes) VALUES($1,$2)"),
    },
    Table {
        name: "objects",
        read: Sql::new("migration objects", "SELECT rowid,origin,object_id,scope,kind,current_version FROM objects WHERE rowid>?1 ORDER BY rowid LIMIT 32", ""),
        insert: Q::InsertObject.sql(),
    },
    Table {
        name: "versions",
        read: Sql::new("migration versions", "SELECT rowid,seq,origin,version_id,object_id,revision,sha256,title,media_type,metadata,sources,created_at_ms,body_index_status,body_indexed_bytes,body_index_reason FROM versions WHERE rowid>?1 ORDER BY rowid LIMIT 32", ""),
        insert: Sql::new("migrate version", "", "INSERT INTO versions(seq,origin,version_id,object_id,revision,sha256,title,media_type,metadata,sources,created_at_ms,body_index_status,body_indexed_bytes,body_index_reason) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14)"),
    },
    Table {
        name: "relations",
        read: Sql::new("migration relations", "SELECT rowid,origin,version_id,ordinal,predicate,target_origin,target_object,target_version,conditions,sources FROM relations WHERE rowid>?1 ORDER BY rowid LIMIT 32", ""),
        insert: Q::InsertRelation.sql(),
    },
    Table {
        name: "commands",
        read: Sql::new("migration commands", "SELECT rowid,command_id,request_hash,response FROM commands WHERE rowid>?1 ORDER BY rowid LIMIT 32", ""),
        insert: Q::InsertCommand.sql(),
    },
    Table {
        name: "search",
        read: Sql::new("migration search", "SELECT rowid,rowid,title,body FROM search WHERE rowid>?1 ORDER BY rowid LIMIT 1", ""),
        insert: Q::InsertSearch.sql(),
    },
    Table {
        name: "object_library",
        read: Sql::new("migration library", "SELECT rowid,origin,object_id,revision,state,favorite,labels,updated_at_ms FROM object_library WHERE rowid>?1 ORDER BY rowid LIMIT 32", ""),
        insert: Sql::new("migrate library", "", "INSERT INTO object_library(origin,object_id,revision,state,favorite,labels,updated_at_ms) VALUES($1,$2,$3,$4,$5,$6,$7)"),
    },
    Table {
        name: "library_memberships",
        read: Sql::new("migration library memberships", "SELECT rowid,collection_origin,collection_object,member_origin,member_object,revision,present,updated_at_ms FROM library_memberships WHERE rowid>?1 ORDER BY rowid LIMIT 32", ""),
        insert: Sql::new("migrate library memberships", "", "INSERT INTO library_memberships(collection_origin,collection_object,member_origin,member_object,revision,present,updated_at_ms) VALUES($1,$2,$3,$4,$5,$6,$7)"),
    },
];

fn visit(
    connection: &Connection,
    table: &Table,
    mut apply: impl FnMut(Vec<Cell>) -> Result<()>,
) -> Result<u64> {
    let mut after = 0i64;
    let mut count = 0;
    loop {
        let page = connection.query(table.read, [after])?;
        if page.is_empty() {
            return Ok(count);
        }
        for row in page {
            after = row.get(0)?;
            apply(row.into_values().into_iter().skip(1).collect())?;
            count += 1;
        }
    }
}

fn hash_value(hash: &mut Sha256, value: &Cell) {
    match value {
        Cell::Null => hash.update([0]),
        Cell::Integer(value) => {
            hash.update([1]);
            hash.update(value.to_be_bytes());
        }
        Cell::Real(value) => {
            hash.update([2]);
            hash.update(value.to_bits().to_be_bytes());
        }
        Cell::Text(value) => {
            hash.update([3]);
            hash.update((value.len() as u64).to_be_bytes());
            hash.update(value.as_bytes());
        }
        Cell::Blob(value) => {
            hash.update([4]);
            hash.update((value.len() as u64).to_be_bytes());
            hash.update(value);
        }
    }
}

pub(crate) fn migrate(root: &Path, config: &StoreConfig) -> Result<MigrationReceipt> {
    if !matches!(config.backend, BackendConfig::Postgres(_)) || config.namespace.is_empty() {
        return Err(Error::Invalid(
            "migrate-state requires a PostgreSQL backend and deployment-derived namespace".into(),
        ));
    }
    catalog::check_marker(root, config, None)?;
    if !root.join("universe.sqlite3").is_file() {
        return Err(Error::NotFound);
    }
    if !root.join("content").is_dir() {
        return Err(Error::Integrity(
            "migration requires the original immutable content directory".into(),
        ));
    }
    // Hold a stable SQLite cut until the PostgreSQL commit and activation marker
    // are durable. Stop older binaries before this offline operation.
    let mut source = Connection::open_sqlite(root.join("universe.sqlite3"))?;
    source.execute_batch(Sql::new(
        "migration busy timeout",
        "PRAGMA busy_timeout=10000",
        "",
    ))?;
    let source = source.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let schema: i64 = source.query_row(
        Sql::new("source schema", "PRAGMA user_version", ""),
        [],
        |row| row.get(0),
    )?;
    if !matches!(schema, 3 | 4 | 5 | 6 | 7 | 8 | 9 | 10) {
        return Err(Error::Invalid(
            "migrate-state requires Universe schema 3 through 10; upgrade the SQLite catalog first"
                .into(),
        ));
    }
    let origin: String = source.query_row(Q::Origin.sql(), [], |row| row.get(0))?;
    catalog::check_marker(root, config, Some(&origin))?;
    let last: i64 = source.query_row(Sql::new("source sequence",
        "SELECT MAX(COALESCE((SELECT seq FROM sqlite_sequence WHERE name='versions'),0),COALESCE((SELECT MAX(seq) FROM versions),0))", ""),
        [], |row| row.get(0))?;
    let content = ContentStore::open(root);
    let mut hash = Sha256::new();
    hash.update(format!("aros-universe-sqlite-schema{schema}-v1").as_bytes());
    hash.update(last.to_be_bytes());
    let mut counts = BTreeMap::new();
    for table in TABLES.iter().filter(|table| match table.name { "object_library" => schema >= 9, "library_memberships" => schema >= 10, _ => true }) {
        hash_value(&mut hash, &Cell::Text(table.name.into()));
        let count = visit(&source, table, |values| {
            hash.update((values.len() as u64).to_be_bytes());
            for value in &values {
                hash_value(&mut hash, value);
            }
            if table.name == "settings"
                && matches!(&values[0], Cell::Text(key) if [catalog::SCHEMA_VERSION,catalog::CONTENT_ROOT,catalog::MIGRATION].contains(&key.as_str()))
            {
                return Err(Error::Conflict(
                    "SQLite catalog contains PostgreSQL migration settings".into(),
                ));
            }
            if table.name == "contents" {
                let (Cell::Text(expected), Cell::Integer(size)) = (&values[0], &values[1]) else {
                    return Err(Error::Integrity("invalid source content record".into()));
                };
                let mut file = content.open_file(
                    expected,
                    u64::try_from(*size)
                        .map_err(|_| Error::Integrity("negative content size".into()))?,
                )?;
                let mut digest = Sha256::new();
                let mut buffer = [0u8; CAPTURE_BUFFER_BYTES];
                loop {
                    let len = match file.read(&mut buffer) {
                        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                        result => result?,
                    };
                    if len == 0 {
                        break;
                    }
                    digest.update(&buffer[..len]);
                }
                if format!("{:x}", digest.finalize()) != *expected {
                    return Err(Error::Integrity(
                        "source content does not match its catalog SHA-256".into(),
                    ));
                }
            }
            Ok(())
        })?;
        counts.insert(table.name.to_string(), count);
    }
    let receipt = MigrationReceipt {
        format_version: 1,
        catalog_schema: schema as u32,
        origin: origin.clone(),
        namespace: config.domain("universe").namespace,
        content_root: catalog::root_key(root)?,
        source_sha256: format!("{:x}", hash.finalize()),
        verified_content_files: counts["contents"],
        rows: counts,
        last_version_seq: last,
    };
    let mut destination =
        Connection::open(root.join("universe.sqlite3"), &config.domain("universe"))?;
    let transaction = destination.transaction_with_behavior(TransactionBehavior::Immediate)?;
    transaction.query_row(Q::WriterLock.sql(), [], |_| Ok(()))?;
    transaction.execute_batch(Sql::new(
        "migrate Universe schema",
        "",
        include_str!("schema_postgres.sql"),
    ))?;
    let saved: Option<String> = transaction
        .query_row(catalog::SETTING, [catalog::MIGRATION], |r| r.get(0))
        .optional()?;
    if let Some(saved) = saved {
        if serde_json::from_str::<MigrationReceipt>(&saved)? != receipt {
            return Err(Error::Conflict(
                "migration source or destination identity differs from its committed receipt"
                    .into(),
            ));
        }
        catalog::check_pg_catalog(&transaction, root, Some(&origin))?;
        catalog::upgrade_pg_catalog(&transaction, root)?;
    } else {
        let empty: bool = transaction.query_row(Sql::new("empty migration target", "",
            "SELECT NOT EXISTS(SELECT 1 FROM settings) AND NOT EXISTS(SELECT 1 FROM contents) AND NOT EXISTS(SELECT 1 FROM objects) AND NOT EXISTS(SELECT 1 FROM versions) AND NOT EXISTS(SELECT 1 FROM relations) AND NOT EXISTS(SELECT 1 FROM commands) AND NOT EXISTS(SELECT 1 FROM search)"),
            [], |r| r.get(0))?;
        if !empty {
            return Err(Error::Conflict(
                "migration target is not empty and has no matching receipt".into(),
            ));
        }
        crate::search::install_postgres(&transaction)?;
        crate::library::install(&transaction)?;
        crate::library_collections::install(&transaction)?;
        for table in TABLES.iter().filter(|table| match table.name { "object_library" => schema >= 9, "library_memberships" => schema >= 10, _ => true }) {
            visit(&source, table, |values| {
                transaction.execute(table.insert, values)?;
                Ok(())
            })?;
        }
        transaction.query_row(Sql::new("restore Universe sequence", "",
            "SELECT setval(pg_get_serial_sequence('versions','seq'),GREATEST($1::bigint,1),$1::bigint>0)"),
            [last], |_| Ok(()))?;
        crate::search::rebuild(&transaction)?;
        crate::collections::rebuild(&transaction, &content)?;
        crate::search_fields::rebuild(&transaction, &content)?;
        crate::search::complete_bodies(&transaction, &content)?;
        crate::library_collections::rebuild(&transaction)?;
        transaction.execute(catalog::INSERT_SETTING, [catalog::SCHEMA_VERSION, catalog::POSTGRES_SCHEMA_VERSION])?;
        transaction.execute(
            catalog::INSERT_SETTING,
            [catalog::CONTENT_ROOT, &receipt.content_root],
        )?;
        transaction.execute(
            catalog::INSERT_SETTING,
            [catalog::MIGRATION, &serde_json::to_string(&receipt)?],
        )?;
    }
    transaction.commit()?;
    catalog::activate(
        root,
        &catalog::Marker {
            format_version: 1,
            kind: "postgres".into(),
            namespace: receipt.namespace.clone(),
            origin,
        },
    )?;
    source.commit()?;
    Ok(receipt)
}
