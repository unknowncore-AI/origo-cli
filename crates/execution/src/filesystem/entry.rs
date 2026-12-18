use super::{checked_relative, EntryKind, Workspace};
use crate::{storage, ExecutionError, Result};
use cap_std::fs::{Dir, OpenOptions};
use std::{
    fs::File,
    io::{Read, Write},
    path::{Component, Path, PathBuf},
    sync::Arc,
};

pub struct WorkspaceEntry {
    workspace: Workspace,
    target: storage::FileTarget,
    _parents: Vec<Arc<Dir>>,
}

impl Workspace {
    pub fn bind_entry(&self, path: &str, create_parents: bool) -> Result<WorkspaceEntry> {
        let relative = checked_relative(path)?;
        let name = relative
            .file_name()
            .ok_or_else(|| ExecutionError::InvalidPath(path.into()))?;
        let absolute = self.root.join(&relative);
        self.check_write_path(&absolute)?;
        let mut parents = vec![Arc::new(open_directory(
            &self.root_directory,
            Path::new("."),
        )?)];
        for component in relative.parent().unwrap_or(Path::new("")).components() {
            let parent = parents.last().expect("workspace directory");
            let name = Path::new(component.as_os_str());
            if create_parents {
                match parent.create_dir(name) {
                    Ok(()) => (),
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => (),
                    Err(error) => return Err(error.into()),
                }
            }
            parents.push(Arc::new(open_directory(parent, name)?));
        }
        let target = storage::FileTarget {
            directory: parents.last().expect("entry parent").clone(),
            name: name.to_owned(),
            path: absolute,
        };
        if !target.same_location(&self.write_target(&target.path)?)? {
            return Err(ExecutionError::InvalidPath(path.into()));
        }
        Ok(WorkspaceEntry {
            workspace: self.clone(),
            target,
            _parents: parents,
        })
    }
}

impl WorkspaceEntry {
    pub fn kind(&self) -> Result<Option<EntryKind>> {
        Ok(self.target.metadata()?.map(|metadata| {
            if is_alias(&metadata) {
                EntryKind::Symlink
            } else if metadata.is_dir() {
                EntryKind::Directory
            } else if metadata.is_file() {
                EntryKind::File
            } else {
                EntryKind::Other
            }
        }))
    }

    pub fn read(&self) -> Result<Vec<u8>> {
        if self.kind()? != Some(EntryKind::File) {
            return Err(ExecutionError::Unsupported("entry is not a regular file"));
        }
        let mut bytes = Vec::new();
        self.target.open()?.read_to_end(&mut bytes)?;
        Ok(bytes)
    }

