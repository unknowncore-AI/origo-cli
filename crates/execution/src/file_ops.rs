//! Workspace entry mutations. Rename never overwrites another entry; deletion
//! acts on a final symbolic link itself, not the object it points at.
mod commands;
pub use commands::FileCommandOutcome;
mod session_assets;
mod native;
pub(crate) use native::rename_exclusive_at;
pub(crate) use native::remove_link_at;

use crate::{storage, ExecutionError, Result, Workspace};
use aros_protocol::{
    AssetRef, EntryKind, FileDeleteRequest, FileMoveRequest, FileOperation, FileOperationReceipt,
};
use sha2::{Digest, Sha256};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

impl Workspace {
    /// A stable byte digest and logical reference for any regular binary or text
    /// file. No preview conversion, UTF-8 decoding or copy into a second store.
    pub fn file_asset(&self, path: &str) -> Result<AssetRef> {
        let resolved = self.resolve_existing(path)?;
        let mut file = self.file_target(&resolved)?.open()?;
        let before = file.metadata()?;
        let mut digest = Sha256::new();
        let mut bytes = 0u64;
        let mut buffer = [0; 64 * 1024];
        loop {
            let length = file.read(&mut buffer)?;
            if length == 0 {
                break;
            }
            digest.update(&buffer[..length]);
            bytes += length as u64;
        }
        let after = file.metadata()?;
        if before.len() != bytes
            || after.len() != bytes
            || before.modified()? != after.modified()?
        {
            return Err(ExecutionError::FileOperationConflict(
                "file changed while its asset digest was being read; read it again".into(),
            ));
        }
        let digest = format!("{:x}", digest.finalize());
        Ok(AssetRef {
            asset_id: format!("workspace:{digest}"),
            uri: crate::workspace_uri(&self.relative(&resolved)),
            media_type: mime_guess::from_path(&resolved)
                .first_or_octet_stream()
                .to_string(),
            sha256: Some(digest),
            size_bytes: Some(bytes),
        })
    }

    pub(super) fn move_entry(&self, request: &FileMoveRequest) -> Result<FileOperationReceipt> {
        let source = self.entry_path(&request.source)?;
        let destination = self.entry_path(&request.destination)?;
        let source_target = self.write_target(&source)?;
        let destination_target = self.write_target(&destination)?;
        let mut parents = vec![&source_target, &destination_target];
        parents.sort_by_key(|target| target.path.parent());
        parents.dedup_by_key(|target| target.path.parent());
        loop {
            let revision = ExpectedSource::read(&source_target, request.expected_sha256.as_deref())?;
            let _locks: Vec<_> = parents
                .iter()
                .map(|target| target.lock())
                .collect::<Result<_>>()?;
            self.unchanged_parent(&request.source, &source_target)?;
            self.unchanged_parent(&request.destination, &destination_target)?;
            let metadata = source_target.directory.symlink_metadata(&source_target.name)?;
            let kind = entry_kind(&metadata)?;
            if let Some(revision) = &revision {
                if !revision.verify(&source_target, &request.source, &metadata)? {
                    continue;
                }
            }
            if metadata.is_dir() && destination != source && destination.starts_with(&source) {
                return Err(invalid("a directory cannot be moved into itself"));
            }
            if source != destination {
                native::rename_exclusive_at(&source_target, &destination_target)?;
                for parent in &parents {
                    parent.sync_directory()?;
                }
            }
            return Ok(FileOperationReceipt {
                command_id: request.command_id.clone(),
                operation: FileOperation::Move,
                path: self.relative(&destination),
                source_path: Some(self.relative(&source)),
                kind,
                sha256: revision.map(|revision| revision.digest),
            });
        }
    }

