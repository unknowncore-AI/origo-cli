mod writing;
mod entry;
pub use entry::WorkspaceEntry;
mod archives;
mod capture;
pub use capture::DirectoryCapture;
mod layout;
#[cfg(test)]
mod tests;
use crate::{storage, ExecutionError, LocalExecutor, Result};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
pub use writing::WorkspaceUpload;
pub use layout::{
    canonical_research_path, KNOWLEDGE_BUFFER_DIRECTORY, KNOWLEDGE_DIRECTORIES,
    KNOWLEDGE_FILTER_DIRECTORY, SYSTEM_DIRECTORIES, USER_SHARED_DIRECTORIES, USER_UPLOAD_DIRECTORY,
};
pub(crate) use layout::SOFTWARE_VIEW_PATHS;
pub(crate) use layout::research_aliases;

/// A logical user workspace. File-tool paths are relative to this root.
/// This routes file operations; it is not a shell or OS security sandbox.
#[derive(Clone, Debug)]
pub struct Workspace {
    pub(crate) root: PathBuf,
    pub(crate) root_directory: Arc<cap_std::fs::Dir>,
    pub(crate) listings: Arc<Mutex<crate::directory::DirectoryCache>>,
    pub(crate) write_roots: Option<Vec<PathBuf>>,
    pub(crate) write_directories: Arc<Vec<(PathBuf, Arc<cap_std::fs::Dir>)>>,
    pub(crate) process_policy: Arc<crate::ExecutionPolicy>,
    pub(crate) process_grants: Arc<crate::policy::ProcessGrants>,
    pub(crate) process_aliases: Arc<Vec<crate::policy::ProcessPathAlias>>,
}

pub use aros_protocol::{
    DirectoryEntry, DirectoryListing, EntryKind, FileChunk, FileWriteReceipt, TextFileChunk,
};

impl LocalExecutor {
    /// Rust-selected file roots share this executor's receipt ledger, but may
    /// only narrow its existing workspace. No HTTP body can select this value.
    pub(crate) fn workspace_scope(&self, workspace: &Workspace) -> Result<Option<PathBuf>> {
        let relative = workspace
            .root()
            .strip_prefix(self.workspace().root())
            .map_err(|_| {
                ExecutionError::InvalidPath("file scope is outside the executor workspace".into())
            })?;
        if fs::canonicalize(workspace.root())? != workspace.root() {
            return Err(ExecutionError::InvalidPath(
                "file scope has changed its directory identity".into(),
            ));
        }
        Ok((!relative.as_os_str().is_empty()).then(|| relative.to_owned()))
    }
}

impl Workspace {
    pub fn open(root: impl AsRef<Path>) -> Result<Self> {
        fs::create_dir_all(root.as_ref())?;
        Self::open_existing(root)
    }

