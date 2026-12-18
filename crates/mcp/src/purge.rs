//! Run-owned invocation deletion. Service definitions and remote task authority
//! remain with MCP; an acknowledged cancel alone is not terminal evidence.
use crate::{terminal, McpError, McpRegistry, McpRequest, Result};
use rusqlite::{params, Connection};

pub(crate) fn check_request(db: &Connection, request: &McpRequest) -> Result<()> {
    let retired: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM mcp_purged_invocations WHERE id=?1) OR EXISTS(SELECT 1 FROM mcp_purged_runs WHERE run_id=?2)",
        params![request.invocation_id, request.run_id], |row|row.get(0))?;
    if retired {
        return Err(McpError::Conflict(
            "MCP invocation belongs to permanently deleted research".into(),
        ));
    }
    Ok(())
}

impl McpRegistry {
    fn run_invocations(&self, runs: &[String]) -> Result<Vec<(String, bool)>> {
        let db = self.store.db()?;
        let mut q=db.prepare("SELECT id,json_extract(body,'$.receipt.status') IN ('completed','failed','cancelled') FROM mcp_invocations WHERE json_extract(body,'$.request.run_id') IN (SELECT value FROM json_each(?1)) ORDER BY id")?;
        let rows = q
            .query_map([serde_json::to_string(runs)?], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Pure receipt projection, with no remote observation or cancellation.
    pub fn pending_run_invocations(&self, runs: &[String]) -> Result<Vec<String>> {
        Ok(self
            .run_invocations(runs)?
            .into_iter()
            .filter_map(|(id, done)| (!done).then_some(id))
            .collect())
    }

    /// Persist admission closure before waiting for an already dispatched call.
    pub fn freeze_run_purge(&self, runs: &[String]) -> Result<()> {
        let mut db = self.store.db()?;
        let tx = db.transaction()?;
        for run in runs {
            tx.execute(
                "INSERT OR IGNORE INTO mcp_purged_runs(run_id) VALUES(?1)",
                [run],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Advance each existing remote task once through its original cancel/poll
    /// methods. A busy call remains pending; unknown outcomes return their error.
    pub async fn advance_run_purge(&self, runs: &[String]) -> Result<()> {
        let mut failure = None;
        for (id, done) in self.run_invocations(runs)? {
            if done {
                continue;
            }
            let lock = self.invocation_lock(&id)?;
            let Ok(guard) = lock.try_lock() else {
                continue;
            };
            let result = self.cancel_locked(&id).await;
            drop(guard);
            match result {
                Ok(receipt) if !terminal(&receipt) && receipt.task_id.is_some() => {
                    if let Err(error) = self.poll(&id).await {
                        failure.get_or_insert(error);
                    }
                }
                Err(error) => {
                    failure.get_or_insert(error);
                }
                _ => (),
            }
        }
        failure.map_or(Ok(()), Err)
    }

    /// Remove terminal local request/result copies under the invocation owner.
    /// Original remote operations and shared service configuration are untouched.
    pub fn purge_run_invocations(&self, runs: &[String]) -> Result<Vec<String>> {
        self.freeze_run_purge(runs)?;
        let mut pending = Vec::new();
        for (id, _) in self.run_invocations(runs)? {
            let lock = self.invocation_lock(&id)?;
            let Ok(_guard) = lock.try_lock() else {
                pending.push(id);
                continue;
            };
            let invocation = self.store.invocation(&id)?;
            if !terminal(&invocation.receipt) {
                pending.push(id);
                continue;
            }
            let mut db = self.store.db()?;
            let tx = db.transaction()?;
            tx.execute(
                "INSERT OR IGNORE INTO mcp_purged_invocations(id) VALUES(?1)",
                [&id],
            )?;
            tx.execute("DELETE FROM mcp_invocations WHERE id=?1", [&id])?;
            tx.commit()?;
        }
        Ok(pending)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{store::Invocation, McpReceipt};
    use std::{collections::BTreeSet, sync::Arc};

    #[tokio::test]
    async fn queued_authorization_cannot_dispatch_after_run_deletion_is_accepted() {
        let root = tempfile::tempdir().unwrap();
        let registry = McpRegistry::open(
            root.path().join("mcp.sqlite"),
            root.path(),
            Arc::new(|_| Ok(String::new())),
        )
        .unwrap();
        let mut queued = Invocation {
            receipt: McpReceipt {
                invocation_id: "queued".into(),
                run_id: Some("run".into()),
                status: "authorization_required".into(),
                ..Default::default()
            },
            request: McpRequest {
                invocation_id: "queued".into(),
                run_id: Some("run".into()),
                ..Default::default()
            },
            authority: String::new(),
            credentials: String::new(),
            input_sent: BTreeSet::new(),
            next_poll_ms: 0,
            read_only: false,
            task_capable: false,
            dispatch_connection_id: None,
        };
        registry.store.reserve(&queued).unwrap();
        registry.freeze_run_purge(&["run".into()]).unwrap();
        queued.receipt.status = "dispatching".into();
        assert!(registry.store.save(&mut queued).is_err());
        assert_eq!(
            registry.receipt("queued").unwrap().status,
            "authorization_required"
        );
        registry.advance_run_purge(&["run".into()]).await.unwrap();
        assert_eq!(registry.receipt("queued").unwrap().status, "cancelled");
        assert!(registry
            .purge_run_invocations(&["run".into()])
            .unwrap()
            .is_empty());
        assert!(registry.store.reserve(&queued).is_err());
    }
}
