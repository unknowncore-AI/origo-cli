use super::Workspace;
use crate::{storage::FileTarget, ExecutionError, Result};
use aros_protocol::{ArchiveExtractResult, DirectoryEntry, EntryKind};
use std::{collections::HashSet, fs::File, io::{self, Read}};

struct ArchiveStaging {
    target: FileTarget,
    directory: Option<cap_std::fs::Dir>,
}

impl ArchiveStaging {
    fn new(workspace: &Workspace) -> Result<Self> {
        let path = workspace.root.join(format!(".aros-extract-{}", uuid::Uuid::new_v4()));
        let target = workspace.write_target(&path)?;
        target.directory.create_dir(&target.name)?;
        let mut staging = Self { target, directory: None };
        staging.directory = Some(staging.target.directory.open_dir(&staging.target.name)?);
        Ok(staging)
    }

    fn create(&self, index: usize) -> Result<File> {
        Ok(self.directory.as_ref().expect("archive staging is open").create(index.to_string())?.into_std())
    }

    fn read(&self, index: usize) -> Result<File> {
        Ok(self.directory.as_ref().expect("archive staging is open").open(index.to_string())?.into_std())
    }
}

impl Drop for ArchiveStaging {
    fn drop(&mut self) {
        drop(self.directory.take());
        let _ = self.target.directory.remove_dir_all(&self.target.name);
    }
}

fn invalid(message: impl Into<String>) -> ExecutionError {
    io::Error::new(io::ErrorKind::InvalidInput, message.into()).into()
}

fn member_path(name: &str) -> Result<Option<String>> {
    let name = name.replace('\\', "/");
    let name = name.trim_start_matches("./");
    if name.starts_with('/') || name.contains('\0') || name.split('/').any(|part| part == ".." || part.contains(':')) {
        return Err(invalid(format!("Archive contains an invalid file path: {name}")));
    }
    let parts: Vec<_> = name.split('/').filter(|part| !part.is_empty() && *part != ".").collect();
    if parts.is_empty() || parts.iter().any(|part| *part == "__MACOSX" || *part == ".DS_Store") {
        return Ok(None);
    }
    Ok(Some(parts.join("/")))
}

fn equal_files(mut left: File, mut right: File) -> io::Result<bool> {
    if left.metadata()?.len() != right.metadata()?.len() { return Ok(false); }
    let mut a = [0; 65536];
    let mut b = [0; 65536];
    loop {
        let count = left.read(&mut a)?;
        if count == 0 { return Ok(true); }
        right.read_exact(&mut b[..count])?;
        if a[..count] != b[..count] { return Ok(false); }
    }
}

impl Workspace {
    /// Stage complete members before publication. Files remain under the selected
    /// workspace and existing research is never overwritten by an archive.
    pub fn extract_archive(&self, path: &str, directory: &str) -> Result<ArchiveExtractResult> {
        let input = self.open_read(path)?;
        self.ensure_directory(directory)?;
        let target = self.scope_directory(directory)?;
        let temporary = ArchiveStaging::new(&target)?;
        let mut members = Vec::new();
        let mut save = |name: &str, source: &mut dyn Read| -> Result<()> {
            let Some(name) = member_path(name)? else { return Ok(()); };
            io::copy(source, &mut temporary.create(members.len())?)?;
            members.push(name);
            Ok(())
        };
        let lower = path.to_ascii_lowercase();
        if lower.ends_with(".zip") {
            let mut archive = zip::ZipArchive::new(input).map_err(|e| invalid(e.to_string()))?;
            for index in 0..archive.len() {
                let mut member = archive.by_index(index).map_err(|e| invalid(e.to_string()))?;
                if member.is_dir() { continue; }
                if member.unix_mode().is_some_and(|mode| mode & 0o170000 == 0o120000) {
                    return Err(invalid("Archive symbolic links are not research material files"));
                }
                let name = member.name().map_err(|e| invalid(e.to_string()))?.into_owned();
                save(&name, &mut member)?;
            }
        } else if lower.ends_with(".tar") || lower.ends_with(".tar.gz") || lower.ends_with(".tgz") {
            let stream: Box<dyn Read> = if lower.ends_with(".tar") { Box::new(input) }
                else { Box::new(flate2::read::GzDecoder::new(input)) };
            let mut archive = tar::Archive::new(stream);
            for member in archive.entries()? {
                let mut member = member?;
                if member.header().entry_type().is_dir() { continue; }
                if !member.header().entry_type().is_file() {
                    return Err(invalid("Archive entries must be files or directories"));
                }
                let name = member.path()?.to_string_lossy().into_owned();
                save(&name, &mut member)?;
            }
        } else {
            return Err(invalid("Choose a ZIP, TAR or TAR.GZ archive"));
        }
        let enclosing = members.first().and_then(|name| name.split_once('/'))
            .map(|(first, _)| format!("{first}/"))
            .filter(|prefix| members.iter().all(|name| name.starts_with(prefix)));
        let mut names = HashSet::new();
        let mut prepared = Vec::new();
        for (index, name) in members.into_iter().enumerate() {
            let relative = enclosing.as_ref().and_then(|prefix| name.strip_prefix(prefix)).unwrap_or(&name).to_owned();
            if !names.insert(relative.clone()) { return Err(invalid(format!("Archive repeats a file: {relative}"))); }
            let exists = match target.open_read(&relative) {
                Ok(existing) => {
                    if !equal_files(existing, temporary.read(index)?)? {
                        return Err(io::Error::new(io::ErrorKind::AlreadyExists,
                            format!("A different file already exists: {relative}")).into());
                    }
                    true
                }
                Err(ExecutionError::Io(e)) if e.kind() == io::ErrorKind::NotFound => false,
                Err(error) => return Err(error),
            };
            prepared.push((relative, index, exists));
        }
        let mut files = Vec::new();
        for (relative, index, exists) in prepared {
            let staged = temporary.read(index)?;
            let size_bytes = staged.metadata()?.len();
            if !exists { target.write_stream(&relative, staged, Some(""))?; }
            files.push(DirectoryEntry {
                path: if directory == "." { relative } else { format!("{}/{relative}", directory.trim_end_matches('/')) },
                kind: EntryKind::File,
                size_bytes,
            });
        }
        files.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(ArchiveExtractResult { path: path.into(), directory: directory.into(), files })
    }
}
