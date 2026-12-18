//! Streaming immutable content capture, independent of catalog transactions.
use crate::{Error, Result};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{Cursor, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;

pub const CAPTURE_BUFFER_BYTES: usize = 64 * 1024;
/// Historical prefix size, retained for compatibility and regression fixtures.
/// Full-text coverage is no longer capped at this boundary.
pub const TEXT_INDEX_LIMIT_BYTES: usize = 256 * 1024;

pub(crate) struct ContentStore {
    root: PathBuf,
    staging: PathBuf,
}

pub(crate) struct CapturedContent {
    staged: NamedTempFile,
    pub sha256: String,
    pub size_bytes: u64,
    pub index: BodyIndex,
}

pub(crate) struct BodyIndex {
    pub text: String,
    pub status: &'static str,
    pub reason: Option<&'static str>,
}

impl ContentStore {
    pub fn open(root: &Path) -> Self {
        Self {
            root: root.join("content"),
            staging: root.join("staging"),
        }
    }

    pub fn initialize(&self) -> Result<()> {
        fs::create_dir_all(&self.root)?;
        fs::create_dir_all(&self.staging)?;
        sync_directory(self.root.parent().unwrap())?;
        Ok(())
    }

    pub fn capture_owned_text(&self, text: String, media_type: &str) -> Result<CapturedContent> {
        // The request already owns these bytes. Capture the immutable file,
        // then transfer that allocation into the index instead of cloning it.
        let mut captured = self.capture(Cursor::new(text.as_bytes()), "application/octet-stream")?;
        captured.index = BodyIndex::from_bytes(text.into_bytes(), text_media_type(media_type));
        Ok(captured)
    }

    pub fn capture_file(&self, path: &Path, media_type: &str) -> Result<CapturedContent> {
        let mut file = File::open(path)?;
        let before = file.metadata()?;
        if !before.is_file() {
            return Err(Error::Invalid(
                "source_path must name a regular file".into(),
            ));
        }
        let text_capacity = usize::try_from(before.len()).unwrap_or_default();
        let captured = self.capture_with_capacity(&mut file, media_type, text_capacity)?;
        let after = file.metadata()?;
        if before.len() != after.len()
            || before.modified()? != after.modified()?
            || captured.size_bytes != after.len()
        {
            return Err(Error::Conflict(
                "source file changed during capture; retry with a stable source".into(),
            ));
        }
        Ok(captured)
    }

    pub fn capture(&self, reader: impl Read, media_type: &str) -> Result<CapturedContent> {
        self.capture_with_capacity(reader, media_type, 0)
    }

    fn capture_with_capacity(
        &self, mut reader: impl Read, media_type: &str, text_capacity: usize,
    ) -> Result<CapturedContent> {
        let mut staged = self.staging_file()?;
        let mut hasher = Sha256::new();
        let mut buffer = [0u8; CAPTURE_BUFFER_BYTES];
        let mut size_bytes = 0u64;
        let textual = text_media_type(media_type);
        let mut text = Vec::with_capacity(if textual { text_capacity } else { 0 });
        loop {
            let count = match reader.read(&mut buffer) {
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                result => result?,
            };
            if count == 0 {
                break;
            }
            let chunk = &buffer[..count];
            staged.write_all(chunk)?;
            hasher.update(chunk);
            size_bytes += count as u64;
            if textual {
                text.extend_from_slice(chunk);
            }
        }
        staged.as_file().sync_all()?;
        Ok(CapturedContent {
            staged,
            sha256: format!("{:x}", hasher.finalize()),
            size_bytes,
            index: BodyIndex::from_bytes(text, textual),
        })
    }

    pub fn staging_file(&self) -> Result<NamedTempFile> {
        Ok(NamedTempFile::new_in(&self.staging)?)
    }

    pub fn publish(&self, captured: CapturedContent) -> Result<BodyIndex> {
        let path = self.path(&captured.sha256)?;
        let parent = path.parent().unwrap();
        fs::create_dir_all(parent)?;
        match captured.staged.persist_noclobber(&path) {
            Ok(_) => {}
            Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {
                let mut file = self.open_file(&captured.sha256, captured.size_bytes)?;
                let mut hasher = Sha256::new();
                let mut buffer = [0u8; CAPTURE_BUFFER_BYTES];
                loop {
                    let count = file.read(&mut buffer)?;
                    if count == 0 {
                        break;
                    }
                    hasher.update(&buffer[..count]);
                }
                if format!("{:x}", hasher.finalize()) != captured.sha256 {
                    return Err(Error::Integrity(
                        "existing content does not match its SHA-256; refusing replacement".into(),
                    ));
                }
            }
            Err(error) => return Err(Error::Io(error.error)),
        }
        // A concurrent publisher may have created the same link before syncing
        // its directory. Every catalog writer ensures the reference is durable.
        sync_directory(parent)?;
        sync_directory(&self.root)?;
        Ok(captured.index)
    }

    pub fn read(
        &self,
        sha256: &str,
        size_bytes: u64,
        offset: u64,
        limit: usize,
    ) -> Result<Vec<u8>> {
        let mut file = self.open_file(sha256, size_bytes)?;
        file.seek(SeekFrom::Start(offset))?;
        let count = (size_bytes - offset).min(limit as u64) as usize;
        let mut bytes = vec![0; count];
        file.read_exact(&mut bytes)?;
        Ok(bytes)
    }

    pub fn open_file(&self, sha256: &str, size_bytes: u64) -> Result<File> {
        let path = self.path(sha256)?;
        let metadata = fs::symlink_metadata(&path)?;
        if !metadata.is_file() || metadata.len() != size_bytes {
            return Err(Error::Integrity(
                "stored content differs from its recorded size/type".into(),
            ));
        }
        Ok(File::open(path)?)
    }

    pub fn index(&self, sha256: &str, size_bytes: u64, media_type: &str) -> Result<BodyIndex> {
        let textual = text_media_type(media_type);
        let mut text = Vec::new();
        if textual {
            self.open_file(sha256, size_bytes)?
                .read_to_end(&mut text)?;
        }
        Ok(BodyIndex::from_bytes(text, textual))
    }

    pub(crate) fn path(&self, sha256: &str) -> Result<PathBuf> {
        if sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(Error::Integrity("invalid content hash in catalog".into()));
        }
        Ok(self.root.join(&sha256[..2]).join(sha256))
    }
}

impl BodyIndex {
    fn from_bytes(bytes: Vec<u8>, textual: bool) -> Self {
        if !textual {
            return Self {
                text: String::new(),
                status: "not_indexed",
                reason: Some("unsupported_media_type"),
            };
        }
        match String::from_utf8(bytes) {
            Ok(text) => Self { text, status: "complete", reason: None },
            Err(_) => Self { text: String::new(), status: "not_indexed", reason: Some("invalid_utf8") },
        }
    }
}

fn text_media_type(media_type: &str) -> bool {
    let mime = media_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    mime.starts_with("text/")
        || matches!(mime.as_str(), "application/json" | "application/xml")
        || mime.ends_with("+json")
        || mime.ends_with("+xml")
}

pub(crate) fn sync_directory(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    File::open(path)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}
