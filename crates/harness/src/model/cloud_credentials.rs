//! Bearer credential helper execution. Tokens remain in memory and sensitive
//! HTTP headers, never in execution receipts, Run request bodies or error text.
use crate::{HarnessError, Result};
use aros_protocol::ModelConfig;
use std::{path::Path, process::Stdio, time::Duration};
use tokio::{io::AsyncReadExt, process::Command};

const MAX_TOKEN_BYTES: u64 = 16 * 1024;
fn error(message: &str) -> HarnessError {
    HarnessError::Configuration(message.into())
}

fn argv(model: &ModelConfig) -> Result<Option<Vec<String>>> {
    model
        .provider_options
        .get("token_command")
        .map(|value| {
            let values = value
                .as_array()
                .filter(|a| !a.is_empty() && a.len() <= 64)
                .ok_or_else(|| {
                    error("token_command must be a nonempty argv array (at most 64 items)")
                })?;
            let values = values
                .iter()
                .map(|v| {
                    v.as_str()
                        .filter(|s| !s.contains('\0'))
                        .map(str::to_owned)
                        .ok_or_else(|| error("token_command argv must contain strings without NUL"))
                })
                .collect::<Result<Vec<_>>>()?;
            if values[0].trim().is_empty()
                || values.iter().map(String::len).sum::<usize>() > 32 * 1024
            {
                return Err(error(
                    "token_command requires a program and at most 32KiB of argv",
                ));
            }
            Ok(values)
        })
        .transpose()
}
fn timeout(model: &ModelConfig) -> Result<Duration> {
    let ms = match model.provider_options.get("token_command_timeout_ms") {
        Some(value) => value
            .as_u64()
            .filter(|n| (1..=60_000).contains(n))
            .ok_or_else(|| error("token_command_timeout_ms must be 1..60000"))?,
        None => 30_000,
    };
    Ok(Duration::from_millis(ms))
}
pub(super) fn validate(model: &ModelConfig) -> Result<()> {
    argv(model)?;
    timeout(model)?;
    Ok(())
}
#[cfg(test)]
pub(super) async fn fetch(model: &ModelConfig) -> Result<String> {
    fetch_with_process(
        model,
        &aros_mcp::personal_process_preparer(),
        &std::env::current_dir()?,
        &aros_mcp::ConnectionPolicy::default(),
    )
    .await
}

pub(super) async fn fetch_with_process(
    model: &ModelConfig,
    prepare: &aros_mcp::ProcessPreparer,
    cwd: &Path,
    policy: &aros_mcp::ConnectionPolicy,
) -> Result<String> {
    let argv = argv(model)?.ok_or_else(|| error("token_command is not configured"))?;
    let prepared = prepare(&argv, cwd, &policy.helper_environment()).map_err(|_| {
        error("Bearer token command is unavailable in the assigned execution environment")
    })?;
    let (command, mut owner) = prepared.into_parts();
    let supervised = owner.is_supervised();
    let mut command = Command::from(command);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(!supervised);
    #[cfg(unix)]
    command.process_group(0);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000);
    let child = command.spawn().map_err(|_| {
        error("Bearer token command could not start; check the configured executable")
    })?;
    if supervised {
        owner = tokio::task::spawn_blocking(move || owner.started().map(|()| owner))
            .await
            .map_err(|_| error("Bearer token command ownership acknowledgement failed"))?
            .map_err(|_| error("Bearer token command execution owner is unavailable"))?;
    }
    let mut child = TokenProcess { child, owner };
    let mut stdout = child
        .child
        .stdout
        .take()
        .ok_or_else(|| error("Bearer token command has no output pipe"))?
        .take(MAX_TOKEN_BYTES + 1);
    let collected = tokio::time::timeout(timeout(model)?, async {
        let mut bytes = Vec::new();
        stdout
            .read_to_end(&mut bytes)
            .await
            .map_err(|_| error("Bearer token command output could not be read"))?;
        if bytes.len() as u64 > MAX_TOKEN_BYTES {
            return Err(error("Bearer token command output exceeds 16KiB"));
        }
        let status = child
            .child
            .wait()
            .await
            .map_err(|_| error("Bearer token command exit could not be read"))?;
        if !status.success() {
            return Err(error(
                "Bearer token command failed; inspect its installation and login outside the Run",
            ));
        }
        Ok(bytes)
    })
    .await;
    let bytes = match collected {
        Ok(Ok(bytes)) => bytes,
        other => {
            child.stop().await;
            return Err(match other {
                Ok(Err(error)) => error,
                _ => error("Bearer token command timed out"),
            });
        }
    };
    let text =
        String::from_utf8(bytes).map_err(|_| error("Bearer token command did not return UTF-8"))?;
    let token = text.trim();
    if token.is_empty() || token.chars().any(char::is_whitespace) {
        return Err(error(
            "Bearer token command must return one token on stdout",
        ));
    }
    Ok(token.into())
}

struct TokenProcess {
    child: tokio::process::Child,
    owner: aros_execution::StdioGuard,
}
impl TokenProcess {
    fn stop_group(&self) {
        #[cfg(unix)]
        if let Some(pid) = self.child.id() {
            unsafe {
                libc::kill(-(pid as i32), libc::SIGKILL);
            }
        }
    }
    async fn stop(&mut self) {
        if self.owner.is_supervised() {
            let _ = self.owner.cancel();
            return;
        }
        self.stop_group();
        let _ = self.child.kill().await;
    }
}
impl Drop for TokenProcess {
    fn drop(&mut self) {
        if self.owner.is_supervised() {
            let _ = self.owner.cancel();
            return;
        }
        self.stop_group();
        let _ = self.child.start_kill();
    }
}
