//! Reclaim only blobs named by the selected immutable captures. A store lock
//! lets captures/readers coexist while excluding manifest removal and GC.
use super::{invalid, safe_relative, valid_digest, Manifest};
use crate::{storage, LocalExecutor, Result, Workspace};
use aros_protocol::WorkspaceSnapshotPurgeRef;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fs::{self, File},
    io,
    path::Path,
};

#[derive(Serialize, Deserialize)]
pub(crate) struct SnapshotPurgePlan {
    pub(crate) ids: Vec<String>,
    candidates: BTreeSet<String>,
    #[serde(default)]
    capture_roots: BTreeSet<String>,
    pub(crate) detached: bool,
    pub(crate) reclaimed_blobs: u64,
}

impl LocalExecutor {
    pub(crate) fn snapshot_store_lock(&self, exclusive: bool) -> Result<File> {
        let root = self.state_root.join("snapshots");
        fs::create_dir_all(&root)?;
        lock_store(&root, exclusive)
    }

    /// Caller holds the exclusive store lock through saving this plan. Once a
    /// manifest is gone, this durable candidate set still permits full cleanup.
    pub(crate) fn prepare_snapshot_purge(
        &self,
        scope: &Workspace,
        selected: &[WorkspaceSnapshotPurgeRef],
    ) -> Result<SnapshotPurgePlan> {
        let mut ids = BTreeSet::new();
        let mut candidates = BTreeSet::new();
        for item in selected {
            if !valid_digest(&item.snapshot_id) || !ids.insert(item.snapshot_id.clone()) {
                return Err(invalid(
                    "snapshot purge requires distinct valid snapshot identities",
                ));
            }
            let relative = Path::new(&item.relative_path);
            if relative != Path::new(".") && !safe_relative(relative) {
                return Err(invalid("unsafe snapshot capture root"));
            }
            if !self
                .workspace
                .root()
                .join(relative)
                .starts_with(scope.root())
            {
                return Err(invalid(
                    "snapshot capture is outside the selected workspace scope",
                ));
            }
            let path = self
                .state_root
                .join("snapshots/manifests")
                .join(format!("{}.json", item.snapshot_id));
            let Some(manifest) = read_manifest(&path, &item.snapshot_id)? else {
                continue;
            };
            if manifest.relative_path != item.relative_path {
                return Err(invalid(
                    "snapshot purge relative_path does not match the captured manifest",
                ));
            }
            collect_blobs(&manifest, &mut candidates, None)?;
        }
        Ok(SnapshotPurgePlan {
            ids: ids.into_iter().collect(),
            candidates,
            capture_roots: selected.iter().map(|item| item.relative_path.clone()).collect(),
            detached: selected.is_empty(),
            reclaimed_blobs: 0,
        })
    }

    /// Move unreferenced selected blobs into command-owned quarantine while the
    /// store is locked. The caller persists detached/count before deleting that
    /// quarantine, making a crash between rename and receipt recoverable.
    pub(crate) fn detach_snapshot_assets(
        &self,
        plan: &mut SnapshotPurgePlan,
        key: &str,
    ) -> Result<()> {
        if plan.detached {
            return Ok(());
        }
        let store = self.state_root.join("snapshots");
        let manifests = store.join("manifests");
        let selected: BTreeSet<_> = plan.ids.iter().map(String::as_str).collect();
        let mut retained = BTreeSet::new();
        if !plan.candidates.is_empty() {
            match fs::read_dir(&manifests) {
                Ok(entries) => {
                    for entry in entries {
                        let entry = entry?;
                        let name = entry.file_name();
                        let name = name.to_string_lossy();
                        let Some(id) = name.strip_suffix(".json").filter(|id| valid_digest(id))
                        else {
                            continue;
                        };
                        if !selected.contains(id) {
                            if let Some(manifest) = read_manifest(&entry.path(), id)? {
                                collect_blobs(&manifest, &mut retained, Some(&plan.candidates))?;
                                if retained.len() == plan.candidates.len() {
                                    break;
                                }
                            }
                        }
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => (),
                Err(error) => return Err(error.into()),
            }
        }
        for root in &plan.capture_roots {
            super::candidates::forget(&store, root, &selected)?;
        }
        for id in &plan.ids {
            let path = manifests.join(format!("{id}.json"));
            if plan.capture_roots.is_empty() {
                if let Some(manifest) = read_manifest(&path, id)? {
                    super::candidates::forget(&store, &manifest.relative_path, &selected)?;
                }
            }
            remove_file(&path)?;
            remove_file(&manifests.join(format!("{id}.meta.json")))?;
        }
        let quarantine = store.join("purges").join(key);
        fs::create_dir_all(&quarantine)?;
        let blobs = store.join("blobs");
        for digest in plan.candidates.difference(&retained) {
            let source = blobs.join(digest);
            let target = quarantine.join(digest);
            if target.try_exists()? {
                continue;
            }
            match fs::rename(&source, &target) {
                Ok(()) => (),
                Err(error) if error.kind() == io::ErrorKind::NotFound => (),
                Err(error) => return Err(error.into()),
            }
        }
        // Files moved by an interrupted attempt are counted too. A later
        // capture creates its own live blob; cleanup touches only quarantine.
        plan.reclaimed_blobs = fs::read_dir(&quarantine)?
            .collect::<io::Result<Vec<_>>>()?
            .len() as u64;
        #[cfg(unix)]
        for directory in [&manifests, &blobs, &quarantine] {
            if directory.is_dir() {
                File::open(directory)?.sync_all()?;
            }
        }
        plan.detached = true;
        Ok(())
    }

    pub(crate) fn clean_snapshot_quarantine(&self, key: &str) -> Result<()> {
        match fs::remove_dir_all(self.state_root.join("snapshots/purges").join(key)) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
}

fn read_manifest(path: &Path, id: &str) -> Result<Option<Manifest>> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if storage::sha256(&bytes) != id {
        return Err(invalid("snapshot manifest digest mismatch"));
    }
    let manifest: Manifest = serde_json::from_slice(&bytes)?;
    if !matches!(manifest.version, 1 | 2) {
        return Err(invalid("unsupported snapshot version"));
    }
    Ok(Some(manifest))
}
fn collect_blobs(
    manifest: &Manifest,
    result: &mut BTreeSet<String>,
    candidates: Option<&BTreeSet<String>>,
) -> Result<()> {
    for entry in &manifest.entries {
        if entry.kind == "file" {
            let digest = entry
                .digest
                .as_deref()
                .filter(|value| valid_digest(value))
                .ok_or_else(|| invalid("snapshot file has an invalid blob identity"))?;
            if candidates.is_none_or(|selected| selected.contains(digest)) {
                result.insert(digest.into());
            }
        }
    }
    Ok(())
}
fn remove_file(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// The caller controls how long the actual store operation needs the lock.
pub(super) fn lock_store(root: &Path, exclusive: bool) -> Result<File> {
    let lock = crate::process::open_lock(&root.join(".store.lock"))?;
    if exclusive {
        fs2::FileExt::lock_exclusive(&lock)?;
    } else {
        fs2::FileExt::lock_shared(&lock)?;
    }
    Ok(lock)
}
