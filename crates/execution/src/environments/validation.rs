//! Disposable observations of validated installations. Environment definitions
//! and execution receipts remain authoritative; this cache only avoids reading
//! unchanged materials again in each independently launched supervisor.
use super::{EnvironmentConfig, EnvironmentConfigExt};
use crate::{backends::invalid, storage, Result};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
    time::SystemTime,
};

const FORMAT_VERSION: u32 = 4;

#[derive(Default, Serialize, Deserialize)]
pub(super) struct Materials(Vec<Observation>);

#[derive(PartialEq, Eq, Serialize, Deserialize)]
struct Observation {
    path: PathBuf,
    links: Vec<(PathBuf, PathBuf)>,
    stamp: Option<Stamp>,
}

impl Observation {
    fn read(path: &Path) -> Result<Self> {
        let mut target = path.to_owned();
        let mut links = Vec::new();
        loop {
            let metadata = match fs::symlink_metadata(&target) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
                Err(error) => return Err(error.into()),
            };
            if !metadata.is_symlink() {
                break;
            }
            if links.len() >= 40 {
                return Err(invalid("environment material has too many symbolic links"));
            }
            let link = fs::read_link(&target)?;
            links.push((target.clone(), link.clone()));
            target = target.parent().unwrap_or(Path::new("")).join(link);
        }
        Ok(Self {
            path: path.to_owned(),
            links,
            stamp: stamp(path)?,
        })
    }
}

#[derive(PartialEq, Eq, Serialize, Deserialize)]
struct Stamp {
    canonical: PathBuf,
    identity: [u64; 4],
    bytes: u64,
    modified: SystemTime,
    attributes: u64,
}

fn stamp(path: &Path) -> Result<Option<Stamp>> {
    let canonical = match fs::canonicalize(path) {
        Ok(path) => path,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let metadata = fs::metadata(&canonical)?;
    #[cfg(unix)]
    let (identity, attributes) = {
        use std::os::unix::fs::MetadataExt;
        (
            [
                metadata.dev(),
                metadata.ino(),
                metadata.ctime() as u64,
                metadata.ctime_nsec() as u64,
            ],
            metadata.mode() as u64,
        )
    };
    #[cfg(windows)]
    let (identity, attributes) = {
        use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
        use windows_sys::Win32::Storage::FileSystem::{
            FileBasicInfo, GetFileInformationByHandle, GetFileInformationByHandleEx,
            BY_HANDLE_FILE_INFORMATION, FILE_BASIC_INFO, FILE_FLAG_BACKUP_SEMANTICS,
            FILE_READ_ATTRIBUTES,
        };
        let file = fs::OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(&canonical)?;
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        let mut basic: FILE_BASIC_INFO = unsafe { std::mem::zeroed() };
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0
            || unsafe {
                GetFileInformationByHandleEx(
                    file.as_raw_handle(),
                    FileBasicInfo,
                    (&mut basic as *mut FILE_BASIC_INFO).cast(),
                    std::mem::size_of::<FILE_BASIC_INFO>() as u32,
                )
            } == 0
        {
            return Err(std::io::Error::last_os_error().into());
        }
        (
            [
                info.dwVolumeSerialNumber as u64,
                ((info.nFileIndexHigh as u64) << 32) | info.nFileIndexLow as u64,
                basic.ChangeTime as u64,
                0,
            ],
            info.dwFileAttributes as u64,
        )
    };
    #[cfg(not(any(unix, windows)))]
    return Err(crate::ExecutionError::Unsupported(
        "native environment material identity",
    ));
    #[cfg(any(unix, windows))]
    Ok(Some(Stamp {
        canonical,
        identity,
        bytes: metadata.len(),
        modified: metadata.modified()?,
        attributes,
    }))
}

impl Materials {
    /// Observe before reading a material. Missing optional configuration is
    /// observed too, so creating it invalidates a previous validation.
    pub(super) fn watch(&mut self, path: impl AsRef<Path>) -> Result<()> {
        let path = path.as_ref();
        if !self.0.iter().any(|item| item.path == path) {
            self.0.push(Observation::read(path)?);
        }
        Ok(())
    }

    fn current(&self) -> Result<bool> {
        for observation in &self.0 {
            if Observation::read(&observation.path)? != *observation {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

#[derive(Serialize, Deserialize)]
struct Validated<T> {
    format_version: u32,
    reference: aros_protocol::ExecutionEnvironmentRef,
    workspace: PathBuf,
    platform: String,
    // Admitted jobs validate saved paths; public registry inspection also
    // requires the existing workspace checks. A weaker check cannot satisfy it.
    confined: bool,
    materials: Materials,
    value: T,
}

pub(super) fn installed<T: Serialize + DeserializeOwned>(
    state: &Path,
    definition: &EnvironmentConfig,
    workspace: &Path,
    confined: bool,
    reuse: bool,
    cancel: Option<&Path>,
    verify: impl FnOnce(&mut Materials) -> Result<T>,
) -> Result<T> {
    let reference = definition.reference()?;
    let directory = state.join("environment-validation");
    let path = directory.join(format!("{}.json", reference.manifest_sha256));
    let cached = || cached(state, definition, workspace, confined);
    if reuse {
        if let Some(value) = cached() {
            return Ok(value);
        }
    }
    fs::create_dir_all(&directory)?;
    // Cold validation is shared only by this exact installed version. A hot
    // activation takes no lock and never waits for another environment.
    let lock =
        crate::process::open_lock(&directory.join(format!("{}.lock", reference.manifest_sha256)))?;
    if let Some(cancel) = cancel {
        loop {
            if cancel.exists() {
                return Err(invalid("environment activation cancelled"));
            }
            match fs2::FileExt::try_lock_exclusive(&lock) {
                Ok(()) => break,
                Err(error) if crate::platform::lock_is_contended(&error) => {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                Err(error) => return Err(error.into()),
            }
        }
    } else {
        fs2::FileExt::lock_exclusive(&lock)?;
    }
    if reuse {
        if let Some(value) = cached() {
            return Ok(value);
        }
    }
    match fs::remove_file(&path) {
        Ok(()) => (),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
        Err(error) => return Err(error.into()),
    }
    let mut materials = Materials::default();
    let value = verify(&mut materials)?;
    if !materials.current()? {
        return Err(invalid("environment materials changed during verification"));
    }
    storage::write_json(
        &path,
        &Validated {
            format_version: FORMAT_VERSION,
            reference,
            workspace: workspace.to_owned(),
            platform: format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
            confined,
            materials,
            value: &value,
        },
    )?;
    Ok(value)
}

pub(super) fn cached<T: DeserializeOwned>(
    state: &Path,
    definition: &EnvironmentConfig,
    workspace: &Path,
    confined: bool,
) -> Option<T> {
    let reference = definition.reference().ok()?;
    let path = state
        .join("environment-validation")
        .join(format!("{}.json", reference.manifest_sha256));
    let saved: Validated<T> = storage::read_json(&path).ok()?;
    (saved.format_version == FORMAT_VERSION
        && saved.reference == reference
        && saved.workspace == workspace
        && saved.platform == format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
        && (!confined || saved.confined)
        && !saved.materials.0.is_empty()
        && saved.materials.current().ok()?)
    .then_some(saved.value)
}
