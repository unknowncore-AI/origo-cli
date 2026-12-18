use crate::{McpError, McpReceipt, McpRequest, McpServerConfig, Result};
use fs2::FileExt;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::BTreeSet,
    fs::{File, OpenOptions},
    path::Path,
    sync::{Mutex, MutexGuard},
};

/// The existing HTTP session authority, including the root last advertised to it.
/// Old sessions did not negotiate roots and retain `None` until reinitialized.
#[derive(Serialize, Deserialize)]
pub(crate) struct Session {
    pub version: String,
    pub id: String,
    pub info: Value,
    pub capabilities: Value,
    #[serde(default)]
    pub last_root_uri: Option<String>,
}
impl Session {
    fn decode(body: &str) -> Result<Self> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Stored {
            Current(Session),
            Legacy((String, String, Value, Value)),
        }
        Ok(match serde_json::from_str(body)? {
            Stored::Current(session) => session,
            Stored::Legacy((version, id, info, capabilities)) => Self {
                version,
                id,
                info,
                capabilities,
                last_root_uri: None,
            },
        })
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Invocation {
    pub receipt: McpReceipt,
    pub request: McpRequest,
    pub authority: String,
    pub credentials: String,
    pub input_sent: BTreeSet<String>,
    pub next_poll_ms: i64,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default)]
    pub task_capable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatch_connection_id: Option<String>,
}
impl Invocation {
    pub fn uncertain_status(&self) -> &'static str {
        if self.read_only && !self.task_capable && self.receipt.task_id.is_none() {
            "failed"
        } else {
            "unknown"
        }
    }
}
pub(crate) struct Store {
    db: Mutex<Connection>,
    owner: File,
}
pub(crate) struct DispatchGuard<'a> {
    store: &'a Store,
    id: String,
    armed: bool,
}
impl<'a> DispatchGuard<'a> {
    pub fn new(store: &'a Store, id: &str) -> Self {
        Self {
            store,
            id: id.into(),
            armed: true,
        }
    }
    pub fn disarm(&mut self) {
        self.armed = false;
    }
}
impl Drop for DispatchGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            if let Ok(mut invocation) = self.store.invocation(&self.id) {
                if invocation.receipt.status == "dispatching" {
                    invocation.receipt.status = invocation.uncertain_status().into();
                    invocation.receipt.error=Some(McpError::Transport("caller disconnected during dispatch; original request will not be replayed".into()).info());
                    let _ = self.store.save(&mut invocation);
                }
            }
        }
    }
}
impl Drop for Store {
    fn drop(&mut self) {
        let _ = FileExt::unlock(&self.owner);
    }
}
impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        let owner = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path.with_extension("mcp.owner.lock"))?;
        owner
            .try_lock_exclusive()
            .map_err(|_| McpError::Conflict("MCP store already has an owner".into()))?;
        let db = Connection::open(path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        }
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;
            CREATE TABLE IF NOT EXISTS mcp_servers(id TEXT PRIMARY KEY,config TEXT NOT NULL,authority TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS mcp_sessions(server_id TEXT PRIMARY KEY,authority TEXT NOT NULL,body TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS mcp_discovery(server_id TEXT PRIMARY KEY,body TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS mcp_oauth(server_id TEXT PRIMARY KEY,body TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS mcp_invocations(id TEXT PRIMARY KEY,server_id TEXT NOT NULL,body TEXT NOT NULL);
            CREATE INDEX IF NOT EXISTS mcp_invocations_run ON mcp_invocations(json_extract(body,'$.request.run_id'));
            CREATE INDEX IF NOT EXISTS mcp_invocations_dispatching ON mcp_invocations(id) WHERE json_extract(body,'$.receipt.status')='dispatching';
            CREATE INDEX IF NOT EXISTS mcp_invocations_unresolved_server ON mcp_invocations(server_id) WHERE json_extract(body,'$.receipt.status') NOT IN ('completed','failed','cancelled');
            CREATE TABLE IF NOT EXISTS mcp_purged_runs(run_id TEXT PRIMARY KEY);
            CREATE TABLE IF NOT EXISTS mcp_purged_invocations(id TEXT PRIMARY KEY);
            CREATE TABLE IF NOT EXISTS mcp_packages(package_ref TEXT PRIMARY KEY,kind TEXT NOT NULL,name TEXT NOT NULL,body TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS mcp_package_commands(id TEXT PRIMARY KEY,request TEXT NOT NULL,result TEXT);")?;
        let store = Self {
            db: Mutex::new(db),
            owner,
        };
        let pending = {
            let db = store.db()?;
            let mut query = db.prepare(
                "SELECT id FROM mcp_invocations WHERE json_extract(body,'$.receipt.status')='dispatching'",
            )?;
            let ids = query
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            ids
        };
        for id in pending {
            let mut invocation = store.invocation(&id)?;
            invocation.receipt.status = invocation.uncertain_status().into();
            invocation.receipt.error = Some(
                McpError::Transport(
                    "host stopped during dispatch; original request will not be replayed".into(),
                )
                .info(),
            );
            store.save(&mut invocation)?;
        }
        for mut package in store.packages()? {
            if package.state == "activating" {
                package.state = "failed".into();
                package.errors.insert(
                    "activation".into(),
                    McpError::Transport(
                        "host stopped during activation; reactivate the selected version".into(),
                    )
                    .info(),
                );
                store.package_state(&mut package, false)?;
                store.finish_activation_commands(&crate::McpPackageRequest {
                    command_id: None,
                    kind: package.kind.clone(),
                    name: package.name.clone(),
                    revision: package.revision.clone(),
                }, &package)?;
            }
        }
        Ok(store)
    }
    pub(crate) fn db(&self) -> Result<MutexGuard<'_, Connection>> {
        self.db
            .lock()
            .map_err(|_| McpError::Conflict("MCP store lock poisoned".into()))
    }
    pub fn configs(&self) -> Result<Vec<McpServerConfig>> {
        let db = self.db()?;
        let mut query = db.prepare("SELECT config FROM mcp_servers ORDER BY id")?;
        let rows = query
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        rows.into_iter()
            .map(|v| Ok(serde_json::from_str(&v)?))
            .collect()
    }
    pub fn config(&self, id: &str) -> Result<McpServerConfig> {
        let body: Option<String> = self
            .db()?
            .query_row("SELECT config FROM mcp_servers WHERE id=?1", [id], |row| {
                row.get(0)
            })
            .optional()?;
        serde_json::from_str(&body.ok_or_else(|| McpError::NotFound(format!("server {id}")))?)
            .map_err(Into::into)
    }
    pub(crate) fn connection_work(&self, server: &str, connection: &str) -> Result<bool> {
        Ok(self.db()?.query_row(
            "SELECT EXISTS(SELECT 1 FROM mcp_invocations
             WHERE server_id=?1
               AND json_extract(body,'$.receipt.status') NOT IN ('completed','failed','cancelled')
               AND (json_extract(body,'$.receipt.task_id') IS NOT NULL
                 OR (json_extract(body,'$.dispatch_connection_id')=?2
                   AND json_extract(body,'$.receipt.status') IN ('dispatching','unknown'))))",
            params![server, connection], |row| row.get(0),
        )?)
    }
    pub fn save_config(&self, config: &McpServerConfig, authority: &str) -> Result<()> {
        let mut db = self.db()?;
        let tx = db.transaction()?;
        Self::save_config_in(&tx, config, authority)?;
        tx.commit()?;
        Ok(())
    }
    /// Package activation and standalone registration share the same binding
    /// rule: admitted work retains its authority until its receipt is terminal.
    pub(crate) fn save_config_in(
        tx: &rusqlite::Transaction<'_>,
        config: &McpServerConfig,
        authority: &str,
    ) -> Result<()> {
        let old: Option<String> = tx
            .query_row(
                "SELECT authority FROM mcp_servers WHERE id=?1",
                [&config.server_id],
                |row| row.get(0),
            )
            .optional()?;
        if old.as_deref().is_some_and(|v| v != authority) {
            let unresolved:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM mcp_invocations WHERE server_id=?1 AND json_extract(body,'$.receipt.status') NOT IN ('completed','failed','cancelled'))",[&config.server_id],|row|row.get(0))?;
            if unresolved {
                return Err(McpError::Conflict(
                    "server has unresolved invocations; use a new server_id for another authority"
                        .into(),
                ));
            }
            tx.execute(
                "DELETE FROM mcp_sessions WHERE server_id=?1",
                [&config.server_id],
            )?;
            tx.execute(
                "DELETE FROM mcp_discovery WHERE server_id=?1",
                [&config.server_id],
            )?;
            tx.execute(
                "DELETE FROM mcp_oauth WHERE server_id=?1",
                [&config.server_id],
            )?;
        }
        tx.execute("INSERT INTO mcp_servers(id,config,authority) VALUES (?1,?2,?3) ON CONFLICT(id) DO UPDATE SET config=excluded.config,authority=excluded.authority",params![config.server_id,serde_json::to_string(config)?,authority])?;
        Ok(())
    }
    pub fn invocation(&self, id: &str) -> Result<Invocation> {
        let body: Option<String> = self
            .db()?
            .query_row(
                "SELECT body FROM mcp_invocations WHERE id=?1",
                [id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(serde_json::from_str(
            &body.ok_or_else(|| McpError::NotFound(format!("invocation {id}")))?,
        )?)
    }
    pub fn reserve(&self, invocation: &Invocation) -> Result<bool> {
        let db = self.db()?;
        crate::purge::check_request(&db, &invocation.request)?;
        Ok(db.execute(
            "INSERT OR IGNORE INTO mcp_invocations(id,server_id,body) VALUES (?1,?2,?3)",
            params![
                invocation.receipt.invocation_id,
                invocation.receipt.server_id,
                serde_json::to_string(invocation)?
            ],
        )? == 1)
    }
    pub fn save(&self, invocation: &mut Invocation) -> Result<()> {
        invocation.receipt.updated_at = now();
        let db = self.db()?;
        if invocation.receipt.status == "dispatching" {
            crate::purge::check_request(&db, &invocation.request)?;
        }
        db.execute(
            "UPDATE mcp_invocations SET body=?2 WHERE id=?1",
            params![
                invocation.receipt.invocation_id,
                serde_json::to_string(invocation)?
            ],
        )?;
        Ok(())
    }
    pub fn list(&self, server: Option<&str>, limit: usize) -> Result<Vec<McpReceipt>> {
        let db = self.db()?;
        let mut statement=db.prepare("SELECT body FROM mcp_invocations WHERE (?1 IS NULL OR server_id=?1) ORDER BY rowid DESC LIMIT ?2")?;
        let rows = statement
            .query_map(
                params![server, limit.min(i64::MAX as usize) as i64],
                |row| row.get::<_, String>(0),
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        rows.into_iter()
            .map(|v| Ok(serde_json::from_str::<Invocation>(&v)?.receipt))
            .collect()
    }
    pub fn pending(&self, server: &str) -> Result<Vec<McpReceipt>> {
        let db = self.db()?;
        let mut query=db.prepare("SELECT body FROM mcp_invocations WHERE server_id=?1 AND json_extract(body,'$.receipt.status') NOT IN ('completed','failed','cancelled')")?;
        let rows = query
            .query_map([server], |row| row.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        rows.into_iter()
            .map(|v| Ok(serde_json::from_str::<Invocation>(&v)?.receipt))
            .collect()
    }
    pub fn cancellable_task_ids(&self) -> Result<Vec<String>> {
        let db = self.db()?;
        // Only the bulk-cancellation consumer needs this index. Ordinary MCP
        // startup must not scan retained invocations for a license-only path.
        db.execute_batch("CREATE INDEX IF NOT EXISTS mcp_invocations_cancellable_tasks ON mcp_invocations(id) WHERE json_extract(body,'$.receipt.task_id') IS NOT NULL AND json_extract(body,'$.receipt.status') IN ('task','input_required') AND COALESCE(json_extract(body,'$.receipt.cancel_requested'),0)=0;")?;
        let mut query = db.prepare("SELECT id FROM mcp_invocations WHERE json_extract(body,'$.receipt.task_id') IS NOT NULL AND json_extract(body,'$.receipt.status') IN ('task','input_required') AND COALESCE(json_extract(body,'$.receipt.cancel_requested'),0)=0 ORDER BY id")?;
        let ids = query.query_map([], |row| row.get(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(ids)
    }
    pub fn session(
        &self,
        id: &str,
        authority: &str,
    ) -> Result<Option<Session>> {
        let row: Option<String> = self
            .db()?
            .query_row(
                "SELECT body FROM mcp_sessions WHERE server_id=?1 AND authority=?2",
                params![id, authority],
                |row| row.get(0),
            )
            .optional()?;
        row.map(|v| Session::decode(&v)).transpose()
    }
    pub fn save_session(
        &self,
        id: &str,
        authority: &str,
        session: &Session,
    ) -> Result<()> {
        self.db()?.execute("INSERT INTO mcp_sessions VALUES (?1,?2,?3) ON CONFLICT(server_id) DO UPDATE SET authority=excluded.authority,body=excluded.body",params![id,authority,serde_json::to_string(session)?])?;
        Ok(())
    }
    pub fn discovery(&self, id: &str) -> Result<Option<crate::McpDiscovery>> {
        let row: Option<String> = self
            .db()?
            .query_row(
                "SELECT body FROM mcp_discovery WHERE server_id=?1",
                [id],
                |row| row.get(0),
            )
            .optional()?;
        row.map(|v| Ok(serde_json::from_str(&v)?)).transpose()
    }
    pub fn save_discovery(&self, value: &crate::McpDiscovery) -> Result<()> {
        self.db()?.execute("INSERT INTO mcp_discovery VALUES (?1,?2) ON CONFLICT(server_id) DO UPDATE SET body=excluded.body",params![value.server_id,serde_json::to_string(value)?])?;
        Ok(())
    }
}
pub(crate) fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::McpPackageState;
    use std::time::Instant;

    fn invocation(id: &str, status: &str) -> Invocation {
        Invocation {
            receipt: McpReceipt {
                invocation_id: id.into(),
                server_id: "server".into(),
                method: "tools/call".into(),
                status: status.into(),
                ..Default::default()
            },
            request: McpRequest {
                invocation_id: id.into(),
                method: "tools/call".into(),
                ..Default::default()
            },
            authority: "authority".into(),
            credentials: String::new(),
            input_sent: BTreeSet::new(),
            next_poll_ms: 0,
            read_only: false,
            task_capable: false,
            dispatch_connection_id: None,
        }
    }

    #[test]
    fn reopen_uses_saved_read_semantics_and_preserves_uncertain_tasks_and_writes() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("mcp.sqlite");
        let store = Store::open(&path).unwrap();
        for (id, read_only, task_capable, task_id) in [
            ("read", true, false, None),
            ("write", false, false, None),
            ("task-dispatch", true, true, None),
            ("known-task", true, false, Some("original-task")),
        ] {
            let mut value = invocation(id, "dispatching");
            value.read_only = read_only;
            value.task_capable = task_capable;
            value.receipt.task_id = task_id.map(String::from);
            assert!(store.reserve(&value).unwrap());
        }
        let mut legacy = serde_json::to_value(invocation("legacy", "dispatching")).unwrap();
        legacy.as_object_mut().unwrap().remove("read_only");
        legacy.as_object_mut().unwrap().remove("task_capable");
        store.db().unwrap().execute("INSERT INTO mcp_invocations(id,server_id,body) VALUES('legacy','server',?1)",
            [legacy.to_string()]).unwrap();
        drop(store);
        let store = Store::open(&path).unwrap();
        assert_eq!(store.invocation("read").unwrap().receipt.status, "failed");
        for id in ["write", "task-dispatch", "known-task", "legacy"] {
            assert_eq!(store.invocation(id).unwrap().receipt.status, "unknown");
        }
        assert_eq!(store.invocation("known-task").unwrap().receipt.task_id.as_deref(), Some("original-task"));
    }

    #[test]
    fn reopen_recovers_dispatches_without_loading_completed_history() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("mcp.sqlite");
        let store = Store::open(&path).unwrap();
        let payload = "x".repeat(128 * 1024);
        let mut completed = invocation("completed-0", "completed");
        completed.receipt.result = Some(serde_json::json!({
            "content": [{"type": "text", "text": payload}],
        }));
        for index in 0..512 {
            let id = format!("completed-{index}");
            completed.receipt.invocation_id = id.clone();
            completed.request.invocation_id = id;
            assert!(store.reserve(&completed).unwrap());
        }
        let untouched: Vec<_> = [
            "unknown",
            "input_required",
            "authorization_required",
            "queued",
        ]
        .into_iter()
        .map(|status| {
            let mut value = invocation(status, status);
            value.receipt.task_id = Some(format!("task-{status}"));
            value.next_poll_ms = 12_345;
            value.input_sent.insert("original-input".into());
            assert!(store.reserve(&value).unwrap());
            value
        })
        .collect();
        for id in ["dispatch-1", "dispatch-2"] {
            assert!(store.reserve(&invocation(id, "dispatching")).unwrap());
        }
        let mut active = McpPackageState {
            package_ref: "plugin/active@1".into(),
            state: "active".into(),
            ..Default::default()
        };
        store.save_package(&mut active).unwrap();
        let mut activating = McpPackageState {
            package_ref: "plugin/starting@1".into(),
            state: "activating".into(),
            ..Default::default()
        };
        store.save_package(&mut activating).unwrap();

        let started = Instant::now();
        let history = store.list(None, usize::MAX).unwrap();
        let old_hydration = started.elapsed();
        assert_eq!(history.len(), 518);
        drop(history);
        // An existing installation has not built the recovery index yet.
        store
            .db()
            .unwrap()
            .execute_batch("DROP INDEX mcp_invocations_dispatching")
            .unwrap();
        drop(store);
        let started = Instant::now();
        let store = Store::open(&path).unwrap();
        let first_open = started.elapsed();
        let recovered: Vec<_> = ["dispatch-1", "dispatch-2"]
            .into_iter()
            .map(|id| {
                let value = store.invocation(id).unwrap();
                assert_eq!(value.receipt.status, "unknown");
                assert_eq!(
                    value.receipt.error.as_ref().unwrap().message,
                    "MCP transport: host stopped during dispatch; original request will not be replayed"
                );
                assert_eq!(value.request.invocation_id, id);
                value
            })
            .collect();
        assert_eq!(store.package(&active.package_ref).unwrap().unwrap(), active);
        let failed = store.package(&activating.package_ref).unwrap().unwrap();
        assert_eq!(failed.state, "failed");
        assert_eq!(
            failed.errors["activation"].message,
            "MCP transport: host stopped during activation; reactivate the selected version"
        );
        drop(store);

        let started = Instant::now();
        let store = Store::open(&path).unwrap();
        let indexed_open = started.elapsed();
        for value in untouched.iter().chain(&recovered) {
            let actual = store.invocation(&value.receipt.invocation_id).unwrap();
            assert_eq!(
                serde_json::to_value(actual).unwrap(),
                serde_json::to_value(value).unwrap()
            );
        }
        for index in 0..512 {
            let id = format!("completed-{index}");
            completed.receipt.invocation_id = id.clone();
            completed.request.invocation_id = id.clone();
            let body: String = store
                .db()
                .unwrap()
                .query_row(
                    "SELECT body FROM mcp_invocations WHERE id=?1",
                    [&id],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(body, serde_json::to_string(&completed).unwrap());
        }
        assert_eq!(store.package(&failed.package_ref).unwrap().unwrap(), failed);
        let db = store.db().unwrap();
        let plan: String = db.query_row(
            "EXPLAIN QUERY PLAN SELECT id FROM mcp_invocations WHERE json_extract(body,'$.receipt.status')='dispatching'",
            [], |row| row.get(3),
        ).unwrap();
        assert!(
            plan.contains("USING INDEX mcp_invocations_dispatching"),
            "{plan}"
        );
        println!("512 completed replies, 64 MiB payload: old history hydration={old_hydration:?}; first indexed open={first_open:?}; subsequent indexed open={indexed_open:?}; {plan}");
    }
}