    /// Open a previously selected root without initializing a missing mount.
    pub fn open_existing(root: impl AsRef<Path>) -> Result<Self> {
        let root = fs::canonicalize(root)?;
        if !root.is_dir() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotADirectory,
                "workspace is not a directory",
            )
            .into());
        }
        Ok(Self {
            root_directory: Arc::new(cap_std::fs::Dir::open_ambient_dir(&root, cap_std::ambient_authority())?),
            root,
            listings: Arc::default(),
            write_roots: None,
            write_directories: Arc::default(),
            process_policy: Arc::default(),
            process_grants: Arc::default(),
            process_aliases: Arc::default(),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Narrow file routing while retaining bounded directory cursor storage.
    /// Directory cursors record the selected root and cannot cross scopes.
    pub fn scope_directory(&self, path: &str) -> Result<Self> {
        let root = self.resolve_existing(path)?;
        if !root.is_dir() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotADirectory,
                "file scope is not a directory",
            )
            .into());
        }
        Ok(Self {
            root_directory: Arc::new(self.open_directory(&root)?),
            root,
            listings: self.listings.clone(),
            write_roots: self.write_roots.clone(),
            write_directories: self.write_directories.clone(),
            process_policy: self.process_policy.clone(),
            process_grants: self.process_grants.clone(),
            process_aliases: self.process_aliases.clone(),
        })
    }

    pub fn read(&self, path: &str, offset: u64, max_bytes: usize) -> Result<FileChunk> {
        read_file(self.open_read(path)?, path, offset, max_bytes)
    }

    /// Inspect one contained path without reading its contents or parent listing.
    /// Like file reads, this follows links inside the selected workspace.
    pub fn stat(&self, path: &str) -> Result<DirectoryEntry> {
        let resolved = self.resolve_existing(path)?;
        let metadata = self.root_directory.metadata(self.root_relative(&resolved)?)?;
        let relative = checked_relative(path)?.to_string_lossy().replace(std::path::MAIN_SEPARATOR, "/");
        Ok(DirectoryEntry {
            path: if relative.is_empty() {
                ".".into()
            } else {
                relative
            },
            kind: if metadata.is_dir() {
                EntryKind::Directory
            } else if metadata.is_file() {
                EntryKind::File
            } else {
                EntryKind::Other
            },
            size_bytes: metadata.len(),
        })
    }

    /// Observe registered working files without reading their contents. The
    /// signature is a filesystem change hint; content publication still uses CAS.
    pub fn observe_file(&self, path: &str) -> aros_protocol::FileObservation {
        use aros_protocol::FileObservation;
        let observation = || -> Result<String> {
            let metadata = self.open_read(path)?.metadata()?;
            if !metadata.is_file() {
                return Err(ExecutionError::InvalidPath(
                    "Expected a regular working file".into(),
                ));
            }
            let signature = format!(
                "{}:{:?}:{:?}",
                metadata.len(),
                metadata.modified()?,
                metadata.created().ok()
            );
            #[cfg(unix)]
            let signature = {
                use std::os::unix::fs::MetadataExt;
                format!(
                    "{signature}:{}:{}:{}:{}",
                    metadata.dev(),
                    metadata.ino(),
                    metadata.ctime(),
                    metadata.ctime_nsec()
                )
            };
            Ok(signature)
        };
        match observation() {
            Ok(signature) => FileObservation {
                path: path.into(),
                state: "present".into(),
                signature: Some(signature),
                message: None,
            },
            Err(ExecutionError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                FileObservation {
                    path: path.into(),
                    state: "missing".into(),
                    signature: None,
                    message: None,
                }
            }
            Err(error) => FileObservation {
                path: path.into(),
                state: "error".into(),
                signature: None,
                message: Some(error.to_string()),
            },
        }
    }

    /// Open one regular file through workspace routing. A streaming consumer can
    /// seek and read this descriptor without resolving a mutable pathname again.
    pub fn open_read(&self, path: &str) -> Result<std::fs::File> {
        self.file_target(&self.resolve_existing(path)?)?.open()
    }

    pub fn root_relative<'a>(&self, path: &'a Path) -> Result<&'a Path> {
        let relative = path.strip_prefix(self.root());
        #[cfg(windows)]
        let relative = relative.or_else(|_| path.strip_prefix(crate::platform::command_path(self.root())));
        relative.map_err(|_| ExecutionError::InvalidPath("path is outside the research root".into()))
    }

    pub(crate) fn open_directory(&self, resolved: &Path) -> Result<cap_std::fs::Dir> {
        let relative = self.root_relative(resolved)?;
        Ok(self.root_directory.open_dir(if relative.as_os_str().is_empty() { Path::new(".") } else { relative })?)
    }

    pub(crate) fn file_target(&self, resolved: &Path) -> Result<storage::FileTarget> {
        let parent = resolved.parent().ok_or_else(|| ExecutionError::InvalidPath(resolved.display().to_string()))?;
        storage::FileTarget::new(self.open_directory(parent)?, resolved.to_owned())
    }

    pub(crate) fn write_target(&self, resolved: &Path) -> Result<storage::FileTarget> {
        let Some(roots) = &self.write_roots else {
            return self.file_target(resolved);
        };
        let parent = resolved.parent()
            .ok_or_else(|| ExecutionError::InvalidPath(resolved.display().to_string()))?;
        let (root, directory) = self.write_directories.iter()
            .find(|(root, _)| roots.contains(root) && parent.starts_with(root))
            .ok_or_else(|| ExecutionError::WriteScope(resolved.display().to_string()))?;
        let relative = parent.strip_prefix(root).expect("selected write directory");
        let directory = directory.open_dir(if relative.as_os_str().is_empty() {
            Path::new(".")
        } else {
            relative
        })?;
        storage::FileTarget::new(directory, resolved.to_owned())
    }

    fn create_directory(&self, path: &Path) -> Result<()> {
        if path.exists() {
            return Ok(());
        }
        self.check_write_path(path)?;
        let target = self.write_target(path)?;
        match target.directory.create_dir(&target.name) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    /// Read UTF-8 text using byte offsets. Incomplete trailing code points are
    /// left for the next page. A nonzero budget below four bytes is raised to
    /// four so every valid code point can make progress. A random offset inside
    /// a code point moves back at most three bytes; the returned offset records
    /// that actual start. Invalid UTF-8 is still an error.
    pub fn read_text(&self, path: &str, offset: u64, max_bytes: usize) -> Result<TextFileChunk> {
        read_text_file(self.open_read(path)?, path, offset, max_bytes)
    }

    pub fn list(&self, path: &str, max_entries: usize) -> Result<DirectoryListing> {
        let resolved = self.resolve_existing(path)?;
        let mut entries = Vec::new();
        let mut truncated = false;
        let aliases = research_aliases(&self.root)?;
        for item in self.open_directory(&resolved)?.entries()? {
            let item = item?;
            if aliases.contains(&resolved.join(item.file_name())) { continue; }
            if entries.len() >= max_entries {
                truncated = true;
                break;
            }
            entries.push(directory_entry(&self.root, &resolved, item)?);
        }
        entries.sort_by(|left, right| left.path.cmp(&right.path));
        Ok(DirectoryListing {
            path: path.into(),
            entries,
            truncated,
        })
    }

    /// Create a workspace-relative directory tree, including an empty Session
    /// workspace before the first tool writes a file. Existing directories are
    /// idempotent; files and links leaving the workspace are rejected.
    pub fn ensure_directory(&self, path: &str) -> Result<PathBuf> {
        let relative = self.research_relative_path(path)?;
        self.check_write_path(&self.root.join(&relative))?;
        let mut directory = self.root.clone();
        for component in relative.components() {
            directory.push(component.as_os_str());
            self.create_directory(&directory)?;
            directory = self.check_contained(fs::canonicalize(&directory)?, path)?;
            if !directory.is_dir() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::NotADirectory,
                    "workspace directory path is an existing file",
                )
                .into());
            }
        }
        Ok(directory)
    }

    pub(crate) fn resolve_existing(&self, path: &str) -> Result<PathBuf> {
        let relative = self.research_relative_path(path)?;
        let canonical = fs::canonicalize(self.root.join(relative))?;
        self.check_contained(canonical, path)
    }

    fn resolve_write(&self, path: &str) -> Result<PathBuf> {
        let relative = self.research_relative_path(path)?;
        self.check_write_path(&self.root.join(&relative))?;
        let filename = relative
            .file_name()
            .ok_or_else(|| ExecutionError::InvalidPath(path.into()))?;
        let mut parent = self.root.clone();
        if let Some(parts) = relative.parent() {
            for component in parts.components() {
                parent.push(component.as_os_str());
                self.create_directory(&parent)?;
                parent = self.check_contained(fs::canonicalize(&parent)?, path)?;
            }
        }
        let target = parent.join(filename);
        self.check_write_path(&target)?;
        match fs::symlink_metadata(&target) {
            Ok(_) => self.check_contained(fs::canonicalize(target)?, path),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(target),
            Err(error) => Err(error.into()),
        }
    }

    fn check_contained(&self, canonical: PathBuf, original: &str) -> Result<PathBuf> {
        if !canonical.starts_with(&self.root) || self.is_private_path(&canonical) {
            return Err(ExecutionError::InvalidPath(original.into()));
        }
        Ok(canonical)
    }

    pub(crate) fn is_private_path(&self, path: &Path) -> bool {
        if self.process_policy.private_paths.is_empty() {
            return false;
        }
        let resolved = fs::canonicalize(path).ok();
        self.process_policy.private_paths.iter().any(|private| {
            path.starts_with(private) || resolved.as_ref().is_some_and(|path| path.starts_with(private))
        })
    }
}

