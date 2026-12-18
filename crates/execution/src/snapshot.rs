//! Content-addressed workspace captures. Restores always create a new directory.
mod view;
mod purge;
mod staging;
mod candidates;
use candidates::{Candidate, Candidates};
use staging::RestoreStage;
pub(crate) use purge::SnapshotPurgePlan;
use crate::{process::now, storage, ExecutionError, LocalExecutor, Result, Workspace};
use cap_std::fs::{Dir, Metadata, OpenOptions};
use aros_protocol::{
    WorkspaceSnapshot, WorkspaceSnapshotRequest, WorkspaceSnapshotRestore,
    WorkspaceSnapshotRestoreRequest,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Read, Seek, Write};
use std::path::{Component, Path};
pub use view::SnapshotView;

#[derive(Serialize, Deserialize)]
struct Manifest {
    version: u32,
    source_root: String,
    relative_path: String,
    exclude: Vec<String>,
    entries: Vec<Entry>,
}
#[derive(Serialize, Deserialize)]
struct Entry {
    path: String,
    kind: String,
    mode: u32,
    bytes: u64,
    digest: Option<String>,
    target: Option<String>,
    #[serde(default)]
    target_is_directory: bool,
}

fn invalid(message: impl Into<String>) -> ExecutionError {
    io::Error::new(io::ErrorKind::InvalidInput, message.into()).into()
}
fn portable(path: &Path) -> Result<String> {
    path.to_str()
        .map(|s| s.replace(std::path::MAIN_SEPARATOR, "/"))
        .ok_or_else(|| invalid("snapshot paths must be UTF-8"))
}
fn safe_relative(path: &Path) -> bool {
    !path.as_os_str().is_empty() && path.components().all(|c| matches!(c, Component::Normal(_)))
}
fn valid_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|v| v.is_ascii_hexdigit() && !v.is_ascii_uppercase())
}
#[cfg(unix)]
fn mode(metadata: &Metadata) -> u32 {
    use cap_std::fs::MetadataExt;
    metadata.mode() & 0o777
}
#[cfg(not(unix))]
fn mode(metadata: &Metadata) -> u32 {
    if metadata.permissions().readonly() {
        0o444
    } else {
        0o644
    }
}
#[cfg(unix)]
fn set_mode(directory: &Dir, path: &Path, value: u32) -> Result<()> {
    use cap_std::fs::PermissionsExt;
    directory.set_permissions(path, cap_std::fs::Permissions::from_mode(value & 0o777))?;
    Ok(())
}
#[cfg(not(unix))]
fn set_mode(directory: &Dir, path: &Path, value: u32) -> Result<()> {
    let mut p = directory.metadata(path)?.permissions();
    p.set_readonly(value & 0o200 == 0);
    directory.set_permissions(path, p)?;
    Ok(())
}
fn unchanged(before: &Metadata, after: &Metadata) -> bool {
    #[cfg(unix)]
    {
        use cap_std::fs::MetadataExt;
        if before.dev() != after.dev() || before.ino() != after.ino() { return false; }
    }
    before.len() == after.len()
        && before.modified().ok() == after.modified().ok()
        && mode(before) == mode(after)
}

