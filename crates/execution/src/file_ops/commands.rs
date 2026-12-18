//! Optional durable command receipts belong to the executor's private state,
//! never a Run/Step store or a hidden directory in the research workspace.
use crate::{storage, ExecutionError, LocalExecutor, Result, Workspace};
use aros_protocol::{FileDeleteRequest, FileMoveRequest, FileOperationReceipt, FileWriteReceipt};
use fs2::FileExt;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs::{self, OpenOptions};

#[derive(Serialize, Deserialize)]
struct Record {
    request: Value,
    #[serde(default)]
    receipt: Option<Value>,
    #[serde(default)]
    error: Option<String>,
}

pub struct FileCommandOutcome {
    pub request: Value,
    pub result: std::result::Result<Value, String>,
}

impl LocalExecutor {
    pub fn write_file_in_workspace(
        &self, workspace: &Workspace, command_id: &str, path: &str,
        content: &[u8], expected_sha256: Option<&str>,
    ) -> Result<FileWriteReceipt> {
        let mut payload = json!({"write":{"path":path,"content_sha256":storage::sha256(content),
            "expected_sha256":expected_sha256}});
        if let Some(scope) = self.workspace_scope(workspace)? {
            payload["workspace_scope"] = json!(scope);
        }
        self.file_command(Some(command_id), payload, || workspace.write(path, content, expected_sha256))
    }

    pub fn edit_file_in_workspace(
        &self, workspace: &Workspace, command_id: &str, path: &str,
        old: &str, new: &str, expected_sha256: Option<&str>,
    ) -> Result<FileWriteReceipt> {
        let mut payload = json!({"edit":{"path":path,"old":old,"new":new,
            "expected_sha256":expected_sha256}});
        if let Some(scope) = self.workspace_scope(workspace)? {
            payload["workspace_scope"] = json!(scope);
        }
        self.file_command(Some(command_id), payload, || workspace.edit(path, old, new, expected_sha256))
    }

    /// A saved success or failure can be delivered again without repeating the
    /// filesystem mutation. An intent without either outcome remains unknown.
    pub fn file_command_has_result(&self, command_id: &str) -> Result<bool> {
        Ok(self.file_command_record(command_id)?.is_some_and(|record|
            record.receipt.is_some() || record.error.is_some()))
    }

    pub fn file_command_outcome(&self, command_id: &str) -> Result<Option<FileCommandOutcome>> {
        let Some(record) = self.file_command_record(command_id)? else {
            return Ok(None);
        };
        let result = match (record.receipt, record.error) {
            (Some(receipt), _) => Ok(receipt),
            (_, Some(error)) => Err(error),
            _ => return Ok(None),
        };
        Ok(Some(FileCommandOutcome { request: record.request, result }))
    }

    pub fn file_command_pending(&self, command_id: &str) -> Result<bool> {
        Ok(self.file_command_record(command_id)?.is_some_and(|record|
            record.receipt.is_none() && record.error.is_none()))
    }

    fn file_command_record(&self, command_id: &str) -> Result<Option<Record>> {
        let key = storage::sha256(command_id.as_bytes());
        let path = self.state_root.join("file-operations").join(format!("{key}.json"));
        match storage::read_json(&path) {
            Ok(record) => Ok(Some(record)),
            Err(ExecutionError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub fn move_file(&self, request: &FileMoveRequest) -> Result<FileOperationReceipt> {
        self.move_file_in_workspace(self.workspace(), request)
    }

    pub fn move_file_in_workspace(
        &self,
        workspace: &Workspace,
        request: &FileMoveRequest,
    ) -> Result<FileOperationReceipt> {
        let mut payload = json!({"move":request});
        if let Some(scope) = self.workspace_scope(workspace)? {
            payload["workspace_scope"] = json!(scope);
        }
        self.file_command(request.command_id.as_deref(), payload, || {
            workspace.move_entry(request)
        })
    }

    pub fn delete_file(&self, request: &FileDeleteRequest) -> Result<FileOperationReceipt> {
        self.delete_file_in_workspace(self.workspace(), request)
    }

    pub fn delete_file_in_workspace(
        &self,
        workspace: &Workspace,
        request: &FileDeleteRequest,
    ) -> Result<FileOperationReceipt> {
        let mut payload = json!({"delete":request});
        if let Some(scope) = self.workspace_scope(workspace)? {
            payload["workspace_scope"] = json!(scope);
        }
        self.file_command(request.command_id.as_deref(), payload, || {
            workspace.delete_entry(request)
        })
    }

    pub(crate) fn file_command<T: Serialize + DeserializeOwned>(
        &self,
        command: Option<&str>,
        request: Value,
        work: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        let Some(command) = command else {
            return work();
        };
        if command.trim().is_empty() || command.chars().count() > 128 {
            return Err(super::invalid("command_id must contain 1-128 characters"));
        }
        let directory = self.state_root.join("file-operations");
        fs::create_dir_all(&directory)?;
        let key = storage::sha256(command.as_bytes());
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(directory.join(format!("{key}.lock")))?;
        lock.lock_exclusive()?;
        let path = directory.join(format!("{key}.json"));
        if path.exists() {
            let previous: Record = storage::read_json(&path)?;
            if previous.request != request {
                return Err(ExecutionError::FileOperationConflict(
                    "command_id was already used for a different file operation".into(),
                ));
            }
            if let Some(receipt) = previous.receipt {
                return Ok(serde_json::from_value(receipt)?);
            }
            if let Some(error) = previous.error {
                return Err(ExecutionError::FileOperationConflict(format!(
                    "this command previously failed and was not repeated: {error}"
                )));
            }
            // The OS mutation and receipt publication cannot be one transaction.
            // A lost supervisor leaves evidence, never permission to repeat it.
            return Err(ExecutionError::FileOperationConflict("this command was interrupted and its outcome is unknown; inspect the source and destination before issuing a new command".into()));
        }
        let mut record = Record {
            request,
            receipt: None,
            error: None,
        };
        storage::write_json(&path, &record)?;
        let result = work();
        match &result {
            Ok(receipt) => record.receipt = Some(serde_json::to_value(receipt)?),
            Err(error) => record.error = Some(error.to_string()),
        }
        storage::write_json(&path, &record)?;
        result
    }
}