pub(crate) fn directory_entry(root: &Path, parent: &Path, item: cap_std::fs::DirEntry) -> Result<DirectoryEntry> {
    let metadata = item.metadata()?;
    let kind = if metadata.file_type().is_symlink() {
        EntryKind::Symlink
    } else if metadata.is_file() {
        EntryKind::File
    } else if metadata.is_dir() {
        EntryKind::Directory
    } else {
        EntryKind::Other
    };
    let relative = parent.join(item.file_name())
        .strip_prefix(root)
        .expect("entry belongs to workspace")
        .to_string_lossy()
        .replace('\\', "/");
    Ok(DirectoryEntry {
        path: relative,
        kind,
        size_bytes: metadata.len(),
    })
}

pub(crate) fn checked_relative(path: &str) -> Result<PathBuf> {
    let path = Path::new(path);
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => (),
            Component::Normal(name) => normalized.push(name),
            _ => return Err(ExecutionError::InvalidPath(path.display().to_string())),
        }
    }
    Ok(normalized)
}

/// Encode a validated workspace-relative path as an asset URI. Tool argument
/// paths remain plain strings; URI consumers decode each encoded path once.
pub fn workspace_uri(path: &str) -> String {
    let mut uri = "workspace:///".to_string();
    let mut first = true;
    for component in Path::new(path).components() {
        if let Component::Normal(part) = component {
            if !first {
                uri.push('/');
            }
            first = false;
            for byte in part.as_encoded_bytes() {
                if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
                    uri.push(*byte as char);
                } else {
                    use std::fmt::Write;
                    write!(uri, "%{byte:02X}").expect("writing to string");
                }
            }
        }
    }
    uri
}

