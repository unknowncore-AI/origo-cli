use super::{config::Config, store, Result};
use aros_execution::{ExecutionError, Workspace};
use sha2::{Digest, Sha256};
use std::{
    io,
    path::{Path, PathBuf},
};

#[derive(Default)]
pub(super) struct Binding {
    directory: PathBuf,
    keys: Vec<String>,
}

impl Binding {
    pub fn for_paths(paths: &[&Path]) -> Result<Self> {
        let exe = std::env::current_exe()?;
        let Some(install) = exe
            .ancestors()
            .nth(2)
            .filter(|p| p.ends_with("share/origo-cli"))
        else {
            return Ok(Self::default());
        };
        let mut keys = Vec::new();
        for path in paths {
            let key = format!("{:x}", Sha256::digest(path.as_os_str().as_encoded_bytes()));
            if !keys.contains(&key) {
                keys.push(key);
            }
        }
        Ok(Self {
            directory: install.with_file_name(".origo-workspaces"),
            keys,
        })
    }

    pub fn open(&self, root: &Path) -> Result<()> {
        if self.keys.is_empty() {
            return Ok(());
        }
        let saved = store::read::<Config>(&root.join("service/config.json"))?;
        let missing = self.verify(root, saved.as_ref())?;
        if let Some(id) = saved.and_then(|c| c.workspace_identity) {
            match self.write(&id, &missing) {
                Err(ExecutionError::Io(e))
                    if matches!(
                        e.kind(),
                        io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem
                    ) =>
                {
                    eprintln!("Cannot remember this workspace in {}: {e}. Reconnect its storage before starting the service.", self.directory.display());
                }
                result => result?,
            }
        }
        Ok(())
    }

    pub fn verify(&self, root: &Path, config: Option<&Config>) -> Result<Vec<&str>> {
        let id = config.and_then(|c| c.workspace_identity.as_deref());
        let mut missing = Vec::new();
        for key in &self.keys {
            match store::read::<String>(&self.directory.join(key))? {
                Some(saved) if Some(saved.as_str()) != id => return Err(format!(
                    "The saved research data at {} is missing or belongs to another workspace. Reconnect the original storage or use a different --data-dir for new research.",
                    root.display()
                ).into()),
                Some(_) => (),
                None => missing.push(key.as_str()),
            }
        }
        Ok(missing)
    }

    pub fn remember(&self, config: &Config) -> Result<()> {
        if let Some(id) = config.workspace_identity.as_deref() {
            self.write(id, &self.verify(&config.data_dir, Some(config))?)?;
        }
        Ok(())
    }

    fn write(&self, id: &str, keys: &[&str]) -> std::result::Result<(), ExecutionError> {
        if keys.is_empty() {
            return Ok(());
        }
        let files = Workspace::open(&self.directory)?;
        let bytes = serde_json::to_vec(id)?;
        for key in keys {
            match files.write(key, &bytes, Some("")) {
                Ok(_) => (),
                Err(ExecutionError::VersionConflict { .. })
                    if aros_execution::read_published_file(&self.directory.join(key))? == bytes =>
                {
                    ()
                }
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
}
