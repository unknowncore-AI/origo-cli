//! Private commands to the one detached PTY owner. Only queued commands may be
//! consumed. Persisting Pending before the write makes uncertain input explicit.
use crate::{
    process::open_lock, storage, terminal_log::OutputLog, ExecutionError, LocalExecutor, Result,
    TerminalAttachment, TerminalInputReceipt, TerminalInputRequest, TerminalOutputChunk,
    TerminalSize,
};
use aros_protocol::ExecutionStatus;
use fs2::FileExt;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

#[derive(Serialize, Deserialize)]
pub(crate) struct Meta {
    pub size: TerminalSize,
    pub input_cursor: u64,
    #[serde(default)]
    pub command_cursor: u64,
    #[serde(default)]
    pub accepting: bool,
}
#[derive(Serialize, Deserialize)]
struct Record {
    sha256: Option<String>,
    state: String,
    #[serde(default)]
    sequence: Option<u64>,
    result: Option<Value>,
    error: Option<String>,
}
#[derive(Serialize, Deserialize)]
struct Command {
    record: String,
    input: Option<TerminalInputRequest>,
    size: Option<TerminalSize>,
}

/// Observe a submitted command through its original terminal-owner receipt.
/// Dropping the waiter neither cancels the command nor repeats its input.
pub struct TerminalCommandWait<T>(CommandWait<T>);

enum CommandWait<T> {
    Complete(T),
    Pending {
        directory: PathBuf,
        path: PathBuf,
        deadline: Instant,
        remove: bool,
    },
}

impl<T: DeserializeOwned + Clone> TerminalCommandWait<T> {
    pub(crate) fn completed(result: T) -> Self {
        Self(CommandWait::Complete(result))
    }

    /// Read the receipt once without sleeping for the native input consumer.
    pub fn try_result(&mut self) -> Result<Option<T>> {
        let (directory, path, deadline, remove) = match &self.0 {
            CommandWait::Complete(result) => return Ok(Some(result.clone())),
            CommandWait::Pending {
                directory,
                path,
                deadline,
                remove,
            } => (directory, path, deadline, remove),
        };
        let record: Record = storage::read_json(path)?;
        if record.state == "complete" {
            if *remove {
                fs::remove_file(path)?;
            }
            if let Some(error) = record.error {
                return Err(std::io::Error::other(error).into());
            }
            let result: T = serde_json::from_value(
                record.result.ok_or_else(|| invalid("terminal command has no result"))?,
            )?;
            self.0 = CommandWait::Complete(result.clone());
            return Ok(Some(result));
        }
        if Instant::now() >= *deadline || !alive(directory)? {
            return Err(std::io::Error::other("terminal command has no confirmed acknowledgement; retain input_id, never resend as a new input").into());
        }
        Ok(None)
    }

