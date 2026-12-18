use super::Workspace;
use crate::{storage, ExecutionError, FileWriteReceipt, Result};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};

/// An unpublished stream. Reading and other writers remain available while
/// bytes arrive; only the final revision check and replacement hold the lock.
pub struct WorkspaceUpload {
    workspace: Workspace,
    path: String,
    target: storage::FileTarget,
    expected_sha256: Option<String>,
    pending: storage::PendingFile,
    digest: Sha256,
    size_bytes: u64,
}

impl Workspace {
    /// Replace one unique occurrence of UTF-8 text. Independent files remain
    /// writable while content is read/transformed. Concurrent edits to this
    /// file retry against its current revision instead of losing either edit.
    pub fn edit(
        &self,
        path: &str,
        old: &str,
        new: &str,
        expected_sha256: Option<&str>,
    ) -> Result<FileWriteReceipt> {
        if old.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "edit source text must not be empty",
            )
            .into());
        }
        let resolved = self.resolve_existing(path)?;
        self.check_write_path(&resolved)?;
        let target = self.write_target(&resolved)?;
        loop {
            let mut revision = storage::FileRevision::at(&target)?;
            let mut bytes = Vec::new();
            revision.file.read_to_end(&mut bytes)?;
            if let Some(expected) = expected_sha256 {
                let actual = storage::sha256(&bytes);
                if expected != actual {
                    return Err(ExecutionError::VersionConflict {
                        path: path.into(),
                        expected: expected.into(),
                        actual: Some(actual),
                    });
                }
            }
            let mut text = String::from_utf8(bytes)
                .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
            let start = text.find(old).ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "edit source text was not found",
                )
            })?;
            let next_boundary = start + old.chars().next().expect("nonempty old text").len_utf8();
            if text[next_boundary..].contains(old) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "edit source text must have exactly one match",
                )
                .into());
            }
            text.replace_range(start..start + old.len(), new);
            let sha256 = storage::sha256(text.as_bytes());
            let mut pending = storage::PendingFile::at(target.clone())?;
            pending.write_all(text.as_bytes())?;
            pending.prepare()?;
            let _directory_lock = target.lock()?;
            if !target.same_location(&self.write_target(&self.resolve_existing(path)?)?)? {
                return Err(ExecutionError::InvalidPath(
                    "file destination changed during edit".into(),
                ));
            }
            self.check_write_path(&resolved)?;
            if !revision.is_current_at(&target)? {
                continue;
            }
            pending.publish()?;
            return Ok(FileWriteReceipt {
                path: path.into(),
                sha256,
                size_bytes: text.len() as u64,
            });
        }
    }

    /// Some("") requires an absent destination; Some(digest) replaces that
    /// revision only. None permits replacement of the current file.
    pub fn write(
        &self,
        path: &str,
        data: &[u8],
        expected_sha256: Option<&str>,
    ) -> Result<FileWriteReceipt> {
        self.write_stream(path, data, expected_sha256)
    }

    pub fn write_stream(
        &self,
        path: &str,
        mut source: impl Read,
        expected_sha256: Option<&str>,
    ) -> Result<FileWriteReceipt> {
        let mut upload = self.begin_upload(path, expected_sha256)?;
        let mut buffer = [0; 64 * 1024];
        loop {
            let count = match source.read(&mut buffer) {
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                result => result?,
            };
            if count == 0 {
                return upload.finish();
            }
            upload.write_chunk(&buffer[..count])?;
        }
    }

    pub fn begin_upload(
        &self,
        path: &str,
        expected_sha256: Option<&str>,
    ) -> Result<WorkspaceUpload> {
        let resolved = self.resolve_write(path)?;
        self.check_write_path(&resolved)?;
        let target = self.write_target(&resolved)?;
        let pending = storage::PendingFile::at(target.clone())?;
        Ok(WorkspaceUpload {
            workspace: self.clone(),
            path: path.into(),
            target,
            expected_sha256: expected_sha256.map(str::to_owned),
            pending,
            digest: Sha256::new(),
            size_bytes: 0,
        })
    }
}

impl WorkspaceUpload {
    pub fn write_chunk(&mut self, data: &[u8]) -> Result<()> {
        self.pending.write_all(data)?;
        self.digest.update(data);
        self.size_bytes += data.len() as u64;
        Ok(())
    }

    pub fn finish(mut self) -> Result<FileWriteReceipt> {
        self.pending.prepare()?;
        let sha256 = format!("{:x}", self.digest.finalize());
        loop {
            let mut revision = None;
            let mut actual = None;
            if self.expected_sha256.is_some() {
                match storage::FileRevision::at(&self.target) {
                    Ok(mut file) => {
                        actual = Some(storage::reader_sha256(&mut file.file)?);
                        revision = Some(file);
                    }
                    Err(ExecutionError::Io(error))
                        if error.kind() == std::io::ErrorKind::NotFound =>
                    {
                        ()
                    }
                    Err(error) => return Err(error),
                }
            }
            let _directory_lock = self.target.lock()?;
            let resolved = self.workspace.resolve_write(&self.path)?;
            self.workspace.check_write_path(&resolved)?;
            if !self.target.same_location(&self.workspace.write_target(&resolved)?)? {
                return Err(ExecutionError::InvalidPath(
                    "file destination changed during upload".into(),
                ));
            }
            if let Some(expected) = &self.expected_sha256 {
                let unchanged = match &revision {
                    Some(file) => file.is_current_at(&self.target)?,
                    None => !self.target.exists()?,
                };
                if !unchanged {
                    continue;
                }
                if !(expected.is_empty() && actual.is_none())
                    && actual.as_deref() != Some(expected.as_str())
                {
                    return Err(ExecutionError::VersionConflict {
                        path: self.path,
                        expected: expected.clone(),
                        actual,
                    });
                }
            }
            self.pending.publish()?;
            return Ok(FileWriteReceipt {
                path: self.path,
                sha256,
                size_bytes: self.size_bytes,
            });
        }
    }
}
