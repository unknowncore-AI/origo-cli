//! The installer takes the exclusive side of this same file lock. Service and
//! independent execution owners retain shared leases for their installed code.
use std::{
    fs::{File, OpenOptions},
    io,
    path::Path,
};

pub fn lease_runtime(root: &Path) -> io::Result<File> {
    let path = root.join(".use.lock");
    // Installed code can be mounted read-only in a research process. Both flock
    // and Windows LockFileEx accept a read handle for this shared lease; only
    // the installation owner needs write access when creating the lock file.
    let file = match File::open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)?,
        Err(error) => return Err(error),
    };
    fs2::FileExt::try_lock_shared(&file).map_err(|error| {
        if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() {
            io::Error::new(
                io::ErrorKind::WouldBlock,
                "This Runtime is being removed or updated",
            )
        } else {
            error
        }
    })?;
    if !root.join("bin/origo").is_file() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "The selected Runtime is no longer installed",
        ));
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn existing_readonly_lock_keeps_the_same_installer_exclusion() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("bin")).unwrap();
        std::fs::write(root.path().join("bin/origo"), "").unwrap();
        // Writable installation owners can still create an absent lock.
        drop(lease_runtime(root.path()).unwrap());
        let path = root.path().join(".use.lock");
        let installer = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let original = std::fs::metadata(&path).unwrap().permissions();
        let mut readonly = original.clone();
        readonly.set_readonly(true);
        std::fs::set_permissions(&path, readonly).unwrap();
        let lease = lease_runtime(root.path());
        std::fs::set_permissions(&path, original).unwrap();
        let lease = lease.unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 0);
        assert_eq!(
            fs2::FileExt::try_lock_exclusive(&installer)
                .unwrap_err()
                .raw_os_error(),
            fs2::lock_contended_error().raw_os_error()
        );
        drop(lease);
        fs2::FileExt::try_lock_exclusive(&installer).unwrap();
        assert_eq!(
            lease_runtime(root.path()).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }
}
