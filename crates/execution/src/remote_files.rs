use crate::{
    backends::{invalid, ssh},
    BackendConfig, DirectoryEntry, DirectoryPage, ExecutionError, FileChunk, FileWriteReceipt,
    LocalExecutor, Result,
};
use aros_protocol::ExecutionRequest;
use serde_json::json;
use std::io::Read;

pub struct RemoteWorkspace {
    backend: BackendConfig,
}

impl LocalExecutor {
    pub fn download_file_in_workspace(
        &self,
        workspace: &crate::Workspace,
        remote: &RemoteWorkspace,
        command_id: &str,
        path: &str,
        local_path: &str,
        expected_sha256: Option<&str>,
    ) -> Result<FileWriteReceipt> {
        self.download_file_in_workspace_with_control(
            workspace, remote, command_id, path, local_path, expected_sha256, || Ok(()),
        )
    }

    pub fn download_file_in_workspace_with_control(
        &self,
        workspace: &crate::Workspace,
        remote: &RemoteWorkspace,
        command_id: &str,
        path: &str,
        local_path: &str,
        expected_sha256: Option<&str>,
        check: impl FnMut() -> Result<()>,
    ) -> Result<FileWriteReceipt> {
        let mut payload = json!({"download":{
            "backend_id":remote.backend.id(), "path":path, "local_path":local_path,
            "expected_sha256":expected_sha256
        }});
        if let Some(scope) = self.workspace_scope(workspace)? {
            payload["workspace_scope"] = json!(scope);
        }
        self.file_command(Some(command_id), payload, || {
            remote.download_with_control(path, workspace, local_path, expected_sha256, check)
        })
    }

    pub fn compute_workspace(
        &self,
        target_id: &str,
        execution_id: Option<&str>,
    ) -> Result<RemoteWorkspace> {
        let backend = match execution_id {
            Some(id) => self.execution_backend(id)?,
            None => self.selected_backend(&ExecutionRequest {
                backend_id: Some(target_id.into()),
                ..Default::default()
            })?,
        };
        if backend.id() != target_id || !matches!(backend, BackendConfig::Ssh { .. }) {
            return Err(invalid(
                "remote files require the selected SSH compute target",
            ));
        }
        Ok(RemoteWorkspace { backend })
    }
}

impl RemoteWorkspace {
    pub fn upload(
        &self,
        upload_id: &str,
        path: &str,
        source: impl Read,
        expected_sha256: Option<&str>,
    ) -> Result<FileWriteReceipt> {
        self.upload_with_control(upload_id, path, source, expected_sha256, || Ok(()))
    }

    pub fn upload_with_control(
        &self,
        upload_id: &str,
        path: &str,
        mut source: impl Read,
        expected_sha256: Option<&str>,
        mut check: impl FnMut() -> Result<()>,
    ) -> Result<FileWriteReceipt> {
        let begun = ssh::file_operation(
            &self.backend,
            json!({
                "op":"file_upload_begin","upload_id":upload_id,"path":path,"expected_sha256":expected_sha256
            }),
        )?;
        if let Some(receipt) = begun.get("receipt").filter(|value| !value.is_null()) {
            return Ok(serde_json::from_value(receipt.clone())?);
        }
        let mut checkpoint = || match check() {
            Ok(()) => Ok(()),
            Err(error) => {
                if let Err(cleanup) = ssh::file_operation(
                    &self.backend,
                    json!({"op":"file_upload_abort", "upload_id":upload_id}),
                ) {
                    let kind = match &error {
                        ExecutionError::Io(error) => error.kind(),
                        _ => std::io::ErrorKind::Other,
                    };
                    return Err(std::io::Error::new(kind,
                        format!("{error}; upload staging cleanup failed: {cleanup}")
                    ).into());
                }
                Err(error)
            }
        };
        let mut offset = 0u64;
        let mut buffer = vec![0; 1024 * 1024];
        loop {
            checkpoint()?;
            let count = match source.read(&mut buffer) {
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                result => result?,
            };
            if count == 0 {
                break;
            }
            checkpoint()?;
            ssh::file_operation(
                &self.backend,
                json!({
                    "op":"file_upload_chunk","upload_id":upload_id,"offset":offset,"data":&buffer[..count]
                }),
            )?;
            offset += count as u64;
        }
        checkpoint()?;
        let value = ssh::file_operation(
            &self.backend,
            json!({
                "op":"file_upload_finish","upload_id":upload_id,"size_bytes":offset
            }),
        )?;
        write_receipt(path, expected_sha256, value)
    }

