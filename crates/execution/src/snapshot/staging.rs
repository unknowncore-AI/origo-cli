use crate::{storage::FileTarget, Result};
use cap_std::fs::Dir;
use std::{
    ffi::OsStr,
    sync::atomic::{AtomicU64, Ordering},
};

static NEXT_STAGING: AtomicU64 = AtomicU64::new(0);

pub(super) struct RestoreStage {
    target: FileTarget,
    directory: Option<Dir>,
    published: bool,
}

impl RestoreStage {
    pub fn new(destination: &FileTarget) -> Result<Self> {
        loop {
            let sequence = NEXT_STAGING.fetch_add(1, Ordering::Relaxed);
            let name = format!(".aros-restore-{}-{sequence}", std::process::id());
            let target = destination.sibling(OsStr::new(&name));
            match target.directory.create_dir(&target.name) {
                Ok(()) => {
                    let mut stage = Self {
                        target,
                        directory: None,
                        published: false,
                    };
                    stage.directory = Some(stage.target.directory.open_dir(&stage.target.name)?);
                    return Ok(stage);
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error.into()),
            }
        }
    }

    pub fn directory(&self) -> &Dir {
        self.directory
            .as_ref()
            .expect("unpublished restore directory")
    }

    pub fn identity(&self) -> Result<String> {
        crate::storage::directory_identity(self.directory())
    }

    pub fn publish(mut self, destination: &FileTarget) -> Result<()> {
        if self.identity()? != self.target.identity()? {
            return Err(super::invalid("restore staging changed before publication"));
        }
        drop(self.directory.take());
        crate::file_ops::rename_exclusive_at(&self.target, destination)?;
        self.published = true;
        Ok(())
    }
}

impl Drop for RestoreStage {
    fn drop(&mut self) {
        drop(self.directory.take());
        if !self.published {
            let _ = self.target.directory.remove_dir_all(&self.target.name);
        }
    }
}
