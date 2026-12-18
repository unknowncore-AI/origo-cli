//! Session lifecycle cleanup. Research freezes ownership before calling this
//! endpoint; Execution owns native paths and replayable physical removal.
use super::{invalid, native};
use crate::{
    snapshot::SnapshotPurgePlan, storage, ExecutionError, LocalExecutor, Result, Workspace,
};
use aros_protocol::{WorkspaceSessionAssetsPurgeReceipt, WorkspaceSessionAssetsPurgeRequest};
use serde::{Deserialize, Serialize};
use std::{
    fs, io,
    path::{Component, Path},
};

#[derive(Serialize, Deserialize)]
struct RootPlan {
    path: String,
    staging: String,
    parent_identity: Option<String>,
    identity: Option<String>,
    detached: bool,
}
#[derive(Serialize, Deserialize)]
struct PurgeRecord {
    payload: String,
    roots: Vec<RootPlan>,
    snapshots: SnapshotPurgePlan,
    completed: bool,
}

impl LocalExecutor {
    pub fn purge_session_assets_in_workspace(
        &self,
        workspace: &Workspace,
        request: &WorkspaceSessionAssetsPurgeRequest,
    ) -> Result<WorkspaceSessionAssetsPurgeReceipt> {
        let scope = self.workspace_scope(workspace)?;
        if request.command_id.is_empty() || request.command_id.len() > 256 {
            return Err(invalid("purge command_id must contain 1-256 bytes"));
        }
        let session_path = Path::new(&request.session_id);
        if session_path.components().count() != 1
            || !matches!(session_path.components().next(), Some(Component::Normal(_)))
            || request.session_id.contains(['/', '\\'])
        {
            return Err(invalid("purge requires a single Session identity"));
        }
        let expected = format!("Sessions/{}", request.session_id);
        if request.roots.len() > 1 || request.roots.iter().any(|root| root != &expected) {
            return Err(invalid(
                "only the selected Session's standard Sessions/<id> root can be purged",
            ));
        }
        let commands = self.state_root.join("session-assets-purge");
        fs::create_dir_all(&commands)?;
        let key = storage::sha256(request.command_id.as_bytes());
        let path = commands.join(format!("{key}.json"));
        let lock = crate::process::open_lock(&commands.join(format!("{key}.lock")))?;
        fs2::FileExt::lock_exclusive(&lock)?;
        let payload = storage::sha256(&serde_json::to_vec(&(scope, request))?);
        let mut record: PurgeRecord = match storage::read_json(&path) {
            Ok(record) => record,
            Err(ExecutionError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
                let roots = request
                    .roots
                    .iter()
                    .map(|root| self.prepare_session_root(workspace, root, &key))
                    .collect::<Result<Vec<_>>>()?;
                let _store_lock = if request.snapshots.is_empty() {
                    None
                } else {
                    Some(self.snapshot_store_lock(true)?)
                };
                let snapshots = self.prepare_snapshot_purge(workspace, &request.snapshots)?;
                let record = PurgeRecord {
                    payload: payload.clone(),
                    roots,
                    snapshots,
                    completed: false,
                };
                storage::write_json(&path, &record)?;
                record
            }
            Err(error) => return Err(error),
        };
        if record.payload != payload {
            return Err(invalid("purge command_id already has a different request"));
        }
        if !record.completed {
            if !record.snapshots.detached {
                let _store_lock = self.snapshot_store_lock(true)?;
                self.detach_snapshot_assets(&mut record.snapshots, &key)?;
                storage::write_json(&path, &record)?;
            }
            self.clean_snapshot_quarantine(&key)?;
            for index in 0..record.roots.len() {
                if !record.roots[index].detached {
                    detach_root(workspace, &mut record.roots[index])?;
                    storage::write_json(&path, &record)?;
                }
                clean_root(workspace, &record.roots[index])?;
            }
            record.completed = true;
            storage::write_json(&path, &record)?;
        }
        Ok(WorkspaceSessionAssetsPurgeReceipt {
            command_id: request.command_id.clone(),
            session_id: request.session_id.clone(),
            roots: request.roots.clone(),
            snapshot_ids: record.snapshots.ids,
            reclaimed_blobs: record.snapshots.reclaimed_blobs,
        })
    }

