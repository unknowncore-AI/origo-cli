use crate::{platform, process::open_lock, storage, ExecutionError, Result};
use aros_protocol::ExecutionReceipt;
use fs2::FileExt;
use std::{
    fs::{self, File},
    io,
    path::Path,
};

pub struct OfflineExecutionLease {
    _dispatch: Option<File>,
}

pub fn lease_offline_execution_state(state: &Path) -> Result<OfflineExecutionLease> {
    if !state.exists() {
        return Ok(OfflineExecutionLease { _dispatch: None });
    }
    let dispatch = locked(&state.join("dispatch.lock"))?;
    let lease = OfflineExecutionLease {
        _dispatch: Some(dispatch),
    };
    lease.check_state(state)?;
    Ok(lease)
}

impl OfflineExecutionLease {
    pub fn check_state(&self, state: &Path) -> Result<()> {
        let directory = state.join("executions");
        if directory.exists() {
            for entry in fs::read_dir(directory)? {
                let entry = entry?;
                if !entry.file_type()?.is_dir() {
                    continue;
                }
                let path = entry.path();
                let mut owners = Vec::new();
                for name in ["launch.lock", "owner.lock", "terminal-owner.lock"] {
                    let lock = path.join(name);
                    if lock.exists() {
                        owners.push(locked(&lock)?);
                    }
                }
                if path.join("request.json").exists() {
                    let receipt: ExecutionReceipt = storage::read_json(&path.join("receipt.json"))?;
                    if !receipt.status.is_terminal() {
                        return Err(busy(format!(
                        "Execution {} is {:?}; finish or reconcile it before changing offline execution configuration",
                        receipt.execution_id, receipt.status
                    )));
                    }
                }
            }
        }
        Ok(())
    }
}

fn locked(path: &Path) -> Result<File> {
    let file = open_lock(path)?;
    FileExt::try_lock_exclusive(&file).map_err(|error| {
        if platform::lock_is_contended(&error) {
            busy(format!(
                "An execution owner is active at {}",
                path.display()
            ))
        } else {
            error.into()
        }
    })?;
    Ok(file)
}

fn busy(message: String) -> ExecutionError {
    io::Error::new(io::ErrorKind::WouldBlock, message).into()
}
