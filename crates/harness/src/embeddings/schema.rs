//! Existing physical attempts may belong to an embedding operation without a Turn.
use crate::{store::queries, Result};
use aros_storage::{Connection, Sql};

const INDEX: Sql<'static> = Sql::new("attempt operation index",
    "CREATE INDEX IF NOT EXISTS model_attempts_by_operation ON model_attempts(operation_key);",
    "CREATE INDEX IF NOT EXISTS model_attempts_by_operation ON model_attempts(operation_key,row_order);");

pub(crate) fn upgrade(db: &mut Connection) -> Result<()> {
    if matches!(db.query_row(queries::SCHEMA_VERSION, [], |row| row.get::<_, String>(0))?.as_str(), "4" | "5") {
        db.execute_batch(INDEX)?;
        return Ok(());
    }
    db.execute_batch(queries::BUDGET_SCHEMA)?;
    db.execute_batch(queries::COST_SCHEMA)?;
    if !db.query_row(queries::HAS_ATTEMPT_REQUEST, [], |row| {
        row.get::<_, bool>(0)
    })? {
        db.execute_batch(queries::ADD_ATTEMPT_REQUEST)?;
    }
    let columns = db
        .prepare(queries::USAGE_COLUMNS)?
        .query_map([], |r| r.get::<_, String>(1))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    if !columns.iter().any(|name| name == "usage_source") {
        db.execute_batch(queries::ADD_USAGE_SOURCE)?;
    }
    if db.is_postgres() {
        let tx = db.transaction()?;
        tx.execute_batch(Sql::new("standalone attempt ownership", "", r#"
            ALTER TABLE model_attempts ALTER COLUMN turn_id DROP NOT NULL;
            ALTER TABLE model_attempts ADD COLUMN IF NOT EXISTS operation_key TEXT REFERENCES model_operations(operation_key);
            ALTER TABLE attempt_usage ALTER COLUMN run_id DROP NOT NULL;
            ALTER TABLE attempt_costs ALTER COLUMN run_id DROP NOT NULL;
            CREATE INDEX IF NOT EXISTS model_attempts_by_operation ON model_attempts(operation_key,row_order);
        "#))?;
        tx.commit()?;
        return Ok(());
    }
    let required: bool = db.query_row(
        Sql::new(
            "legacy attempt owner",
            "SELECT \"notnull\" FROM pragma_table_info('model_attempts') WHERE name='turn_id'",
            "",
        ),
        [],
        |r| r.get(0),
    )?;
    if required {
        // SQLite needs a table replacement. The Store's process ownership lock
        // is already held; preserve rowids because they order physical attempts.
        db.execute_batch(Sql::new(
            "allow atomic attempt table replacement",
            "PRAGMA foreign_keys=OFF;",
            "",
        ))?;
        let result = (|| -> Result<()> {
            let tx = db.transaction()?;
            tx.execute_batch(Sql::new("nullable physical attempt owners", r#"
                CREATE TABLE model_attempts_new (
                    attempt_id TEXT PRIMARY KEY,turn_id TEXT REFERENCES turns(turn_id),
                    status TEXT NOT NULL,started_at TEXT NOT NULL,finished_at TEXT,
                    response TEXT,error TEXT,request TEXT,operation_key TEXT REFERENCES model_operations(operation_key));
                INSERT INTO model_attempts_new(rowid,attempt_id,turn_id,status,started_at,finished_at,response,error,request)
                    SELECT rowid,attempt_id,turn_id,status,started_at,finished_at,response,error,request FROM model_attempts;
                CREATE TABLE attempt_usage_new(attempt_id TEXT PRIMARY KEY REFERENCES model_attempts(attempt_id),
                    run_id TEXT REFERENCES runs(run_id),input_tokens INTEGER,output_tokens INTEGER,total_tokens INTEGER,usage_source TEXT);
                INSERT INTO attempt_usage_new SELECT attempt_id,run_id,input_tokens,output_tokens,total_tokens,usage_source FROM attempt_usage;
                CREATE TABLE attempt_costs_new(attempt_id TEXT PRIMARY KEY REFERENCES model_attempts(attempt_id),
                    run_id TEXT REFERENCES runs(run_id),projection TEXT NOT NULL);
                INSERT INTO attempt_costs_new(rowid,attempt_id,run_id,projection) SELECT rowid,attempt_id,run_id,projection FROM attempt_costs;
                DROP TABLE attempt_usage;
                DROP TABLE attempt_costs;
                DROP TABLE model_attempts;
                ALTER TABLE model_attempts_new RENAME TO model_attempts;
                ALTER TABLE attempt_usage_new RENAME TO attempt_usage;
                ALTER TABLE attempt_costs_new RENAME TO attempt_costs;
                CREATE INDEX model_attempts_by_turn ON model_attempts(turn_id);
                CREATE INDEX usage_by_run ON attempt_usage(run_id);
                CREATE INDEX costs_by_run ON attempt_costs(run_id);
            "#, ""))?;
            if !tx
                .query(
                    Sql::new(
                        "retained attempt references",
                        "PRAGMA foreign_key_check",
                        "",
                    ),
                    [],
                )?
                .is_empty()
            {
                return Err(crate::HarnessError::Configuration(
                    "attempt ownership migration has invalid retained references".into(),
                ));
            }
            tx.commit()?;
            Ok(())
        })();
        db.execute_batch(Sql::new(
            "restore retained reference checks",
            "PRAGMA foreign_keys=ON;",
            "",
        ))?;
        result?;
    }
    db.execute_batch(INDEX)?;
    Ok(())
}
