mod archive;
use super::{invalid, portable, safe_relative, valid_digest, Entry, Manifest};
use crate::{storage, LocalExecutor, Result, Workspace};
use aros_protocol::{DirectoryEntry, DirectoryListing, DirectoryPage, EntryKind};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use std::{
    collections::{BTreeMap, HashSet, VecDeque},
    fs::{self, File},
    io,
    ops::Bound,
    path::{Component, Path, PathBuf},
};

/// A read-only view of one captured tree. Paths and links are resolved entirely
/// in the manifest; current workspace contents never supply missing history.
/// The caller can retain this view while serving a document and its resources.
pub struct SnapshotView {
    id: String,
    store: PathBuf,
    entries: BTreeMap<String, Entry>,
}

impl LocalExecutor {
    /// Open history within a caller-selected workspace scope. A shared Session
    /// can only open captures inside that Session, not a wider user capture.
    pub fn snapshot_view(&self, id: &str, scope: &Workspace) -> Result<SnapshotView> {
        self.workspace_scope(scope)?;
        let _store_lock = self.snapshot_store_lock(false)?;
        if !valid_digest(id) {
            return Err(invalid("invalid snapshot identity"));
        }
        let store = self.state_root.join("snapshots");
        let encoded = fs::read(store.join("manifests").join(format!("{id}.json")))?;
        if storage::sha256(&encoded) != id {
            return Err(invalid("snapshot manifest digest mismatch"));
        }
        let manifest: Manifest = serde_json::from_slice(&encoded)?;
        if !matches!(manifest.version, 1 | 2) {
            return Err(invalid("unsupported snapshot version"));
        }
        // The private store establishes ownership. source_root records the
        // capture's provenance; it can differ after transferring this history.
        let relative = Path::new(&manifest.relative_path);
        if relative != Path::new(".") && !safe_relative(relative) {
            return Err(invalid("unsafe snapshot capture root"));
        }
        let captured = if relative == Path::new(".") {
            self.workspace.root().to_owned()
        } else {
            self.workspace.root().join(relative)
        };
        if !captured.starts_with(scope.root()) {
            return Err(invalid(
                "snapshot capture is outside the selected workspace scope",
            ));
        }
        let mut entries = BTreeMap::new();
        for entry in manifest.entries {
            if !safe_relative(Path::new(&entry.path)) {
                return Err(invalid("unsafe snapshot entry path"));
            }
            let key = portable(&Path::new(&entry.path).components().collect::<PathBuf>())?;
            if entries.insert(key, entry).is_some() {
                return Err(invalid("duplicate snapshot entry path"));
            }
        }
        Ok(SnapshotView {
            id: id.into(),
            store,
            entries,
        })
    }
}

enum Part {
    Name(String),
    Parent,
    EndLink(String),
}

fn parts(path: &str) -> Result<VecDeque<Part>> {
    Path::new(path)
        .components()
        .filter_map(|part| match part {
            Component::Normal(name) => Some(
                name.to_str()
                    .map(|name| Part::Name(name.to_owned()))
                    .ok_or_else(|| invalid("snapshot paths must be UTF-8")),
            ),
            Component::ParentDir => Some(Ok(Part::Parent)),
            Component::CurDir => None,
            _ => Some(Err(invalid("snapshot-relative path required"))),
        })
        .collect()
}

impl SnapshotView {
    /// Resolve metadata from this capture, including directory symlinks. No
    /// current file or blob content is read to determine its type.
    pub fn stat(&self, path: &str) -> Result<DirectoryEntry> {
        let resolved = self.resolve(path)?;
        if resolved.is_empty() {
            return Ok(DirectoryEntry {
                path: path.into(),
                kind: EntryKind::Directory,
                size_bytes: 0,
            });
        }
        Ok(metadata(path.into(), self.entry(&resolved.join("/"))?))
    }

    pub fn list(&self, path: &str, max_entries: usize) -> Result<DirectoryListing> {
        let page = self.directory_page(path, None, max_entries.min(10_000))?;
        Ok(DirectoryListing {
            path: page.path,
            entries: page.entries,
            truncated: page.next_cursor.is_some(),
        })
    }

    /// Immutable keyset pages. Cursors retain the capture and directory identity
    /// across HTTP requests; a stale/live cursor cannot select another tree.
    pub fn list_page(
        &self,
        path: &str,
        cursor: Option<&str>,
        max_entries: usize,
    ) -> Result<DirectoryPage> {
        self.directory_page(path, cursor, max_entries.min(1000))
    }

