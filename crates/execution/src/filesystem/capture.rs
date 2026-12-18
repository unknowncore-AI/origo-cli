use super::Workspace;
use crate::{storage, ExecutionError, Result};
use cap_std::fs::{Dir, Metadata, OpenOptions};
use std::{
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

pub struct DirectoryCapture {
    directory: Dir,
}

impl Workspace {
    pub fn capture_directory(&self, path: &str) -> Result<DirectoryCapture> {
        Ok(DirectoryCapture {
            directory: self.open_directory(&self.resolve_existing(path)?)?,
        })
    }
}

impl DirectoryCapture {
    pub fn write_tar(
        &self,
        output: impl Write,
        max_bytes: Option<u64>,
        max_entries: Option<usize>,
    ) -> Result<()> {
        self.write_tar_with_source_metadata(output, max_bytes, max_entries, true)
    }

    pub fn write_tar_with_source_metadata(
        &self,
        output: impl Write,
        max_bytes: Option<u64>,
        max_entries: Option<usize>,
        source_metadata: bool,
    ) -> Result<()> {
        let original = signature(&self.directory.dir_metadata()?)?;
        let mut capture = Capture {
            archive: tar::Builder::new(output),
            bytes: 0,
            entries: Vec::new(),
            max_bytes,
            max_entries,
            source_metadata,
        };
        capture.visit(&self.directory, Path::new(""))?;
        let mut entries = capture.entries.into_iter();
        verify_members(&self.directory, Path::new(""), &mut entries)?;
        if let Some((missing, _)) = entries.next() {
            return Err(changed(&missing));
        }
        if signature(&self.directory.dir_metadata()?)? != original {
            return Err(changed(Path::new(".")));
        }
        capture.archive.finish()?;
        Ok(())
    }
}

struct Capture<W: Write> {
    archive: tar::Builder<W>,
    bytes: u64,
    entries: Vec<(PathBuf, serde_json::Value)>,
    max_bytes: Option<u64>,
    max_entries: Option<usize>,
    source_metadata: bool,
}

impl<W: Write> Capture<W> {
    fn visit(&mut self, directory: &Dir, prefix: &Path) -> Result<()> {
        let names = storage::published_names(directory)?;
        for name in &names {
            self.archive.get_mut().flush()?;
            let path = prefix.join(name);
            let metadata = directory.symlink_metadata(name)?;
            let original = signature(&metadata)?;
            if self
                .max_entries
                .is_some_and(|limit| self.entries.len() >= limit)
            {
                return Err(io::Error::other("Directory capture exceeds max_entries").into());
            }
            let mut header = tar::Header::new_gnu();
            header.set_mode(mode(&metadata) & 0o7777);
            header.set_size(0);
            header.set_mtime(
                metadata
                    .modified()?
                    .into_std()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs(),
            );
            if self.source_metadata {
                let encoded = serde_json::to_string(&original)?;
                self.archive
                    .append_pax_extensions([("aros.source_signature", encoded.as_bytes())])?;
            }
            if metadata.file_type().is_symlink() {
                header.set_entry_type(tar::EntryType::Symlink);
                self.archive.append_link(
                    &mut header,
                    &path,
                    directory.read_link_contents(name)?,
                )?;
            } else if metadata.is_dir() {
                let child = directory.open_dir(name)?;
                if signature(&child.dir_metadata()?)? != original {
                    return Err(changed(&path));
                }
                header.set_entry_type(tar::EntryType::Directory);
                self.archive.append_data(&mut header, &path, io::empty())?;
                self.entries.push((path.clone(), original));
                self.visit(&child, &path)?;
                continue;
            } else if metadata.is_file() {
                self.bytes = self
                    .bytes
                    .checked_add(metadata.len())
                    .ok_or_else(|| io::Error::other("Directory capture is too large"))?;
                if self.max_bytes.is_some_and(|limit| self.bytes > limit) {
                    return Err(io::Error::other("Directory capture exceeds max_bytes").into());
                }
                let mut options = OpenOptions::new();
                options.read(true);
                #[cfg(unix)]
                {
                    use cap_std::fs::OpenOptionsExt;
                    options.custom_flags(libc::O_NONBLOCK);
                }
                let file = directory.open_with(name, &options)?;
                if signature(&file.metadata()?)? != original {
                    return Err(changed(&path));
                }
                header.set_size(metadata.len());
                header.set_entry_type(tar::EntryType::Regular);
                self.archive
                    .append_data(&mut header, &path, (&file).take(metadata.len()))?;
                if signature(&file.metadata()?)? != original {
                    return Err(changed(&path));
                }
            } else {
                return Err(ExecutionError::Unsupported(
                    "Directory capture requires files, directories or symbolic links",
                ));
            }
            self.entries.push((path, original));
        }
        Ok(())
    }
}

fn verify_members(
    directory: &Dir,
    prefix: &Path,
    entries: &mut impl Iterator<Item = (PathBuf, serde_json::Value)>,
) -> Result<()> {
    for name in storage::published_names(directory)? {
        let path = prefix.join(&name);
        let (expected_path, expected) = entries.next().ok_or_else(|| changed(&path))?;
        if path != expected_path {
            return Err(changed(&path));
        }
        let metadata = directory.symlink_metadata(&name)?;
        if signature(&metadata)? != expected {
            return Err(changed(&path));
        }
        if metadata.is_dir() {
            verify_members(&directory.open_dir(name)?, &path, entries)?;
        }
    }
    Ok(())
}

fn changed(path: &Path) -> ExecutionError {
    ExecutionError::FileOperationConflict(format!(
        "Collection changed during capture: {}",
        path.display()
    ))
}

fn signature(metadata: &Metadata) -> Result<serde_json::Value> {
    let modified = match metadata
        .modified()?
        .into_std()
        .duration_since(std::time::UNIX_EPOCH)
    {
        Ok(value) => value.as_nanos() as i128,
        Err(error) => -(error.duration().as_nanos() as i128),
    };
    #[cfg(unix)]
    let (device, inode) = {
        use cap_std::fs::MetadataExt;
        (metadata.dev(), metadata.ino())
    };
    #[cfg(not(unix))]
    let (device, inode) = (0u64, 0u64);
    Ok(serde_json::json!([
        device,
        inode,
        mode(metadata),
        metadata.len(),
        modified
    ]))
}

fn mode(metadata: &Metadata) -> u32 {
    #[cfg(unix)]
    {
        use cap_std::fs::MetadataExt;
        metadata.mode()
    }
    #[cfg(not(unix))]
    {
        let kind = if metadata.file_type().is_symlink() {
            0o120000
        } else if metadata.is_dir() {
            0o040000
        } else {
            0o100000
        };
        kind | if metadata.permissions().readonly() {
            0o444
        } else {
            0o666
        }
    }
}