impl LocalExecutor {
    /// Capture a quiescent local tree. Concurrent changes detected during a file
    /// read fail the capture; this is not a filesystem-wide freeze operation.
    /// Exclusions are explicit glob patterns relative to the captured directory.
    pub fn snapshot(&self, request: &WorkspaceSnapshotRequest) -> Result<WorkspaceSnapshot> {
        let command = self.snapshot_command("capture", request.command_id.as_deref(), request)?;
        if let Some((path, _, _)) = &command {
            if let Some(record) = read_record::<WorkspaceSnapshot>(path)? {
                return Ok(record.result);
            }
        }
        let result = self.capture_snapshot(request)?;
        if let Some((path, _command_lock, hash)) = command {
            storage::write_json(
                &path,
                &CommandRecord {
                    payload: hash,
                    published: true,
                    publication_identity: None,
                    result: result.clone(),
                },
            )?;
        }
        Ok(result)
    }
    fn capture_snapshot(&self, request: &WorkspaceSnapshotRequest) -> Result<WorkspaceSnapshot> {
        let _store_lock = self.snapshot_store_lock(false)?;
        let scope = self.workspace.resolve_existing(&request.relative_path)?;
        let directory = self.workspace.open_directory(&scope)?;
        if self.state_root.starts_with(&scope) {
            return Err(invalid(
                "snapshot scope contains execution state; choose a research subdirectory",
            ));
        }
        let mut patterns = globset::GlobSetBuilder::new();
        for pattern in &request.exclude {
            patterns.add(globset::Glob::new(pattern).map_err(|e| invalid(e.to_string()))?);
        }
        let patterns = patterns.build().map_err(|e| invalid(e.to_string()))?;
        let store = self.state_root.join("snapshots");
        let blobs = store.join("blobs");
        fs::create_dir_all(&blobs)?;
        fs::create_dir_all(store.join("manifests"))?;
        let mut manifest = Manifest {
            // Version 2 retains links as references, including targets outside
            // the capture and missing targets. It never captures their bytes.
            version: 2,
            source_root: portable(self.workspace.root())?,
            relative_path: portable(scope.strip_prefix(self.workspace.root()).unwrap())?,
            exclude: request.exclude.clone(),
            entries: Vec::new(),
        };
        if manifest.relative_path.is_empty() {
            manifest.relative_path = ".".into();
        }
        let mut bytes = 0;
        let mut files = 0;
        let mut verified_blobs = HashSet::new();
        let candidates = Candidates::load(&store, &manifest);
        capture(
            &self.workspace,
            &scope,
            &directory,
            Path::new(""),
            &blobs,
            &mut verified_blobs,
            &patterns,
            request.max_bytes,
            &mut bytes,
            &mut files,
            &mut manifest.entries,
            &candidates,
        )?;
        manifest.entries.sort_by(|a, b| a.path.cmp(&b.path));
        let encoded = serde_json::to_vec(&manifest)?;
        let snapshot_id = storage::sha256(&encoded);
        let manifest_path = store.join("manifests").join(format!("{snapshot_id}.json"));
        // Atomic replacement is safe because this identity names these exact bytes.
        storage::atomic_write(&manifest_path, &encoded)?;
        let result = WorkspaceSnapshot {
            snapshot_id: snapshot_id.clone(),
            created_at: now(),
            source_root: manifest.source_root,
            relative_path: manifest.relative_path,
            files,
            bytes,
        };
        storage::write_json(
            &store
                .join("manifests")
                .join(format!("{snapshot_id}.meta.json")),
            &result,
        )?;
        candidates.remember(&snapshot_id);
        Ok(result)
    }

