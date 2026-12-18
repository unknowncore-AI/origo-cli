use crate::{ExecutionError, Result};
use std::io;
#[cfg(windows)]
use std::path::Path;

pub(crate) fn rename_exclusive_at(
    source: &crate::storage::FileTarget,
    destination: &crate::storage::FileTarget,
) -> Result<()> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let result = {
        use std::{
            ffi::CString,
            os::{fd::AsRawFd, unix::ffi::OsStrExt},
        };
        let source_fd = source.directory.as_raw_fd();
        let destination_fd = destination.directory.as_raw_fd();
        let source =
            CString::new(source.name.as_bytes()).map_err(|_| super::invalid("NUL in file path"))?;
        let destination = CString::new(destination.name.as_bytes())
            .map_err(|_| super::invalid("NUL in file path"))?;
        #[cfg(target_os = "linux")]
        let status = unsafe {
            libc::renameat2(
                source_fd,
                source.as_ptr(),
                destination_fd,
                destination.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        #[cfg(target_os = "macos")]
        let status = unsafe {
            libc::renameatx_np(
                source_fd,
                source.as_ptr(),
                destination_fd,
                destination.as_ptr(),
                libc::RENAME_EXCL,
            )
        };
        if status == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    };
    #[cfg(windows)]
    let result = {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_WRITE_THROUGH};
        let wide = |path: &Path| -> Result<Vec<u16>> {
            let mut value: Vec<u16> = path.as_os_str().encode_wide().collect();
            if value.contains(&0) {
                return Err(super::invalid("NUL in file path"));
            }
            value.push(0);
            Ok(value)
        };
        let source = wide(&source.native_path()?)?;
        let destination = wide(&destination.native_path()?)?;
        if unsafe {
            MoveFileExW(
                source.as_ptr(),
                destination.as_ptr(),
                MOVEFILE_WRITE_THROUGH,
            )
        } != 0
        {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    };
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    let result: io::Result<()> = Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "exclusive rename requires Linux, macOS or Windows",
    ));
    match result {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::CrossesDevices => {
            Err(ExecutionError::Unsupported(
                "moving across filesystems; copy explicitly before deleting the source",
            ))
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            Err(ExecutionError::FileOperationConflict(
                "destination already exists; choose another path".into(),
            ))
        }
        Err(error) => Err(error.into()),
    }
}

pub(crate) fn remove_link_at(
    target: &crate::storage::FileTarget,
    _metadata: &cap_std::fs::Metadata,
) -> Result<()> {
    #[cfg(windows)]
    {
        use cap_std::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY;
        if _metadata.file_attributes() & FILE_ATTRIBUTE_DIRECTORY != 0 {
            target.directory.remove_dir(&target.name)?;
            return Ok(());
        }
    }
    target.directory.remove_file(&target.name)?;
    Ok(())
}