    fn prepare_session_root(
        &self,
        workspace: &Workspace,
        path: &str,
        key: &str,
    ) -> Result<RootPlan> {
        let original = workspace.root().join(path);
        if self.state_root.starts_with(&original) {
            return Err(invalid("Session purge root contains execution state"));
        }
        let parent = original.parent().expect("standard Session path");
        let parent_relative = parent
            .strip_prefix(workspace.root())
            .expect("Session parent");
        let parent_metadata = match workspace.root_directory.symlink_metadata(parent_relative) {
            Ok(value) => Some(value),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        if let Some(meta) = &parent_metadata {
            if !meta.is_dir() || meta.file_type().is_symlink() {
                return Err(invalid("managed Sessions parent must be a real directory"));
            }
            if workspace.entry_path(path)? != original {
                return Err(invalid(
                    "Session purge root is not the standard managed location",
                ));
            }
        }
        let target = parent_metadata
            .as_ref()
            .map(|_| workspace.write_target(&original))
            .transpose()?;
        let existing = target
            .as_ref()
            .map(|target| target.metadata())
            .transpose()?
            .flatten();
        if existing
            .as_ref()
            .is_some_and(|meta| !meta.is_dir() && !meta.file_type().is_symlink())
        {
            return Err(invalid(
                "Session purge root must be a directory or directory link",
            ));
        }
        Ok(RootPlan {
            path: path.into(),
            staging: format!("Sessions/.aros-purge-{key}"),
            parent_identity: target
                .as_ref()
                .map(|target| target.directory_identity())
                .transpose()?,
            identity: existing
                .map(|_| target.as_ref().expect("existing Session parent").identity())
                .transpose()?,
            detached: false,
        })
    }
}

fn detach_root(workspace: &Workspace, plan: &mut RootPlan) -> Result<()> {
    let Some(expected) = &plan.identity else {
        plan.detached = true;
        return Ok(());
    };
    let original = bind_root(workspace, plan)?;
    let _lock = original.lock()?;
    let staging = original.sibling(Path::new(&plan.staging).file_name().expect("purge staging"));
    if staging.metadata()?.is_some() {
        if staging.identity()? != *expected {
            return Err(conflict("purge staging identity changed"));
        }
    } else if original.metadata()?.is_some() {
        if original.identity()? != *expected {
            return Err(conflict(
                "Session root was replaced after this purge was prepared",
            ));
        }
        native::rename_exclusive_at(&original, &staging)?;
        original.sync_directory()?;
    }
    plan.detached = true;
    Ok(())
}

fn clean_root(workspace: &Workspace, plan: &RootPlan) -> Result<()> {
    if plan.identity.is_none() {
        return Ok(());
    }
    let original = bind_root(workspace, plan)?;
    let staging = original.sibling(Path::new(&plan.staging).file_name().expect("purge staging"));
    let Some(meta) = staging.metadata()? else {
        return Ok(());
    };
    if Some(staging.identity()?) != plan.identity {
        return Err(conflict("purge staging identity changed"));
    }
    if meta.file_type().is_symlink() {
        native::remove_link_at(&staging, &meta)?;
    } else {
        staging.directory.remove_dir_all(&staging.name)?;
    }
    staging.sync_directory()?;
    Ok(())
}
fn bind_root(workspace: &Workspace, plan: &RootPlan) -> Result<storage::FileTarget> {
    let original = workspace.root().join(&plan.path);
    if workspace.entry_path(&plan.path)? != original {
        return Err(conflict("managed Sessions parent changed during purge"));
    }
    let target = workspace.write_target(&original)?;
    if Some(target.directory_identity()?) != plan.parent_identity {
        return Err(conflict("managed Sessions parent changed during purge"));
    }
    Ok(target)
}
fn conflict(message: &str) -> ExecutionError {
    ExecutionError::FileOperationConflict(message.into())
}