    /// Verify every retained blob before publishing a new tree. Links retain
    /// their recorded targets; external references are not frozen content.
    /// Existing targets and execution state directories are rejected.
    pub fn restore_snapshot(
        &self,
        id: &str,
        target: impl AsRef<Path>,
    ) -> Result<WorkspaceSnapshotRestore> {
        let _store_lock = self.snapshot_store_lock(false)?;
        self.restore_inner(id, target.as_ref(), None)
    }
    pub fn restore_snapshot_command(
        &self,
        request: &WorkspaceSnapshotRestoreRequest,
    ) -> Result<WorkspaceSnapshotRestore> {
        let command = self.snapshot_command("restore", request.command_id.as_deref(), request)?;
        let _store_lock = self.snapshot_store_lock(false)?;
        if let Some((path, _, _)) = &command {
            if let Some(mut record) = read_record::<WorkspaceSnapshotRestore>(path)? {
                if record.published {
                    return Ok(record.result);
                }
                // Rename can succeed before its receipt update. Only recover a
                // matching published tree; never replace an existing target.
                let target = self.restore_target(Path::new(&record.result.workspace_root))?;
                if target.metadata()?.is_some() {
                    if record.publication_identity.as_deref()
                        != Some(target.identity()?.as_str())
                    {
                        return Err(invalid("restore target identity differs from this command's prepared directory"));
                    }
                    self.verify_restored(&request.snapshot_id, &target)?;
                    record.published = true;
                    storage::write_json(path, &record)?;
                    return Ok(record.result);
                }
            }
        }
        self.restore_inner(
            &request.snapshot_id,
            Path::new(&request.target_root),
            command.as_ref().map(|(p, _, h)| (p.as_path(), h.as_str())),
        )
    }
    fn restore_inner(
        &self,
        id: &str,
        target: &Path,
        command: Option<(&Path, &str)>,
    ) -> Result<WorkspaceSnapshotRestore> {
        if !valid_digest(id) {
            return Err(invalid("invalid snapshot identity"));
        }
        let store = self.state_root.join("snapshots");
        let path = store.join("manifests").join(format!("{id}.json"));
        let encoded = fs::read(path)?;
        if storage::sha256(&encoded) != id {
            return Err(invalid("snapshot manifest digest mismatch"));
        }
        let manifest: Manifest = serde_json::from_slice(&encoded)?;
        if !matches!(manifest.version, 1 | 2) {
            return Err(invalid("unsupported snapshot version"));
        }
        let target = self.restore_target(target)?;
        if target.metadata()?.is_some() {
            return Err(invalid("restore target already exists"));
        }
        let staging = RestoreStage::new(&target)?;
        let mut files = 0;
        let mut bytes = 0;
        for entry in manifest.entries.iter().filter(|e| e.kind != "symlink") {
            if !safe_relative(Path::new(&entry.path)) {
                return Err(invalid("unsafe snapshot entry path"));
            }
            let dest = Path::new(&entry.path);
            if entry.kind == "directory" {
                staging.directory().create_dir(dest)?;
            } else if entry.kind == "file" {
                let digest = entry
                    .digest
                    .as_deref()
                    .filter(|v| valid_digest(v))
                    .ok_or_else(|| invalid("invalid snapshot blob"))?;
                let mut input = storage::open_regular(&store.join("blobs").join(digest))?;
                let mut options = OpenOptions::new();
                options.create_new(true).write(true);
                let mut output = staging.directory().open_with(dest, &options)?;
                let (actual_digest, size) = copy_hash(&mut input, &mut output, None)?;
                if actual_digest != digest || size != entry.bytes {
                    return Err(invalid("snapshot blob digest or length mismatch"));
                }
                output.sync_all()?;
                set_mode(staging.directory(), dest, entry.mode)?;
                files += 1;
                bytes += size;
            } else {
                return Err(invalid("unknown snapshot entry kind"));
            }
        }
        for entry in manifest.entries.iter().filter(|e| e.kind == "symlink") {
            if !safe_relative(Path::new(&entry.path)) {
                return Err(invalid("unsafe snapshot link path"));
            }
            let link = entry
                .target
                .as_ref()
                .ok_or_else(|| invalid("snapshot link target missing"))?;
            let dest = Path::new(&entry.path);
            let parent = dest.parent().unwrap();
            if manifest.version == 1 {
                let mut depth = parent.components().count() as i64;
                for component in Path::new(link).components() {
                    match component {
                        Component::Normal(_) => depth += 1,
                        Component::ParentDir => depth -= 1,
                        Component::CurDir => (),
                        _ => return Err(invalid("snapshot symlink target must be relative")),
                    }
                    if depth < 0 {
                        return Err(invalid("snapshot symlink escapes restored tree"));
                    }
                }
                if Path::new(link).is_absolute() {
                    return Err(invalid("snapshot symlink escapes restored tree"));
                }
            }
            #[cfg(unix)]
            staging.directory().symlink_contents(link, dest)?;
            #[cfg(windows)]
            {
                if entry.target_is_directory {
                    staging.directory().symlink_dir(link, dest)?;
                } else {
                    staging.directory().symlink_file(link, dest)?;
                }
            }
        }
        if manifest.version == 1 {
            for entry in manifest.entries.iter().filter(|e| e.kind == "symlink") {
                staging.directory().canonicalize(&entry.path)?;
            }
        }
        for entry in manifest
            .entries
            .iter()
            .rev()
            .filter(|e| e.kind == "directory")
        {
            set_mode(staging.directory(), Path::new(&entry.path), entry.mode)?;
        }
        let result = WorkspaceSnapshotRestore {
            snapshot_id: id.into(),
            workspace_root: portable(&target.path)?,
            files,
            bytes,
        };
        let publication_identity = staging.identity()?;
        let parent_lock = target.lock()?;
        if !target.same_location(&self.restore_target(&target.path)?)? {
            return Err(invalid("restore parent changed during preparation"));
        }
        if target.metadata()?.is_some() {
            return Err(invalid("restore target already exists"));
        }
        if let Some((path, hash)) = command {
            storage::write_json(
                path,
                &CommandRecord {
                    payload: hash.to_owned(),
                    published: false,
                    publication_identity: Some(publication_identity.clone()),
                    result: result.clone(),
                },
            )?;
        }
        staging.publish(&target)?;
        target.sync_directory()?;
        drop(parent_lock);
        if let Some((path, hash)) = command {
            storage::write_json(
                path,
                &CommandRecord {
                    payload: hash.to_owned(),
                    published: true,
                    publication_identity: Some(publication_identity),
                    result: result.clone(),
                },
            )?;
        }
        Ok(result)
    }
    fn snapshot_command<T: Serialize>(
        &self,
        op: &str,
        id: Option<&str>,
        request: &T,
    ) -> Result<Option<(std::path::PathBuf, File, String)>> {
        let Some(id) = id else {
            return Ok(None);
        };
        if id.is_empty() || id.len() > 256 {
            return Err(invalid("snapshot command_id must contain 1-256 bytes"));
        }
        let root = self.state_root.join("snapshot-commands");
        fs::create_dir_all(&root)?;
        let key = storage::sha256(id.as_bytes());
        let path = root.join(format!("{key}.json"));
        let lock = crate::process::open_lock(&root.join(format!("{key}.lock")))?;
        fs2::FileExt::lock_exclusive(&lock)?;
        let hash = storage::sha256(&serde_json::to_vec(&(op, request))?);
        match storage::read_json::<serde_json::Value>(&path) {
            Ok(record) if record.get("payload").and_then(|v| v.as_str()) != Some(&hash) => {
                return Err(invalid(
                    "snapshot command_id already has a different request",
                ))
            }
            Ok(_) => (),
            Err(ExecutionError::Io(e)) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e),
        }
        Ok(Some((path, lock, hash)))
    }
    fn restore_target(&self, target: &Path) -> Result<storage::FileTarget> {
        let name = target.file_name().ok_or_else(|| invalid("restore requires a new directory name"))?;
        let parent = fs::canonicalize(target.parent().unwrap_or(Path::new(".")))?;
        let resolved = parent.join(name);
        if resolved.starts_with(&self.state_root) || self.state_root.starts_with(&resolved)
            || self.workspace.is_private_path(&resolved)
        {
            return Err(invalid("restore target must be independent of execution control state"));
        }
        if target.starts_with(self.workspace.root()) {
            self.workspace.check_write_path(&resolved)?;
            self.workspace.write_target(&resolved)
        } else {
            storage::FileTarget::ambient(&resolved)
        }
    }

    fn verify_restored(&self, id: &str, target: &storage::FileTarget) -> Result<()> {
        let raw = fs::read(
            self.state_root
                .join("snapshots/manifests")
                .join(format!("{id}.json")),
        )?;
        if storage::sha256(&raw) != id {
            return Err(invalid("snapshot manifest digest mismatch"));
        }
        let manifest: Manifest = serde_json::from_slice(&raw)?;
        if !matches!(manifest.version, 1 | 2) {
            return Err(invalid("unsupported snapshot version"));
        }
        if !target.directory.symlink_metadata(&target.name)?.is_dir() {
            return Err(invalid("restore target is not the published directory"));
        }
        let root = target.directory.open_dir(&target.name)?;
        let expected: std::collections::BTreeSet<_> =
            manifest.entries.iter().map(|e| e.path.clone()).collect();
        let mut actual = std::collections::BTreeSet::new();
        list_paths(&root, Path::new(""), &mut actual)?;
        if actual != expected {
            return Err(invalid("restore recovery target has a different file set"));
        }
        for entry in &manifest.entries {
            if !safe_relative(Path::new(&entry.path)) {
                return Err(invalid("unsafe snapshot entry"));
            }
            let path = Path::new(&entry.path);
            let metadata = root.symlink_metadata(path)?;
            let good = match entry.kind.as_str() {
                "directory" => metadata.is_dir(),
                "file" => {
                    metadata.is_file()
                        && metadata.len() == entry.bytes
                        && Some(storage::reader_sha256(root.open(path)?)?) == entry.digest
                }
                "symlink" => {
                    metadata.file_type().is_symlink()
                        && Some(portable(&root.read_link_contents(path)?)?) == entry.target
                }
                _ => false,
            };
            if !good {
                return Err(invalid(
                    "restore recovery target differs from captured files",
                ));
            }
        }
        Ok(())
    }
}

