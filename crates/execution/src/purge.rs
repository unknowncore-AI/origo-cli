//! Delete only terminal, explicitly owned execution records. The request and
//! native owner remain authoritative until cleanup has completed.
use crate::{
    platform, process::open_lock, storage, BackendConfig, ExecutionError, LocalExecutor, Result,
};
use aros_protocol::{ExecutionReceipt, ExecutionRequest};
use fs2::FileExt;
use rusqlite::OptionalExtension;
use std::{fs, io};

impl LocalExecutor {
    /// Include completed executions: the active ordering index alone is not a
    /// complete deletion set. No workspace file or unrelated native job is read.
    pub fn all_owned_execution_ids(&self, runs: &[String]) -> Result<Vec<String>> {
        let db = self.index.lock().unwrap();
        let mut result = Vec::new();
        for run in runs {
            let mut query = db
                .prepare("SELECT id FROM execution_order WHERE run_id=?1 ORDER BY seq")
                .map_err(|e| io::Error::other(e.to_string()))?;
            result.extend(
                query
                    .query_map([run], |r| r.get::<_, String>(0))
                    .map_err(|e| io::Error::other(e.to_string()))?
                    .collect::<std::result::Result<Vec<_>, _>>()
                    .map_err(|e| io::Error::other(e.to_string()))?,
            );
        }
        Ok(result)
    }

    pub fn pending_owned_purge_ids(&self, runs: &[String]) -> Result<Vec<String>> {
        let mut pending = Vec::new();
        for id in self.all_owned_execution_ids(runs)? {
            let directory = self.execution_dir(&id)?;
            if !directory.exists() {
                continue;
            }
            match storage::read_json::<ExecutionReceipt>(&directory.join("receipt.json")) {
                Ok(receipt) if receipt.status.is_terminal() => (),
                Ok(_) => pending.push(id),
                Err(ExecutionError::Io(e)) if e.kind() == io::ErrorKind::NotFound => {
                    if directory.join("request.json").exists() {
                        pending.push(id);
                    }
                }
                Err(e) => return Err(e),
            }
        }
        Ok(pending)
    }

    /// False means the native owner has not released a terminal receipt yet.
    /// Repeating this operation also finishes an interrupted directory removal.
    pub fn purge_owned_execution(&self, id: &str, runs: &[String]) -> Result<bool> {
        let directory = self.execution_dir(id)?;
        let dispatch = self.dispatch_lock()?;
        let indexed: Option<Option<String>> = self
            .index
            .lock()
            .unwrap()
            .query_row(
                "SELECT run_id FROM execution_order WHERE id=?1",
                [id],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| io::Error::other(e.to_string()))?;
        if indexed
            .as_ref()
            .is_some_and(|owner| owner.as_ref().is_none_or(|run| !runs.contains(run)))
        {
            return Err(ExecutionError::ExecutionConflict(id.into()));
        }
        if !directory.exists() {
            let tomb = self
                .state_root
                .join("executions")
                .join(format!(".purged-{id}"));
            if tomb.exists() {
                fs::remove_dir_all(tomb)?;
            }
            self.remove_execution_index(id)?;
            return Ok(true);
        }
        let owner = open_lock(&directory.join("owner.lock"))?;
        match FileExt::try_lock_exclusive(&owner) {
            Ok(()) => (),
            Err(error) if platform::lock_is_contended(&error) => return Ok(false),
            Err(error) => return Err(error.into()),
        }
        let request: Option<ExecutionRequest> =
            match storage::read_json(&directory.join("request.json")) {
                Ok(request) => Some(request),
                Err(ExecutionError::Io(e))
                    if e.kind() == io::ErrorKind::NotFound && indexed.is_some() =>
                {
                    None
                }
                Err(e) => return Err(e),
            };
        let receipt = if let Some(request) = request {
            if request
                .run_id
                .as_ref()
                .is_none_or(|run| !runs.contains(run))
            {
                return Err(ExecutionError::ExecutionConflict(id.into()));
            }
            let receipt: ExecutionReceipt = storage::read_json(&directory.join("receipt.json"))?;
            if !receipt.status.is_terminal() {
                return Ok(false);
            }
            Some(receipt)
        } else {
            None
        };
        // A backend call can be slow; do not hold user-wide admission over it.
        drop(dispatch);
        if let Some(receipt) = receipt {
            match self.stored_backend(&directory)? {
                BackendConfig::Local { .. } => (),
                backend @ BackendConfig::Ssh { .. } => {
                    if !crate::backends::ssh::purge(&backend, &directory, &receipt)? {
                        return Ok(false);
                    }
                }
                backend @ BackendConfig::Container { .. } => {
                    if !crate::backends::container::purge(&backend, &directory, &receipt)? {
                        return Ok(false);
                    }
                }
            }
        }
        if !self.release_resources_for_purge(&directory)? {
            return Ok(false);
        }
        // Rename under admission before releasing the lease. A crash leaves a
        // recognizable tomb directory, not a partially readable native record.
        let dispatch = self.dispatch_lock()?;
        let tomb = self
            .state_root
            .join("executions")
            .join(format!(".purged-{id}"));
        let retired = self.state_root.join("purged-executions");
        fs::create_dir_all(&retired)?;
        storage::atomic_write(&retired.join(id), b"")?;
        drop(owner);
        if tomb.exists() {
            fs::remove_dir_all(&tomb)?;
        }
        fs::rename(&directory, &tomb)?;
        drop(dispatch);
        fs::remove_dir_all(tomb)?;
        self.remove_execution_index(id)?;
        Ok(true)
    }

    fn remove_execution_index(&self, id: &str) -> Result<()> {
        self.index
            .lock()
            .unwrap()
            .execute("DELETE FROM execution_order WHERE id=?1", [id])
            .map_err(|e| io::Error::other(e.to_string()))?;
        Ok(())
    }
}
