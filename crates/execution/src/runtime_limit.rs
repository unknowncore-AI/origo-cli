//! Increasing an existing supervised deadline is separate from immutable dispatch
//! intent. The supervisor and extender serialize the deadline decision.
use crate::{process::open_lock, storage, BackendConfig, ExecutionError, LocalExecutor, Result};
use aros_protocol::{ExecutionExtension, ExecutionReceipt, ExecutionRequest, ExecutionStatus};
use fs2::FileExt;
use std::{path::Path, time::Duration};
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

impl LocalExecutor {
    pub fn extend(&self, execution_id: &str, timeout_ms: u64) -> Result<ExecutionExtension> {
        if timeout_ms == 0 {
            return Err(invalid("timeout_ms must be a positive new total runtime"));
        }
        let directory = self.execution_dir(execution_id)?;
        self.required_receipt(execution_id)?;
        if !matches!(
            self.stored_backend(&directory)?,
            BackendConfig::Local { .. } | BackendConfig::Container { .. }
        ) || !matches!(
            self.execution_io(&directory)?,
            crate::process::ExecutionIo::Background
        ) {
            return Err(ExecutionError::Unsupported(
                "runtime extension requires a supervised local or container background job",
            ));
        }
        let lock = open_lock(&directory.join("runtime.lock"))?;
        FileExt::lock_exclusive(&lock)?;
        let receipt: ExecutionReceipt = storage::read_json(&directory.join("receipt.json"))?;
        if !matches!(
            receipt.status,
            ExecutionStatus::Queued | ExecutionStatus::Running | ExecutionStatus::Paused
        ) || directory.join("cancel").exists()
            || directory.join("deadline-expired").exists()
        {
            return Err(invalid(
                "extend cannot restart a stopped, unknown or cancelling execution",
            ));
        }
        let request: ExecutionRequest = storage::read_json(&directory.join("request.json"))?;
        let initial = request
            .timeout_ms
            .ok_or_else(|| invalid("this execution already has no runtime deadline"))?;
        let previous = read_limit(&directory, Some(Duration::from_millis(initial)))?
            .unwrap()
            .as_millis() as u64;
        if let Some(start) = &receipt.started_at {
            if running_elapsed(&directory, start)?.as_millis() >= previous as u128 {
                return Err(invalid(
                    "the existing runtime limit has elapsed; extend cannot revive it",
                ));
            }
        }
        let extension = ExecutionExtension {
            execution_id: execution_id.into(),
            timeout_ms: timeout_ms.max(previous),
            initial_timeout_ms: initial,
        };
        if extension.timeout_ms > previous {
            storage::write_json(&directory.join("runtime-limit.json"), &extension)?;
        }
        Ok(extension)
    }
}

fn invalid(message: &str) -> ExecutionError {
    std::io::Error::new(std::io::ErrorKind::InvalidInput, message).into()
}

pub(crate) fn running_elapsed(directory: &Path, started_at: &str) -> Result<Duration> {
    let start = OffsetDateTime::parse(started_at, &Rfc3339)
        .map_err(|_| invalid("invalid retained start time"))?;
    let milliseconds = (OffsetDateTime::now_utc() - start)
        .whole_milliseconds()
        .clamp(0, u64::MAX as i128) as u64;
    Ok(Duration::from_millis(milliseconds)
        .saturating_sub(crate::job_control::suspended_duration(directory)?))
}

pub(crate) fn read_limit(directory: &Path, original: Option<Duration>) -> Result<Option<Duration>> {
    match storage::read_json::<ExecutionExtension>(&directory.join("runtime-limit.json")) {
        Ok(limit) => Ok(Some(Duration::from_millis(limit.timeout_ms))),
        Err(ExecutionError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => Ok(original),
        Err(error) => Err(error),
    }
}

pub(crate) fn expired(
    directory: &Path,
    elapsed: Duration,
    timeout: &mut Option<Duration>,
) -> Result<bool> {
    if !timeout.is_some_and(|limit| elapsed >= limit) {
        return Ok(false);
    }
    let lock = open_lock(&directory.join("runtime.lock"))?;
    FileExt::lock_exclusive(&lock)?;
    *timeout = read_limit(directory, *timeout)?;
    if timeout.is_some_and(|limit| elapsed >= limit) {
        storage::atomic_write(
            &directory.join("deadline-expired"),
            b"runtime limit elapsed",
        )?;
        Ok(true)
    } else {
        Ok(false)
    }
}