fn capture_source<T>(result: std::result::Result<T, impl Into<ExecutionError>>, relative: &Path) -> Result<T> {
    match result.map_err(Into::into) {
        Err(ExecutionError::Io(error)) if matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => {
            Err(ExecutionError::SnapshotSourceChanged {
                path: if relative.as_os_str().is_empty() { ".".into() } else { portable(relative)? },
            })
        }
        other => other,
    }
}

fn capture(
    workspace: &Workspace,
    root: &Path,
    dir: &Dir,
    prefix: &Path,
    blobs: &Path,
    verified_blobs: &mut HashSet<String>,
    exclude: &globset::GlobSet,
    limit: Option<u64>,
    bytes: &mut u64,
    files: &mut u64,
    entries: &mut Vec<Entry>,
    candidates: &Candidates,
) -> Result<()> {
    let before = capture_source(dir.dir_metadata(), prefix)?;
    let children = capture_source(storage::published_names(dir), prefix)?;
    for name in &children {
        let relative = prefix.join(name);
        let path = root.join(&relative);
        if exclude.is_match(&relative)
            || workspace.process_policy.private_paths.iter().any(|private| path.starts_with(private))
        {
            continue;
        }
        let metadata = capture_source(dir.symlink_metadata(name), &relative)?;
        if metadata.file_type().is_symlink() && workspace.is_private_path(&path) {
            continue;
        }
        let mut entry = Entry {
            path: portable(&relative)?,
            kind: String::new(),
            mode: mode(&metadata),
            bytes: 0,
            digest: None,
            target: None,
            target_is_directory: false,
        };
        if metadata.is_dir() {
            entry.kind = "directory".into();
            entries.push(entry);
            let directory = capture_source(dir.open_dir(name), &relative)?;
            if !unchanged(&metadata, &capture_source(directory.dir_metadata(), &relative)?) {
                return Err(ExecutionError::SnapshotSourceChanged { path: portable(&relative)? });
            }
            capture(workspace, root, &directory, &relative, blobs, verified_blobs, exclude, limit, bytes, files, entries, candidates)?;
        } else if metadata.is_file() {
            if limit.is_some_and(|l| metadata.len() > l.saturating_sub(*bytes)) {
                return Err(invalid("snapshot exceeds max_bytes"));
            }
            let mut options = OpenOptions::new();
            options.read(true);
            #[cfg(unix)]
            {
                use cap_std::fs::OpenOptionsExt;
                options.custom_flags(libc::O_NONBLOCK);
            }
            let mut source = capture_source(dir.open_with(name, &options), &relative)?;
            if !unchanged(&metadata, &capture_source(source.metadata(), &relative)?) {
                return Err(ExecutionError::SnapshotSourceChanged { path: entry.path });
            }
            let prior = candidates.open(&entry.path, metadata.len(), verified_blobs);
            let mut buffered = CaptureBuffer::new(metadata.len(), prior);
            let (digest, count) = copy_hash(
                &mut source,
                &mut buffered,
                limit.map(|l| l.saturating_sub(*bytes)),
            )?;
            if !unchanged(&metadata, &capture_source(source.metadata(), &relative)?)
                || !unchanged(&metadata, &capture_source(dir.metadata(name), &relative)?)
            {
                return Err(ExecutionError::SnapshotSourceChanged { path: entry.path });
            }
            let matched = buffered.candidate.take().is_some_and(|candidate| candidate.matches(&digest));
            if verified_blobs.insert(digest.clone()) && !matched {
                let blob = blobs.join(&digest);
                if blob.try_exists()? {
                    verify_blob(&blob, &digest, buffered.content.as_deref())?;
                } else {
                    let mut temp = tempfile::NamedTempFile::new_in(blobs)?;
                    if let Some(content) = &buffered.content {
                        temp.write_all(content)?;
                    } else {
                        capture_source(source.rewind(), &relative)?;
                        let (copied_digest, copied_count) = copy_hash(
                            &mut source,
                            temp.as_file_mut(),
                            limit.map(|l| l.saturating_sub(*bytes)),
                        )?;
                        if copied_digest != digest || copied_count != count {
                            return Err(ExecutionError::SnapshotSourceChanged { path: entry.path });
                        }
                    }
                    if !unchanged(&metadata, &capture_source(source.metadata(), &relative)?)
                        || !unchanged(&metadata, &capture_source(dir.metadata(name), &relative)?)
                    {
                        return Err(ExecutionError::SnapshotSourceChanged { path: entry.path });
                    }
                    temp.as_file().sync_all()?;
                    match temp.persist_noclobber(&blob) {
                        Ok(_) => (),
                        Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
                            verify_blob(&blob, &digest, buffered.content.as_deref())?;
                        }
                        Err(error) => return Err(error.error.into()),
                    }
                }
            }
            entry.kind = "file".into();
            entry.bytes = count;
            entry.digest = Some(digest);
            *files += 1;
            *bytes += count;
            entries.push(entry);
        } else if metadata.file_type().is_symlink() {
            let target = capture_source(dir.read_link_contents(name), &relative)?;
            entry.kind = "symlink".into();
            entry.target_is_directory = link_is_directory(dir, Path::new(name), &metadata);
            entry.target = Some(portable(&target)?);
            let after = capture_source(dir.symlink_metadata(name), &relative)?;
            if !after.file_type().is_symlink()
                || !unchanged(&metadata, &after)
                || capture_source(dir.read_link_contents(name), &relative)? != target
            {
                return Err(ExecutionError::SnapshotSourceChanged { path: entry.path });
            }
            entries.push(entry);
        } else {
            return Err(invalid(format!(
                "snapshot cannot capture special file {}",
                entry.path
            )));
        }
    }
    if !unchanged(&before, &capture_source(dir.dir_metadata(), prefix)?)
        || capture_source(storage::published_names(dir), prefix)? != children
    {
        return Err(ExecutionError::SnapshotSourceChanged {
            path: if prefix.as_os_str().is_empty() { ".".into() } else { portable(prefix)? },
        });
    }
    Ok(())
}

