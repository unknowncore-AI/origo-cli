use super::file_version;
use crate::{ExecutionError, Result};
use cap_std::{
    ambient_authority,
    fs::{Dir, OpenOptions},
};
use std::{
    ffi::OsString,
    fs::File,
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(Clone, Debug)]
pub(crate) struct FileTarget {
    pub(crate) directory: Arc<Dir>,
    pub(crate) name: OsString,
    pub(crate) path: PathBuf,
}

impl FileTarget {
    pub(crate) fn sibling(&self, name: &std::ffi::OsStr) -> Self {
        Self {
            directory: self.directory.clone(),
            name: name.to_owned(),
            path: self.path.parent().expect("file has parent").join(name),
        }
    }

    pub(crate) fn metadata(&self) -> Result<Option<cap_std::fs::Metadata>> {
        match self.directory.symlink_metadata(&self.name) {
            Ok(value) => Ok(Some(value)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    pub(crate) fn identity(&self) -> Result<String> {
        #[cfg(unix)]
        {
            use cap_std::fs::MetadataExt;
            let metadata = self.directory.symlink_metadata(&self.name)?;
            Ok(format!("{}:{}", metadata.dev(), metadata.ino()))
        }
        #[cfg(windows)]
        {
            use cap_std::fs::OpenOptionsExt;
            use windows_sys::Win32::Storage::FileSystem::{
                FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
            };
            let mut options = OpenOptions::new();
            options
                .read(true)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT);
            native_identity(&self.directory.open_with(&self.name, &options)?.into_std())
        }
    }

    pub(crate) fn directory_identity(&self) -> Result<String> {
        directory_identity(&self.directory)
    }

    pub(crate) fn ambient(path: &Path) -> Result<Self> {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        Self::new(
            Dir::open_ambient_dir(parent, ambient_authority())?,
            path.to_owned(),
        )
    }

    pub(crate) fn new(directory: Dir, path: PathBuf) -> Result<Self> {
        let name = path
            .file_name()
            .ok_or_else(|| ExecutionError::InvalidPath(path.display().to_string()))?
            .to_owned();
        Ok(Self {
            directory: Arc::new(directory),
            name,
            path,
        })
    }

    pub(crate) fn open(&self) -> Result<File> {
        #[cfg(windows)]
        let _publication = self.lock()?;
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use cap_std::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NONBLOCK);
        }
        let file = self.directory.open_with(&self.name, &options)?.into_std();
        if !file.metadata()?.is_file() {
            return Err(ExecutionError::Unsupported(
                "file reading requires a regular file",
            ));
        }
        Ok(file)
    }

    pub(crate) fn same_location(&self, other: &Self) -> Result<bool> {
        if self.name != other.name || self.path != other.path {
            return Ok(false);
        }
        let left = file_version(&self.directory.try_clone()?.into_std_file())?;
        let right = file_version(&other.directory.try_clone()?.into_std_file())?;
        Ok(left.identity[..2] == right.identity[..2])
    }

    pub(crate) fn exists(&self) -> Result<bool> {
        Ok(self.directory.try_exists(&self.name)?)
    }

    pub(crate) fn sync_directory(&self) -> Result<()> {
        #[cfg(unix)]
        self.directory.open(".")?.into_std().sync_all()?;
        Ok(())
    }

    #[cfg(unix)]
    pub(crate) fn lock(&self) -> Result<File> {
        let directory = self.directory.open(".")?.into_std();
        fs2::FileExt::lock_exclusive(&directory)?;
        Ok(directory)
    }

    #[cfg(windows)]
    pub(crate) fn lock(&self) -> Result<crate::platform::DirectoryLock> {
        crate::platform::lock_directory(&self.native_directory_path()?)
    }

    #[cfg(windows)]
    pub(crate) fn native_path(&self) -> Result<PathBuf> {
        Ok(self.native_directory_path()?.join(&self.name))
    }

    #[cfg(windows)]
    fn native_directory_path(&self) -> Result<PathBuf> {
        use std::os::windows::{ffi::OsStringExt, io::AsRawHandle};
        use windows_sys::Win32::Storage::FileSystem::GetFinalPathNameByHandleW;
        let mut buffer = vec![0u16; 512];
        loop {
            let length = unsafe {
                GetFinalPathNameByHandleW(
                    self.directory.as_raw_handle(),
                    buffer.as_mut_ptr(),
                    buffer.len() as u32,
                    0,
                )
            };
            if length == 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            if (length as usize) < buffer.len() {
                return Ok(PathBuf::from(OsString::from_wide(
                    &buffer[..length as usize],
                )));
            }
            buffer.resize(length as usize + 1, 0);
        }
    }

    pub(crate) fn replace(&self, temporary: &Path) -> Result<()> {
        #[cfg(windows)]
        {
            let parent = self.native_directory_path()?;
            crate::platform::atomic_replace(&parent.join(temporary), &parent.join(&self.name))?;
        }
        #[cfg(not(windows))]
        self.directory
            .rename(temporary, &self.directory, &self.name)?;
        Ok(())
    }
}

pub(crate) fn directory_identity(directory: &Dir) -> Result<String> {
    native_identity(&directory.try_clone()?.into_std_file())
}

fn native_identity(file: &File) -> Result<String> {
    let version = file_version(file)?;
    #[cfg(unix)]
    return Ok(format!("{}:{}", version.identity[0], version.identity[1]));
    #[cfg(windows)]
    return Ok(format!(
        "{}:{}:{}",
        version.identity[0],
        version.identity[1] >> 32,
        version.identity[1] & 0xffff_ffff
    ));
}