    /// Synchronous callers retain the same bounded acknowledgement wait.
    pub fn wait(mut self) -> Result<T> {
        loop {
            if let Some(result) = self.try_result()? {
                return Ok(result);
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
}
pub(crate) fn initialize(dir: &Path, size: &TerminalSize) -> Result<()> {
    fs::create_dir_all(dir.join("terminal-commands"))?;
    fs::create_dir_all(dir.join("terminal-queue"))?;
    storage::write_json(
        &dir.join("terminal-meta.json"),
        &Meta {
            size: size.clone(),
            input_cursor: 0,
            command_cursor: 0,
            accepting: false,
        },
    )
}
pub(crate) fn alive(dir: &Path) -> Result<bool> {
    if !dir.join("supervisor-ready.json").exists() || !dir.join("terminal-owner.lock").exists() {
        return Ok(false);
    }
    let owner = open_lock(&dir.join("terminal-owner.lock"))?;
    match FileExt::try_lock_shared(&owner) {
        Ok(()) => Ok(false),
        Err(error) if crate::platform::lock_is_contended(&error) => Ok(true),
        Err(error) => Err(error.into()),
    }
}
pub(crate) fn accepting(dir: &Path, accepting: bool) -> Result<()> {
    let lock = open_lock(&dir.join("terminal.lock"))?;
    FileExt::lock_exclusive(&lock)?;
    let mut meta: Meta = storage::read_json(&dir.join("terminal-meta.json"))?;
    meta.accepting = accepting;
    storage::write_json(&dir.join("terminal-meta.json"), &meta)
}
pub(crate) fn submit<T>(
    dir: &Path,
    id: &str,
    input: Option<TerminalInputRequest>,
    size: Option<TerminalSize>,
) -> Result<TerminalCommandWait<T>> {
    let key = input
        .as_ref()
        .map(|r| format!("input-{}", r.input_id))
        .unwrap_or_else(|| format!("resize-{}", uuid::Uuid::new_v4().simple()));
    let digest = input.as_ref().map(|r| storage::sha256(&r.data));
    let path = dir.join("terminal-commands").join(format!("{key}.json"));
    {
        let lock = open_lock(&dir.join("terminal.lock"))?;
        FileExt::lock_exclusive(&lock)?;
        let existing = path.exists();
        let mut record = if existing {
            let stored: Record = storage::read_json(&path)?;
            if stored.sha256 != digest {
                return Err(invalid("input ID already has different content"));
            }
            stored
        } else {
            Record {
                sha256: digest,
                state: "queued".into(),
                sequence: None,
                result: None,
                error: None,
            }
        };
        if record.state == "queued" {
            let mut meta: Meta = storage::read_json(&dir.join("terminal-meta.json"))?;
            if !alive(dir)? || !meta.accepting || dir.join("cancel").exists() {
                return Err(ExecutionError::Unsupervised(id.into()));
            }
            let sequence = match record.sequence {
                Some(sequence) => sequence,
                None => {
                    // Older receipts had no sequence. Reuse their existing
                    // queue position when present, preserving accepted order.
                    let previous = if existing {
                        find_queued_sequence(dir, &format!("{key}.json"))?
                    } else {
                        None
                    };
                    if let Some(sequence) = previous {
                        sequence
                    } else {
                        meta.command_cursor = meta
                            .command_cursor
                            .checked_add(1)
                            .ok_or_else(|| invalid("terminal command cursor overflow"))?;
                        storage::write_json(&dir.join("terminal-meta.json"), &meta)?;
                        meta.command_cursor
                    }
                }
            };
            record.sequence = Some(sequence);
            storage::write_json(&path, &record)?;
            let queued = dir
                .join("terminal-queue")
                .join(format!("{sequence:020}.json"));
            // A caller can exit after saving the receipt but before publishing
            // the queue entry. Queued means no write began, so the identical
            // input ID/content can finish publication without replaying input.
            if !queued.exists() {
                storage::write_json(
                    &queued,
                    &Command {
                        record: format!("{key}.json"),
                        input,
                        size,
                    },
                )?;
            }
        }
    }
    Ok(TerminalCommandWait(CommandWait::Pending {
        directory: dir.to_owned(),
        path,
        deadline: Instant::now() + Duration::from_secs(5),
        remove: key.starts_with("resize-"),
    }))
}
fn find_queued_sequence(dir: &Path, record: &str) -> Result<Option<u64>> {
    for entry in fs::read_dir(dir.join("terminal-queue"))? {
        let path = entry?.path();
        if path
            .extension()
            .is_some_and(|extension| extension == "json")
        {
            let command: Command = storage::read_json(&path)?;
            if command.record == record {
                return path
                    .file_stem()
                    .and_then(|name| name.to_str())
                    .and_then(|name| name.parse().ok())
                    .map(Some)
                    .ok_or_else(|| invalid("invalid terminal command sequence"));
            }
        }
    }
    Ok(None)
}

/// Run only in the original owner. Raw input is removed before writing, and no
/// supervisor startup ever consumes a previous Pending command.
pub(crate) fn consume(
    dir: &Path,
    writer: &mut impl Write,
    closed: bool,
    mut resize: impl FnMut(&TerminalSize) -> Result<()>,
) -> Result<bool> {
    let mut paths = fs::read_dir(dir.join("terminal-queue"))?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<std::io::Result<Vec<_>>>()?;
    paths.retain(|path| path.extension().is_some_and(|s| s == "json"));
    paths.sort();
    let had_work = !paths.is_empty();
    for path in paths.into_iter().take(16) {
        let lock = open_lock(&dir.join("terminal.lock"))?;
        FileExt::lock_exclusive(&lock)?;
        let command: Command = storage::read_json(&path)?;
        let record_path = dir.join("terminal-commands").join(command.record);
        let mut record: Record = storage::read_json(&record_path)?;
        if record.state != "queued" {
            return Err(invalid("uncertain terminal command is never replayed"));
        }
        record.state = "pending".into();
        storage::write_json(&record_path, &record)?;
        fs::remove_file(&path)?;
        let meta: Meta = storage::read_json(&dir.join("terminal-meta.json"))?;
        let mut error = (closed || !meta.accepting || dir.join("cancel").exists())
            .then(|| "terminal input is closed".to_string());
        // A full native input buffer or slow daemon RPC must not hold the
        // command ledger lock. Callers can still observe Pending, enqueue or
        // cancel; the original owner remains the only writer.
        drop(lock);
        let value = if let Some(input) = command.input {
            let mut accepted = 0;
            while error.is_none() && accepted < input.data.len() {
                match writer.write(&input.data[accepted..]) {
                    Ok(0) => error = Some("terminal input is closed".into()),
                    Ok(n) => accepted += n,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => (),
                    Err(e) => error = Some(e.to_string()),
                }
            }
            let lock = open_lock(&dir.join("terminal.lock"))?;
            FileExt::lock_exclusive(&lock)?;
            let mut meta: Meta = storage::read_json(&dir.join("terminal-meta.json"))?;
            meta.input_cursor = meta
                .input_cursor
                .checked_add(accepted as u64)
                .ok_or_else(|| invalid("terminal input cursor overflow"))?;
            storage::write_json(&dir.join("terminal-meta.json"), &meta)?;
            json!(TerminalInputReceipt {
                input_id: input.input_id,
                accepted_bytes: accepted as u64,
                input_cursor: meta.input_cursor,
                error
            })
        } else {
            let size = command
                .size
                .ok_or_else(|| invalid("terminal command has no operation"))?;
            if error.is_none() {
                match resize(&size) {
                    Ok(()) => (),
                    Err(e) => error = Some(e.to_string()),
                }
            }
            let lock = open_lock(&dir.join("terminal.lock"))?;
            FileExt::lock_exclusive(&lock)?;
            let mut meta: Meta = storage::read_json(&dir.join("terminal-meta.json"))?;
            if error.is_none() {
                meta.size = size;
            }
            storage::write_json(&dir.join("terminal-meta.json"), &meta)?;
            record.error = error;
            json!(meta.size)
        };
        record.state = "complete".into();
        record.result = Some(value);
        storage::write_json(&record_path, &record)?;
    }
    Ok(had_work)
}

pub(crate) fn attach(
    executor: &LocalExecutor,
    dir: &Path,
    id: &str,
    cursor: u64,
    max: usize,
    size: TerminalSize,
) -> Result<TerminalAttachment> {
    let receipt = executor.required_receipt(id)?;
    let meta: Meta = if storage::published_file_exists(&dir.join("terminal-meta.json"))? {
        storage::read_json(&dir.join("terminal-meta.json"))?
    } else {
        Meta {
            size,
            input_cursor: 0,
            command_cursor: 0,
            accepting: false,
        }
    };
    let mut output = if storage::published_file_exists(&dir.join("terminal-output/index.json"))? {
        OutputLog::open(dir).read(cursor, max)?
    } else if cursor == 0 {
        TerminalOutputChunk::default()
    } else {
        return Err(invalid("terminal has no committed output at that cursor"));
    };
    output.eof = receipt.status.is_terminal() && output.next_cursor == output.end_cursor;
    let writable = receipt.status == ExecutionStatus::Running
        && meta.accepting
        && !dir.join("cancel").exists()
        && alive(dir)?;
    Ok(TerminalAttachment {
        receipt,
        size: meta.size,
        input_cursor: meta.input_cursor,
        output,
        writable,
    })
}

fn invalid(message: impl Into<String>) -> ExecutionError {
    std::io::Error::new(std::io::ErrorKind::InvalidInput, message.into()).into()
}