fn verify_blob(path: &Path, digest: &str, expected: Option<&[u8]>) -> Result<()> {
    let mut file = storage::open_regular(path)?;
    let matches = match expected {
        Some(content) => matches_content(&mut file, content)?,
        None => storage::reader_sha256(file)? == digest,
    };
    if !matches {
        return Err(invalid("existing snapshot blob is corrupt"));
    }
    Ok(())
}

fn matches_content(file: &mut impl Read, expected: &[u8]) -> io::Result<bool> {
    Ok(candidates::matches_prefix(file, expected)? && file.read(&mut [0])? == 0)
}

#[cfg(windows)]
fn link_is_directory(_directory: &Dir, _path: &Path, metadata: &Metadata) -> bool {
    use cap_std::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY;
    metadata.file_attributes() & FILE_ATTRIBUTE_DIRECTORY != 0
}
#[cfg(not(windows))]
fn link_is_directory(directory: &Dir, path: &Path, _metadata: &Metadata) -> bool {
    directory.metadata(path).is_ok_and(|metadata| metadata.is_dir())
}

fn copy_hash(input: &mut impl Read, output: &mut impl Write, limit: Option<u64>) -> Result<(String, u64)> {
    let mut hasher = Sha256::new();
    let mut size: u64 = 0;
    let mut buffer = [0; 64 * 1024];
    loop {
        let n = input.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        size = size
            .checked_add(n as u64)
            .ok_or_else(|| invalid("snapshot size overflow"))?;
        if limit.is_some_and(|l| size > l) {
            return Err(invalid("snapshot exceeds max_bytes"));
        }
        output.write_all(&buffer[..n])?;
        hasher.update(&buffer[..n]);
    }
    Ok((format!("{:x}", hasher.finalize()), size))
}

