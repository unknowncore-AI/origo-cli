//! Rebuildable ordering index; request/receipt files remain execution authority.
use crate::{storage, ExecutionError, LocalExecutor, Result};
use aros_protocol::{ExecutionPage, ExecutionReceipt, ExecutionRequest};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use std::{fs, io, path::Path, time::Duration};

fn sql(error: rusqlite::Error) -> ExecutionError {
    io::Error::other(error.to_string()).into()
}
fn invalid() -> ExecutionError {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "invalid execution page size or cursor",
    )
    .into()
}
pub(crate) fn open(state: &Path) -> Result<Connection> {
    let mut db = Connection::open(state.join("execution-index.sqlite3")).map_err(sql)?;
    db.busy_timeout(Duration::from_secs(5)).map_err(sql)?;
    db.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE IF NOT EXISTS execution_order (seq INTEGER PRIMARY KEY AUTOINCREMENT, id TEXT UNIQUE NOT NULL, run_id TEXT); CREATE INDEX IF NOT EXISTS execution_run_order ON execution_order(run_id,seq); CREATE TABLE IF NOT EXISTS index_meta (version INTEGER PRIMARY KEY);").map_err(sql)?;
    let tx = db
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(sql)?;
    let columns = tx
        .prepare("PRAGMA table_info(execution_order)")
        .map_err(sql)?
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(sql)?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(sql)?;
    if !columns.iter().any(|column| column == "terminal") {
        tx.execute_batch(
            "ALTER TABLE execution_order ADD COLUMN terminal INTEGER NOT NULL DEFAULT 0;",
        )
        .map_err(sql)?;
    }
    tx.execute_batch("CREATE INDEX IF NOT EXISTS execution_active_run ON execution_order(run_id,seq) WHERE terminal=0;").map_err(sql)?;
    let migrated = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM index_meta WHERE version=1)",
            [],
            |r| r.get::<_, bool>(0),
        )
        .map_err(sql)?;
    if !migrated {
        // This one-time import also permits deleting/rebuilding a damaged index.
        // Future pages never scan the directory or decode unrelated receipts.
        for entry in fs::read_dir(state.join("executions"))? {
            let path = entry?.path().join("request.json");
            if path.is_file() {
                let request: ExecutionRequest = storage::read_json(&path)?;
                tx.execute(
                    "INSERT OR IGNORE INTO execution_order(id,run_id) VALUES(?1,?2)",
                    params![request.execution_id, request.run_id],
                )
                .map_err(sql)?;
            }
        }
        tx.execute("INSERT INTO index_meta(version) VALUES(1)", [])
            .map_err(sql)?;
    }
    tx.commit().map_err(sql)?;
    Ok(db)
}
#[derive(Serialize, Deserialize)]
struct Cursor {
    seq: u64,
    run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    terminal_backend: Option<String>,
}
impl LocalExecutor {
    pub fn execution_ids_with_prefix(
        &self,
        prefix: &str,
        limit: Option<usize>,
    ) -> Result<Vec<String>> {
        let db = self.index.lock().unwrap();
        let mut statement = db
            .prepare(
                "SELECT id FROM execution_order WHERE id>=?1 AND id<?2 ORDER BY seq DESC LIMIT ?3",
            )
            .map_err(sql)?;
        let rows = statement
            .query_map(
                params![
                    prefix,
                    format!("{prefix}\u{7f}"),
                    limit.map(|value| value as i64).unwrap_or(-1)
                ],
                |row| row.get(0),
            )
            .map_err(sql)?;
        rows.collect::<std::result::Result<_, _>>().map_err(sql)
    }

    /// Current admitted operations only. A product-wide drain reuses this
    /// existing active index and original receipts, including human terminals.
    pub fn active_execution_ids(&self) -> Result<Vec<String>> {
        let ids = {
            let db = self.index.lock().unwrap();
            let mut query = db.prepare("SELECT id FROM execution_order WHERE terminal=0 ORDER BY seq").map_err(sql)?;
            let rows = query.query_map([], |row| row.get::<_, String>(0)).map_err(sql)?;
            rows.collect::<std::result::Result<Vec<_>, _>>().map_err(sql)?
        };
        let mut active = Vec::new();
        for id in ids {
            if let Some(receipt) = self.receipt_observed(&id)? {
                if receipt.status.is_terminal() {
                    self.index.lock().unwrap().execute("UPDATE execution_order SET terminal=1 WHERE id=?1", [&id]).map_err(sql)?;
                } else if receipt.status != aros_protocol::ExecutionStatus::Unknown { active.push(id); }
            }
        }
        Ok(active)
    }

    /// Indexed original Run ownership, including work whose Run has ended.
    /// The terminal bit is only a monotone, rebuildable hint learned from a
    /// real terminal receipt. Rebuilding this index restores every row as a
    /// candidate; the request/receipt files remain the sole execution authority.
    pub fn owned_execution_ids(&self, runs: &[String]) -> Result<Vec<(String, String)>> {
        let db = self.index.lock().unwrap();
        let mut result = Vec::new();
        for chunk in runs.chunks(400) {
            let sql_text = format!("SELECT id,run_id FROM execution_order WHERE terminal=0 AND run_id IN ({}) ORDER BY seq", vec!["?"; chunk.len()].join(","));
            let mut query = db.prepare(&sql_text).map_err(sql)?;
            result.extend(
                query
                    .query_map(rusqlite::params_from_iter(chunk), |row| {
                        Ok((row.get(0)?, row.get(1)?))
                    })
                    .map_err(sql)?
                    .collect::<std::result::Result<Vec<_>, _>>()
                    .map_err(sql)?,
            );
        }
        Ok(result)
    }

