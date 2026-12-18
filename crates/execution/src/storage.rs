use crate::{ExecutionError, Result};
use cap_std::fs::Dir;
use serde::{de::DeserializeOwned, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
mod target;
pub(crate) use target::{directory_identity, FileTarget};

type PendingDirectory = Arc<Mutex<Weak<Dir>>>;
const TEMP_PREFIX: &str = ".aros-tmp-";
static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
static PENDING_FILES: Mutex<BTreeMap<PathBuf, PendingDirectory>> = Mutex::new(BTreeMap::new());

pub(crate) fn published_names(directory: &Dir) -> Result<Vec<OsString>> {
    let mut names = Vec::new();
    for entry in directory.entries()? {
        let name = entry?.file_name();
        if !is_pending_file(directory, &name)? {
            names.push(name);
        }
    }
    names.sort_unstable();
    Ok(names)
}

fn is_pending_file(directory: &Dir, name: &OsStr) -> Result<bool> {
    if !name.as_encoded_bytes().starts_with(TEMP_PREFIX.as_bytes()) {
        return Ok(false);
    }
    let pending = PENDING_FILES.lock().unwrap().get(Path::new(name)).cloned();
    let Some(pending) = pending else {
        return Ok(false);
    };
    let Some(parent) = pending.lock().unwrap().upgrade() else {
        return Ok(false);
    };
    Ok(directory_identity(&parent)? == directory_identity(directory)?)
}

pub(crate) fn atomic_write(path: &Path, data: &[u8]) -> Result<()> {
    let mut pending = PendingFile::new(path)?;
    pending.write_all(data)?;
    pending.publish()
}

/// A same-directory replacement. Dropping an unfinished write removes only
/// its temporary file; the existing published file remains readable.
pub(crate) struct PendingFile {
    target: FileTarget,
    temporary: Option<PathBuf>,
    file: Option<File>,
    prepared: bool,
}

impl PendingFile {
    pub(crate) fn new(path: &Path) -> Result<Self> {
        Self::at(FileTarget::ambient(path)?)
    }

    pub(crate) fn at(target: FileTarget) -> Result<Self> {
        let mut options = cap_std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        loop {
            let sequence = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
            let temporary = PathBuf::from(format!("{TEMP_PREFIX}{}-{sequence}", std::process::id()));
            if temporary.as_os_str() == target.name {
                continue;
            }
            let slot = PendingDirectory::default();
            let mut parent = slot.lock().unwrap();
            PENDING_FILES
                .lock()
                .unwrap()
                .insert(temporary.clone(), slot.clone());
            let file = match target.directory.open_with(&temporary, &options) {
                Ok(file) => file.into_std(),
                Err(error) => {
                    PENDING_FILES.lock().unwrap().remove(&temporary);
                    if error.kind() == std::io::ErrorKind::AlreadyExists {
                        continue;
                    }
                    return Err(error.into());
                }
            };
            *parent = Arc::downgrade(&target.directory);
            return Ok(Self {
                target,
                temporary: Some(temporary),
                file: Some(file),
                prepared: false,
            });
        }
    }

    /// Persist staged data before acquiring a directory publication lock.
    pub(crate) fn prepare(&mut self) -> Result<()> {
        if !self.prepared {
            self.file
                .as_ref()
                .expect("pending file is open")
                .sync_all()?;
            self.prepared = true;
        }
        Ok(())
    }

    pub(crate) fn publish(mut self) -> Result<()> {
        self.prepare()?;
        #[cfg(windows)]
        let _publication = self.target.lock()?;
        let permissions = match self.target.directory.metadata(&self.target.name) {
            Ok(metadata) if metadata.is_file() => Some(metadata.permissions()),
            Ok(_) => {
                return Err(ExecutionError::Unsupported(
                    "atomic replacement requires a regular file",
                ))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        let file = self
            .file
            .take()
            .expect("pending file is open before publication");
        if let Some(permissions) = permissions {
            let permissions = permissions.into_std(&file)?;
            if file.metadata()?.permissions() != permissions {
                file.set_permissions(permissions)?;
                file.sync_all()?;
            }
        }
        drop(file);
        let temporary = self.temporary.as_ref().expect("unpublished file");
        self.target.replace(temporary)?;
        PENDING_FILES.lock().unwrap().remove(temporary);
        self.temporary = None;
        self.target.sync_directory()?;
        Ok(())
    }
}

impl Write for PendingFile {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.prepared = false;
        self.file
            .as_mut()
            .expect("pending file is open")
            .write(data)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.file.as_mut().expect("pending file is open").flush()
    }
}

/// The original open file pins its native identity while a caller reads or
/// hashes it without holding a directory lock. Publication compares this
/// version under the normal writer lock and retries if another writer won.
pub(crate) struct FileRevision {
    pub file: File,
    version: FileVersion,
}

#[derive(PartialEq, Eq)]
struct FileVersion {
    identity: [u64; 4],
    bytes: u64,
    modified: std::time::SystemTime,
}

impl FileRevision {
    pub(crate) fn open(path: &Path) -> Result<Self> {
        Self::from_file(open_regular(path)?)
    }

    pub(crate) fn at(target: &FileTarget) -> Result<Self> {
        Self::from_file(target.open()?)
    }

    fn from_file(file: File) -> Result<Self> {
        let version = file_version(&file)?;
        Ok(Self { file, version })
    }

    pub(crate) fn is_current(&self, path: &Path) -> Result<bool> {
        self.matches(open_regular(path))
    }

    pub(crate) fn is_current_at(&self, target: &FileTarget) -> Result<bool> {
        self.matches(target.open())
    }

    fn matches(&self, current: Result<File>) -> Result<bool> {
        if file_version(&self.file)? != self.version {
            return Ok(false);
        }
        let current = match current {
            Ok(file) => file,
            Err(ExecutionError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(false)
            }
            Err(error) => return Err(error),
        };
        Ok(file_version(&current)? == self.version)
    }
}

fn file_version(file: &File) -> Result<FileVersion> {
    let metadata = file.metadata()?;
    #[cfg(unix)]
    let identity = {
        use std::os::unix::fs::MetadataExt;
        [
            metadata.dev(),
            metadata.ino(),
            metadata.ctime() as u64,
            metadata.ctime_nsec() as u64,
        ]
    };
    #[cfg(windows)]
    let identity = {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
        };
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        [
            info.dwVolumeSerialNumber as u64,
            ((info.nFileIndexHigh as u64) << 32) | info.nFileIndexLow as u64,
            0,
            0,
        ]
    };
    #[cfg(not(any(unix, windows)))]
    return Err(ExecutionError::Unsupported("native file revision identity"));
    #[cfg(any(unix, windows))]
    Ok(FileVersion {
        identity,
        bytes: metadata.len(),
        modified: metadata.modified()?,
    })
}

impl Drop for PendingFile {
    fn drop(&mut self) {
        if let Some(temporary) = &self.temporary {
            drop(self.file.take());
            let _ = self.target.directory.remove_file(temporary);
            PENDING_FILES.lock().unwrap().remove(temporary);
        }
    }
}

pub(crate) fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    atomic_write(path, &serde_json::to_vec(value)?)
}