const CAPTURE_BUFFER_BYTES: usize = 1024 * 1024;

struct CaptureBuffer {
    content: Option<Vec<u8>>,
    candidate: Option<Candidate>,
}

impl CaptureBuffer {
    fn new(size: u64, candidate: Option<Candidate>) -> Self {
        Self {
            content: (size <= CAPTURE_BUFFER_BYTES as u64)
                .then(|| Vec::with_capacity(size as usize)),
            candidate,
        }
    }
}

impl Write for CaptureBuffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if let Some(candidate) = &mut self.candidate {
            candidate.compare(bytes);
        }
        if let Some(content) = &mut self.content {
            if bytes.len() <= CAPTURE_BUFFER_BYTES - content.len() {
                content.extend_from_slice(bytes);
            } else {
                self.content = None;
            }
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
struct CommandRecord<T> {
    payload: String,
    published: bool,
    #[serde(default)]
    publication_identity: Option<String>,
    result: T,
}
fn list_paths(
    dir: &Dir,
    prefix: &Path,
    entries: &mut std::collections::BTreeSet<String>,
) -> Result<()> {
    for entry in dir.entries()? {
        let entry = entry?;
        let path = prefix.join(entry.file_name());
        entries.insert(portable(&path)?);
        if entry.metadata()?.is_dir() {
            list_paths(&entry.open_dir()?, &path, entries)?;
        }
    }
    Ok(())
}

fn read_record<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<CommandRecord<T>>> {
    match storage::read_json(path) {
        Ok(record) => Ok(Some(record)),
        Err(ExecutionError::Io(e)) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}