    /// Complete active set for already-authorized Run identities, with no
    /// output bytes or remote transport waits and no dependence on UI pages.
    pub fn active_owned_receipts(
        &self,
        runs: &[String],
    ) -> Result<Vec<(String, String, Option<ExecutionReceipt>)>> {
        let mut result = Vec::new();
        for (id, run) in self.owned_execution_ids(runs)? {
            let receipt = self.receipt_observed(&id)?;
            if receipt
                .as_ref()
                .is_some_and(|receipt| receipt.status.is_terminal())
            {
                self.index
                    .lock()
                    .unwrap()
                    .execute("UPDATE execution_order SET terminal=1 WHERE id=?1", [&id])
                    .map_err(sql)?;
            } else if receipt.is_some() || self.execution_dir(&id)?.join("request.json").exists() {
                // A row written before request registration was interrupted
                // before native launch. Admitted Harness tool calls are still
                // represented separately even before this durable registration.
                result.push((id, run, receipt));
            }
        }
        Ok(result)
    }

    pub(crate) fn index_request(&self, request: &ExecutionRequest) -> Result<()> {
        self.index
            .lock()
            .unwrap()
            .execute(
                "INSERT INTO execution_order(id,run_id) VALUES(?1,?2) ON CONFLICT(id) DO UPDATE SET run_id=excluded.run_id",
                params![request.execution_id, request.run_id],
            )
            .map_err(sql)?;
        Ok(())
    }
    /// Stable ascending registration order. `after` is a durable, filter-bound
    /// opaque cursor; it survives host restart and never replays an execution.
    /// Returns latest persisted receipts. Remote observation runs independently
    /// so one slow backend cannot delay the page or unrelated local work.
    pub fn list(
        &self,
        run_id: Option<&str>,
        limit: usize,
        after: Option<&str>,
    ) -> Result<ExecutionPage> {
        self.list_receipts(run_id, None, limit, after)
    }

    pub fn list_terminals(
        &self,
        backend_id: Option<&str>,
        limit: usize,
        after: Option<&str>,
    ) -> Result<ExecutionPage> {
        self.list_receipts(
            None,
            Some(backend_id.unwrap_or(&self.options.policy.default_backend)),
            limit,
            after,
        )
    }

    fn list_receipts(
        &self,
        run_id: Option<&str>,
        terminal_backend: Option<&str>,
        limit: usize,
        after: Option<&str>,
    ) -> Result<ExecutionPage> {
        if limit == 0 || limit > 1000 {
            return Err(invalid());
        }
        let mut seq = match after {
            None => 0,
            Some(value) => {
                let cursor: Cursor =
                    serde_json::from_slice(&URL_SAFE_NO_PAD.decode(value).map_err(|_| invalid())?)
                        .map_err(|_| invalid())?;
                if cursor.run_id.as_deref() != run_id || cursor.terminal_backend.as_deref() != terminal_backend {
                    return Err(invalid());
                }
                cursor.seq
            }
        };
        let mut receipts = Vec::new();
        // Index rows written before request persistence may be uncommitted
        // reservations after a crash. Skip these without losing pagination.
        loop {
            let rows: Vec<(u64, String)> = {
                let db = self.index.lock().unwrap();
                let (query, filter) = match (run_id, terminal_backend) {
                    (_, Some(_)) => ("SELECT seq,id FROM execution_order WHERE seq>?1 AND run_id IS NULL AND terminal=0 AND ?2 IS NULL ORDER BY seq LIMIT ?3", None),
                    (Some(id), None) => ("SELECT seq,id FROM execution_order WHERE seq>?1 AND run_id=?2 ORDER BY seq LIMIT ?3",Some(id)),
                    (None, None) => ("SELECT seq,id FROM execution_order WHERE seq>?1 AND ?2 IS NULL ORDER BY seq LIMIT ?3",None),
                };
                let mut statement = db.prepare(query).map_err(sql)?;
                let rows = statement
                    .query_map(params![seq, filter, (limit + 1) as u64], |r| {
                        Ok((r.get(0)?, r.get(1)?))
                    })
                    .map_err(sql)?;
                rows.collect::<std::result::Result<_, _>>().map_err(sql)?
            };
            if rows.is_empty() {
                return Ok(ExecutionPage {
                    receipts,
                    next_after: None,
                });
            }
            for (current, id) in rows {
                if terminal_backend.is_some() {
                    let directory = self.execution_dir(&id)?;
                    if !directory.join("request.json").is_file()
                        || !matches!(self.execution_io(&directory)?, crate::process::ExecutionIo::Terminal { .. })
                    {
                        seq = current;
                        continue;
                    }
                }
                if let Some(receipt) = self.receipt_observed(&id)? {
                    if let Some(backend) = terminal_backend {
                        if receipt.status.is_terminal() || receipt.run_id.is_some() || receipt.tool_call_id.is_some()
                            || receipt.backend_id.as_deref().unwrap_or("local") != backend
                        {
                            seq = current;
                            continue;
                        }
                    }
                    if receipts.len() == limit {
                        return Ok(ExecutionPage {
                            receipts,
                            next_after: Some(URL_SAFE_NO_PAD.encode(serde_json::to_vec(
                                &Cursor {
                                    seq,
                                    run_id: run_id.map(str::to_owned),
                                    terminal_backend: terminal_backend.map(str::to_owned),
                                },
                            )?)),
                        });
                    }
                    receipts.push(receipt);
                }
                seq = current;
            }
        }
    }
}