pub(crate) fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T> {
    Ok(serde_json::from_slice(&read_published_file(path)?)?)
}

/// Read a complete file published by the execution store or Workspace::write.
/// Readers acquire a stable file handle at publication, then read independently
/// of other writers. Replacing the path does not replace that open file.
pub fn read_published_file(path: &Path) -> Result<Vec<u8>> {
    let mut file = open_regular(path)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Presence checks for mutable state must also avoid the replacement window.
pub(crate) fn published_file_exists(path: &Path) -> Result<bool> {
    #[cfg(windows)]
    let _publication = match crate::platform::lock_directory(
        path.parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new(".")),
    ) {
        Ok(lock) => lock,
        Err(ExecutionError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(false)
        }
        Err(error) => return Err(error),
    };
    match fs::metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

pub(crate) fn sha256(data: &[u8]) -> String {
    format!("{:x}", Sha256::digest(data))
}

pub(crate) fn file_sha256(path: &Path) -> Result<String> {
    reader_sha256(open_regular(path)?)
}

pub(crate) fn reader_sha256(mut reader: impl Read) -> Result<String> {
    let mut digest = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    loop {
        let length = reader.read(&mut buffer)?;
        if length == 0 {
            break;
        }
        digest.update(&buffer[..length]);
    }
    Ok(format!("{:x}", digest.finalize()))
}

pub(crate) fn open_regular(path: &Path) -> Result<File> {
    // ReplaceFileW briefly opens its replacement without sharing. Synchronize
    // handle acquisition with publication, then release before reading any
    // content so a large asset does not serialize unrelated directory work.
    #[cfg(windows)]
    let _publication = crate::platform::lock_directory(
        path.parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new(".")),
    )?;
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(ExecutionError::Unsupported(
            "file reading requires a regular file",
        ));
    }
    Ok(file)
}
