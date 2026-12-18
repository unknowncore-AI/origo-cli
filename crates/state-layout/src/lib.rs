use serde::{Deserialize, Serialize};
use std::{
    fs, io,
    path::{Path, PathBuf},
};

type Result<T> = std::result::Result<T, String>;

pub const RELOCATION_FILE: &str = ".control-state-relocation.json";
pub const CONTROL_DIRECTORIES: [&str; 4] = ["host", "research", "client", "service"];

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct StateRelocation {
    pub source: PathBuf,
    pub destination: PathBuf,
    pub workspace: PathBuf,
    pub instance_id: String,
    pub complete: bool,
}

impl StateRelocation {
    pub fn same_owner(&self, other: &Self) -> bool {
        self.source == other.source
            && self.destination == other.destination
            && self.workspace == other.workspace
            && self.instance_id == other.instance_id
    }

    pub fn validate(&self) -> Result<()> {
        if !self.source.is_absolute()
            || !self.destination.is_absolute()
            || !self.workspace.is_absolute()
            || self.instance_id.is_empty()
            || self.destination.starts_with(&self.source)
            || self.source.starts_with(&self.destination)
            || self.destination.starts_with(&self.workspace)
            || self.workspace.starts_with(&self.destination)
        {
            return Err("Control state relocation has overlapping or invalid directories".into());
        }
        Ok(())
    }
}

pub fn read_relocation(root: &Path) -> Result<Option<StateRelocation>> {
    match fs::read(root.join(RELOCATION_FILE)) {
        Ok(bytes) => {
            let record: StateRelocation =
                serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
            record.validate()?;
            if root != record.source && root != record.destination {
                return Err("Control state relocation belongs to another directory".into());
            }
            Ok(Some(record))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

pub fn resolve_state_directory(root: &Path) -> Result<PathBuf> {
    let actual = if root.exists() {
        fs::canonicalize(root).map_err(|error| error.to_string())?
    } else {
        root.to_owned()
    };
    let Some(record) = read_relocation(&actual)? else {
        return Ok(root.to_owned());
    };
    let target = read_relocation(&record.destination)?
        .filter(|target| record.same_owner(target))
        .ok_or("Control state relocation is incomplete; repeat the original service relocate-state command")?;
    if !target.complete {
        return Err(format!(
            "Control state relocation is incomplete; run aros --data-dir \"{}\" service relocate-state --destination \"{}\"",
            record.source.display(), record.destination.display()
        ));
    }
    let source =
        fs::canonicalize(record.source.join("service")).map_err(|error| error.to_string())?;
    let destination =
        fs::canonicalize(record.destination.join("service")).map_err(|error| error.to_string())?;
    if source != destination {
        return Err("The old service directory no longer points to its relocated owner".into());
    }
    Ok(record.destination)
}

pub fn ensure_control_state_available(directory: &Path) -> Result<()> {
    let mut existing = directory;
    let mut missing = Vec::new();
    let mut actual = loop {
        match fs::canonicalize(existing) {
            Ok(path) => break path,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                missing.push(existing.file_name().ok_or("Invalid control-state path")?);
                existing = existing.parent().filter(|parent| !parent.as_os_str().is_empty())
                    .unwrap_or_else(|| Path::new("."));
            }
            Err(error) => return Err(error.to_string()),
        }
    };
    for part in missing.into_iter().rev() {
        actual.push(part);
    }
    for root in actual.ancestors() {
        if read_relocation(root)?.is_some() {
            let destination = resolve_state_directory(root)?;
            if !actual.starts_with(&destination) {
                return Err(format!("Control state moved; use {}", destination.display()));
            }
            break;
        }
    }
    Ok(())
}