    fn directory_page(
        &self,
        path: &str,
        cursor: Option<&str>,
        max_entries: usize,
    ) -> Result<DirectoryPage> {
        if max_entries == 0 {
            return Err(invalid("directory page size must be positive"));
        }
        let directory = self.resolve(path)?.join("/");
        if !directory.is_empty() && self.entry(&directory)?.kind != "directory" {
            return Err(io::Error::new(
                io::ErrorKind::NotADirectory,
                "snapshot path is not a directory",
            )
            .into());
        }
        let prefix = if directory.is_empty() {
            String::new()
        } else {
            format!("{directory}/")
        };
        let start = if let Some(cursor) = cursor {
            let bytes = URL_SAFE_NO_PAD
                .decode(cursor)
                .map_err(|_| invalid("invalid snapshot directory cursor"))?;
            let (id, cursor_path, cursor_directory, last): (String, String, String, String) =
                serde_json::from_slice(&bytes)
                    .map_err(|_| invalid("invalid snapshot directory cursor"))?;
            if id != self.id
                || cursor_path != path
                || cursor_directory != directory
                || !last
                    .strip_prefix(&prefix)
                    .is_some_and(|name| !name.is_empty() && !name.contains('/'))
            {
                return Err(invalid(
                    "directory cursor belongs to a different snapshot or path",
                ));
            }
            Bound::Excluded(last)
        } else {
            Bound::Included(prefix.clone())
        };
        let mut children = self
            .entries
            .range((start, Bound::Unbounded))
            .take_while(|(key, _)| key.starts_with(&prefix))
            .filter(|(key, _)| !key[prefix.len()..].contains('/'));
        let mut entries = Vec::with_capacity(max_entries);
        let mut last = None;
        for (key, entry) in children.by_ref().take(max_entries) {
            let name = &key[prefix.len()..];
            let logical = if path.is_empty() || path == "." {
                name.into()
            } else {
                format!("{}/{name}", path.trim_end_matches('/'))
            };
            entries.push(metadata(logical, entry));
            last = Some(key);
        }
        let next_cursor = if children.next().is_some() {
            Some(URL_SAFE_NO_PAD.encode(serde_json::to_vec(&(
                &self.id,
                path,
                &directory,
                last.unwrap(),
            ))?))
        } else {
            None
        };
        Ok(DirectoryPage {
            path: path.into(),
            entries,
            next_cursor,
        })
    }

    /// Open only the retained regular blob. Relative symlinks are resolved
    /// within this capture, including directory links used by HTML resources.
    /// External, absolute or uncaptured targets are references without readable
    /// historical bytes; the current filesystem never supplies their contents.
    /// Returned handles are read-only and can be sought for HTTP byte ranges.
    pub fn open_read(&self, path: &str) -> Result<File> {
        self.open_resolved(&self.resolve(path)?)
    }

    /// Read a historical resource only within its selected directory, after
    /// resolving both the directory and file's symlinks in the same manifest.
    pub fn open_read_within(&self, path: &str, root: &str) -> Result<File> {
        let root = self.resolve(root)?;
        if !root.is_empty() && self.entry(&root.join("/"))?.kind != "directory" {
            return Err(invalid("snapshot resource root must be a directory"));
        }
        let resolved = self.resolve(path)?;
        if !resolved.starts_with(&root) {
            return Err(invalid(
                "snapshot file is outside the selected resource directory",
            ));
        }
        self.open_resolved(&resolved)
    }

    fn resolve(&self, path: &str) -> Result<Vec<String>> {
        let mut pending = parts(path)?;
        let mut resolved: Vec<String> = Vec::new();
        let mut links = HashSet::new();
        while let Some(part) = pending.pop_front() {
            if let Part::EndLink(link) = part {
                links.remove(&link);
                continue;
            }
            if !resolved.is_empty() && self.entry(&resolved.join("/"))?.kind != "directory" {
                return Err(io::Error::new(
                    io::ErrorKind::NotADirectory,
                    "snapshot path traverses a file",
                )
                .into());
            }
            match part {
                Part::Parent => {
                    if resolved.pop().is_none() {
                        return Err(invalid("snapshot path escapes captured tree"));
                    }
                }
                Part::Name(name) => {
                    resolved.push(name);
                    let key = resolved.join("/");
                    let entry = self.entry(&key)?;
                    if entry.kind == "symlink" {
                        if !links.insert(key.clone()) {
                            return Err(invalid("snapshot symlink cycle"));
                        }
                        let target = entry
                            .target
                            .as_deref()
                            .ok_or_else(|| invalid("snapshot link target missing"))?;
                        let mut target = parts(target).map_err(|_| {
                            invalid("snapshot retains this link reference, not its absolute target contents")
                        })?;
                        target.push_back(Part::EndLink(key));
                        target.append(&mut pending);
                        pending = target;
                        resolved.pop();
                    }
                }
                Part::EndLink(_) => unreachable!(),
            }
        }
        Ok(resolved)
    }

    fn open_resolved(&self, resolved: &[String]) -> Result<File> {
        let entry = self.entry(&resolved.join("/"))?;
        if entry.kind != "file" {
            return Err(invalid("snapshot reading requires a regular file"));
        }
        let digest = entry
            .digest
            .as_deref()
            .filter(|value| valid_digest(value))
            .ok_or_else(|| invalid("invalid snapshot blob"))?;
        // Preview grants can retain this parsed view for many minutes. Hold
        // the GC lock only until an actual retained blob handle is open.
        let _store_lock = super::purge::lock_store(&self.store, false)?;
        let _manifest = storage::open_regular(
            &self
                .store
                .join("manifests")
                .join(format!("{}.json", self.id)),
        )?;
        let file = storage::open_regular(&self.store.join("blobs").join(digest))?;
        if file.metadata()?.len() != entry.bytes {
            return Err(invalid("snapshot blob length mismatch"));
        }
        Ok(file)
    }

    fn entry(&self, path: &str) -> Result<&Entry> {
        self.entries.get(path).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("file is not in this snapshot: {path}"),
            )
            .into()
        })
    }
}

fn metadata(path: String, entry: &Entry) -> DirectoryEntry {
    DirectoryEntry {
        path,
        kind: match entry.kind.as_str() {
            "directory" => EntryKind::Directory,
            "file" => EntryKind::File,
            "symlink" => EntryKind::Symlink,
            _ => EntryKind::Other,
        },
        size_bytes: entry.bytes,
    }
}