    pub(super) fn delete_entry(&self, request: &FileDeleteRequest) -> Result<FileOperationReceipt> {
        let path = self.entry_path(&request.path)?;
        let target = self.write_target(&path)?;
        loop {
            let revision = ExpectedSource::read(&target, request.expected_sha256.as_deref())?;
            let _lock = target.lock()?;
            self.unchanged_parent(&request.path, &target)?;
            let metadata = target.directory.symlink_metadata(&target.name)?;
            let kind = entry_kind(&metadata)?;
            if let Some(revision) = &revision {
                if !revision.verify(&target, &request.path, &metadata)? {
                    continue;
                }
            }
            if metadata.file_type().is_symlink() {
                native::remove_link_at(&target, &metadata)?;
            } else if metadata.is_dir() {
                if request.recursive {
                    target.directory.remove_dir_all(&target.name)?;
                } else {
                    target.directory.remove_dir(&target.name)?;
                }
            } else {
                target.directory.remove_file(&target.name)?;
            }
            target.sync_directory()?;
            return Ok(FileOperationReceipt {
                command_id: request.command_id.clone(),
                operation: FileOperation::Delete,
                path: self.relative(&path),
                source_path: None,
                kind,
                sha256: revision.map(|revision| revision.digest),
            });
        }
    }

    fn entry_path(&self, original: &str) -> Result<PathBuf> {
        let relative = self.research_relative_path(original)?;
        let filename = relative.file_name().ok_or_else(|| {
            ExecutionError::InvalidPath("the workspace root cannot be moved or deleted".into())
        })?;
        let parent = relative.parent().unwrap_or(Path::new(""));
        let parent = self.resolve_existing(&parent.to_string_lossy())?;
        if !parent.is_dir() {
            return Err(invalid("the parent path must be an existing directory"));
        }
        self.check_write_path(&parent)?;
        // Deliberately do not canonicalize the final component: a move/delete
        // of a dangling link or a link to outside the workspace affects only it.
        Ok(parent.join(filename))
    }

    fn unchanged_parent(&self, original: &str, expected: &storage::FileTarget) -> Result<()> {
        if !expected.same_location(&self.write_target(&self.entry_path(original)?)?)? {
            return Err(ExecutionError::FileOperationConflict(
                "a parent directory changed while acquiring the writer lock".into(),
            ));
        }
        Ok(())
    }

    fn relative(&self, path: &Path) -> String {
        path.strip_prefix(&self.root)
            .expect("validated workspace entry")
            .to_string_lossy()
            .replace('\\', "/")
    }
}

/// Pin a regular file while hashing outside directory publication locks.
/// Verification under those locks retries a concurrently replaced source; a
/// changed digest remains a version conflict, not permission to mutate it.
struct ExpectedSource {
    revision: storage::FileRevision,
    digest: String,
    expected: String,
}

impl ExpectedSource {
    fn read(target: &storage::FileTarget, expected: Option<&str>) -> Result<Option<Self>> {
        let Some(expected) = expected else { return Ok(None) };
        let metadata = target.directory.symlink_metadata(&target.name)?;
        Self::regular(&metadata, expected)?;
        let mut revision = storage::FileRevision::at(target)?;
        let digest = storage::reader_sha256(&mut revision.file)?;
        Ok(Some(Self { revision, digest, expected: expected.into() }))
    }

    fn verify(&self, target: &storage::FileTarget, original: &str, metadata: &cap_std::fs::Metadata) -> Result<bool> {
        Self::regular(metadata, &self.expected)?;
        if !self.revision.is_current_at(target)? {
            return Ok(false);
        }
        if self.digest != self.expected {
            return Err(ExecutionError::VersionConflict {
                path: original.into(),
                expected: self.expected.clone(),
                actual: Some(self.digest.clone()),
            });
        }
        Ok(true)
    }

    fn regular(metadata: &cap_std::fs::Metadata, expected: &str) -> Result<()> {
        if expected.is_empty() || !metadata.is_file() || metadata.file_type().is_symlink() {
            return Err(invalid("expected_sha256 requires a nonempty digest and a regular source file"));
        }
        Ok(())
    }
}

fn entry_kind(metadata: &cap_std::fs::Metadata) -> Result<EntryKind> {
    if metadata.file_type().is_symlink() {
        Ok(EntryKind::Symlink)
    } else if metadata.is_file() {
        Ok(EntryKind::File)
    } else if metadata.is_dir() {
        Ok(EntryKind::Directory)
    } else {
        Err(invalid(
            "file operations support regular files, directories and symbolic links",
        ))
    }
}

fn invalid(message: &str) -> ExecutionError {
    io::Error::new(io::ErrorKind::InvalidInput, message).into()
}