/// Read a bounded byte page from an already selected, read-only file.
pub fn read_file(
    mut file: fs::File,
    path: &str,
    offset: u64,
    max_bytes: usize,
) -> Result<FileChunk> {
    let total_bytes = file.metadata()?.len();
    file.seek(SeekFrom::Start(offset))?;
    let mut data = Vec::new();
    file.take((max_bytes as u64).min(total_bytes.saturating_sub(offset)))
        .read_to_end(&mut data)?;
    let next_offset = offset.saturating_add(data.len() as u64);
    Ok(FileChunk {
        path: path.into(),
        data,
        offset,
        next_offset,
        total_bytes,
        truncated: next_offset < total_bytes,
    })
}

/// Read a UTF-8 page from an already selected file, with the same byte-offset
/// and code-point boundaries as `Workspace::read_text`.
pub fn read_text_file(
    mut file: fs::File,
    path: &str,
    offset: u64,
    max_bytes: usize,
) -> Result<TextFileChunk> {
    let limit = if max_bytes == 0 { 0 } else { max_bytes.max(4) };
    let total_bytes = file.metadata()?.len();
    let mut actual_offset = offset;
    if limit > 0 && offset > 0 && offset < total_bytes {
        let probe_start = offset.saturating_sub(3);
        let mut probe = [0u8; 4];
        let mut at = (offset - probe_start) as usize;
        file.seek(SeekFrom::Start(probe_start))?;
        file.read_exact(&mut probe[..=at])?;
        while at > 0 && probe[at] & 0xc0 == 0x80 {
            at -= 1;
        }
        actual_offset = probe_start + at as u64;
    }
    file.seek(SeekFrom::Start(actual_offset))?;
    let mut data = Vec::new();
    file.take((limit as u64).min(total_bytes.saturating_sub(actual_offset)))
        .read_to_end(&mut data)?;
    let valid_length = match std::str::from_utf8(&data) {
        Ok(_) => data.len(),
        Err(error)
            if error.error_len().is_none() && actual_offset + (data.len() as u64) < total_bytes =>
        {
            error.valid_up_to()
        }
        Err(error) => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "file is not UTF-8 at byte {}: {error}",
                    actual_offset + error.valid_up_to() as u64
                ),
            )
            .into())
        }
    };
    data.truncate(valid_length);
    let next_offset = actual_offset + valid_length as u64;
    Ok(TextFileChunk {
        path: path.into(),
        text: String::from_utf8(data).expect("validated UTF-8"),
        offset: actual_offset,
        next_offset,
        total_bytes,
        truncated: next_offset < total_bytes,
    })
}