    pub fn open_lock(&self) -> Result<File> {
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true);
        nofollow(&mut options);
        let file = self
            .target
            .directory
            .open_with(&self.target.name, &options)?
            .into_std();
        if !file.metadata()?.is_file() {
            return Err(ExecutionError::Unsupported(
                "lock entry is not a regular file",
            ));
        }
        Ok(file)
    }

    pub fn write(&self, bytes: &[u8]) -> Result<()> {
        let mut pending = storage::PendingFile::at(self.target.clone())?;
        pending.write_all(bytes)?;
        pending.publish()
    }

    pub fn read_link(&self) -> Result<PathBuf> {
        Ok(self
            .target
            .directory
            .read_link_contents(&self.target.name)?)
    }

    pub fn alias_points_to(&self, destination: &Self) -> Result<bool> {
        let mut path = PathBuf::new();
        for component in self
            .target
            .path
            .parent()
            .expect("entry parent")
            .join(self.read_link()?)
            .components()
        {
            match component {
                Component::ParentDir => {
                    path.pop();
                }
                Component::CurDir => (),
                other => path.push(other.as_os_str()),
            }
        }
        let Ok(relative) = self.workspace.root_relative(&path) else {
            return Ok(false);
        };
        let Ok(actual) = self.workspace.root_directory.open_dir(relative) else {
            return Ok(false);
        };
        let expected = open_directory(
            &destination.target.directory,
            Path::new(&destination.target.name),
        )?;
        Ok(storage::directory_identity(&actual)? == storage::directory_identity(&expected)?)
    }

    pub fn directory_is_empty(&self) -> Result<bool> {
        let directory = open_directory(&self.target.directory, Path::new(&self.target.name))?;
        Ok(directory.entries()?.next().transpose()?.is_none())
    }

    pub fn remove_empty_directory(&self) -> Result<()> {
        self.target.directory.remove_dir(&self.target.name)?;
        self.target.sync_directory()
    }

    pub fn remove_alias(&self) -> Result<()> {
        let metadata = self.target.directory.symlink_metadata(&self.target.name)?;
        if !is_alias(&metadata) {
            return Err(ExecutionError::Unsupported("entry is not an alias"));
        }
        crate::file_ops::remove_link_at(&self.target, &metadata)?;
        self.target.sync_directory()
    }

    pub fn rename_to(&self, destination: &Self) -> Result<()> {
        crate::file_ops::rename_exclusive_at(&self.target, &destination.target)?;
        self.target.sync_directory()?;
        destination.target.sync_directory()
    }

    pub fn ensure_directory_alias_to(&self, destination: &Self) -> Result<()> {
        let _destination = open_directory(
            &destination.target.directory,
            Path::new(&destination.target.name),
        )?;
        match self.kind()? {
            None => self.alias_directory_to(destination),
            Some(EntryKind::Symlink) if self.alias_points_to(destination)? => Ok(()),
            Some(_) => Err(ExecutionError::Unsupported(
                "existing entry is not the requested directory alias",
            )),
        }
    }

    pub fn alias_directory_to(&self, destination: &Self) -> Result<()> {
        #[cfg(unix)]
        {
            let parent = self.target.path.parent().expect("entry parent");
            let common = parent
                .ancestors()
                .find(|root| destination.target.path.starts_with(root))
                .ok_or_else(|| ExecutionError::InvalidPath("alias has no common root".into()))?;
            let mut relative = PathBuf::new();
            for _ in parent
                .strip_prefix(common)
                .expect("common root")
                .components()
            {
                relative.push("..");
            }
            relative.push(
                destination
                    .target
                    .path
                    .strip_prefix(common)
                    .expect("common root"),
            );
            self.target
                .directory
                .symlink_contents(relative, &self.target.name)?;
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            let output = std::process::Command::new("cmd.exe")
                .raw_arg("/d /v:off /c mklink /J \"%AROS_LAYOUT_LINK%\" \"%AROS_LAYOUT_TARGET%\"")
                .env("AROS_LAYOUT_LINK", self.target.native_path()?)
                .env("AROS_LAYOUT_TARGET", destination.target.native_path()?)
                .creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW)
                .output()?;
            if !output.status.success() {
                return Err(
                    std::io::Error::other(String::from_utf8_lossy(&output.stderr).trim()).into(),
                );
            }
        }
        self.target.sync_directory()
    }
}

fn open_directory(parent: &Dir, path: &Path) -> Result<Dir> {
    let mut options = OpenOptions::new();
    options.read(true);
    nofollow(&mut options);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        options.custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use cap_std::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_LIST_DIRECTORY,
            FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE,
        };
        options
            .access_mode(FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = parent.open_with(path, &options)?;
    let metadata = file.metadata()?;
    if !metadata.is_dir() || is_alias(&metadata) {
        return Err(ExecutionError::InvalidPath(path.display().to_string()));
    }
    Ok(Dir::from_std_file(file.into_std()))
}

fn nofollow(options: &mut OpenOptions) {
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use cap_std::fs::OpenOptionsExt;
        options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
}

fn is_alias(metadata: &cap_std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use cap_std::fs::MetadataExt;
        metadata.file_attributes()
            & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT
            != 0
    }
    #[cfg(not(windows))]
    metadata.file_type().is_symlink()
}