    pub fn download(
        &self,
        path: &str,
        workspace: &crate::Workspace,
        local_path: &str,
        expected_sha256: Option<&str>,
    ) -> Result<FileWriteReceipt> {
        self.download_with_control(path, workspace, local_path, expected_sha256, || Ok(()))
    }

    pub fn download_with_control(
        &self,
        path: &str,
        workspace: &crate::Workspace,
        local_path: &str,
        expected_sha256: Option<&str>,
        mut check: impl FnMut() -> Result<()>,
    ) -> Result<FileWriteReceipt> {
        check()?;
        let mut upload = workspace.begin_upload(local_path, expected_sha256)?;
        let mut offset = 0;
        let mut total = None;
        loop {
            check()?;
            let chunk = self.read(path, offset, 1024 * 1024)?;
            check()?;
            if total.is_some_and(|size| size != chunk.total_bytes) {
                return Err(invalid("remote file size changed during download"));
            }
            total = Some(chunk.total_bytes);
            upload.write_chunk(&chunk.data)?;
            if !chunk.truncated {
                check()?;
                return upload.finish();
            }
            if chunk.next_offset <= offset {
                return Err(invalid("remote file read made no progress"));
            }
            offset = chunk.next_offset;
        }
    }

    pub fn stat(&self, path: &str) -> Result<DirectoryEntry> {
        Ok(serde_json::from_value(ssh::file_operation(
            &self.backend,
            json!({"op":"file_stat","path":path}),
        )?)?)
    }

    pub fn list(&self, path: &str, limit: usize, cursor: Option<&str>) -> Result<DirectoryPage> {
        if limit == 0 || limit > 1000 {
            return Err(invalid("remote directory page size must be 1-1000"));
        }
        Ok(serde_json::from_value(ssh::file_operation(
            &self.backend,
            json!({
                "op":"file_list","path":path,"max_entries":limit,"cursor":cursor
            }),
        )?)?)
    }

    pub fn read(&self, path: &str, offset: u64, max_bytes: usize) -> Result<FileChunk> {
        if max_bytes == 0 || max_bytes > 1024 * 1024 {
            return Err(invalid("remote file chunks must be 1-1048576 bytes"));
        }
        Ok(serde_json::from_value(ssh::file_operation(
            &self.backend,
            json!({
                "op":"file_read","path":path,"offset":offset,"max_bytes":max_bytes
            }),
        )?)?)
    }

    pub fn write(
        &self,
        path: &str,
        data: &[u8],
        expected_sha256: Option<&str>,
    ) -> Result<FileWriteReceipt> {
        if data.len() > 1024 * 1024 {
            return Err(invalid("remote file write accepts at most one MiB"));
        }
        let value = ssh::file_operation(
            &self.backend,
            json!({
                "op":"file_write","path":path,"data":data,"expected_sha256":expected_sha256
            }),
        )?;
        write_receipt(path, expected_sha256, value)
    }
}

fn write_receipt(
    path: &str,
    expected_sha256: Option<&str>,
    value: serde_json::Value,
) -> Result<FileWriteReceipt> {
    if let Some(actual) = value.get("conflict") {
        return Err(ExecutionError::VersionConflict {
            path: path.into(),
            expected: expected_sha256.unwrap_or_default().into(),
            actual: actual.as_str().map(str::to_owned),
        });
    }
    Ok(serde_json::from_value(value)?)
}

#[cfg(all(test, unix))]
mod tests {
    #[test]
    fn upload_abort_preserves_pending_publication_and_recoverable_receipt() {
        let backend = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/backends");
        let output = std::process::Command::new("python3")
            .arg("-c")
            .arg(include_str!("../tests/support/ssh_upload_abort.py"))
            .arg(&backend)
            .arg(backend.join("ssh_upload.py"))
            .output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    }
}
