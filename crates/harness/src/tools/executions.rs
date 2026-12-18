//! Attach, collect and cancel executions through their existing durable owner.
//! A remote observation never serializes receipt collection for unrelated work.
use super::{tool_value, ToolProgress};
use crate::{Harness, HarnessError, Result};
use aros_execution::OutputStream;
use aros_protocol::*;
use serde_json::json;
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

impl Harness {
    pub(super) async fn shell_tool(&self, id: &str, call: &ToolCall) -> Result<ToolProgress> {
        let command = crate::job_tools::command_arguments(
            call.arguments
                .get("command")
                .cloned()
                .ok_or_else(|| HarnessError::InvalidRequest("command is required".into()))?,
        )
        .map_err(|_| {
            HarnessError::InvalidRequest("command must be a nonempty array of strings".into())
        })?;
        if command.is_empty() || command[0].is_empty() {
            return Err(HarnessError::InvalidRequest(
                "command must include a program".into(),
            ));
        }
        let env: BTreeMap<String, String> =
            serde_json::from_value(call.arguments.get("env").cloned().unwrap_or(json!({})))
                .map_err(|_| {
                    HarnessError::InvalidRequest("env must map names to strings".into())
                })?;
        let cwd = call
            .arguments
            .get("cwd")
            .map(|value| {
                value
                    .as_str()
                    .ok_or_else(|| HarnessError::InvalidRequest("cwd must be a string".into()))
            })
            .transpose()?
            .unwrap_or(".");
        let execution_id = format!("exec-{}", call.tool_call_id);
        let environment = call.arguments.get("environment_ref").cloned()
            .map(serde_json::from_value::<crate::environment_tools::EnvironmentSelection>)
            .transpose().map_err(|error| {
                HarnessError::InvalidRequest(format!("invalid execution environment: {error}"))
            })?;
        let context = self.blocking_run(id, Self::tool_context).await?;
        let request = ExecutionRequest {
            execution_id: execution_id.clone(),
            run_id: Some(id.into()),
            tool_call_id: Some(call.tool_call_id.clone()),
            write_scope: context.write_scope,
            command,
            cwd: cwd.into(),
            env,
            timeout_ms: call
                .arguments
                .get("timeout_ms")
                .map(|value| {
                    value.as_u64().ok_or_else(|| {
                        HarnessError::InvalidRequest(
                            "timeout_ms must be an unsigned integer".into(),
                        )
                    })
                })
                .transpose()?,
            max_output_bytes: call
                .arguments
                .get("max_output_bytes")
                .map(|value| {
                    value.as_u64().ok_or_else(|| {
                        HarnessError::InvalidRequest(
                            "max_output_bytes must be an unsigned integer".into(),
                        )
                    })
                })
                .transpose()?,
            backend_id: call
                .arguments
                .get("backend_id")
                .map(|value| {
                    value.as_str().map(str::to_owned).ok_or_else(|| {
                        HarnessError::InvalidRequest("backend_id must be a string".into())
                    })
                })
                .transpose()?,
            environment_scope: call
                .arguments
                .get("environment_scope")
                .map(|value| {
                    value.as_str().map(str::to_owned).ok_or_else(|| {
                        HarnessError::InvalidRequest("environment_scope must be a string".into())
                    })
                })
                .transpose()?,
            limits: serde_json::from_value(
                call.arguments.get("limits").cloned().unwrap_or(json!({})),
            )
            .map_err(|error| {
                HarnessError::InvalidRequest(format!("invalid execution limits: {error}"))
            })?,
            resources: call
                .arguments
                .get("resources")
                .cloned()
                .map(serde_json::from_value)
                .transpose()
                .map_err(|error| {
                    HarnessError::InvalidRequest(format!("invalid execution resources: {error}"))
                })?,
            ..ExecutionRequest::default()
        };
        let (mut receipt, detached, remote) = self
            .blocking(move |harness| {
                let request = crate::environment_tools::execution_request(
                    &harness.inner.executor, request, environment,
                )?;
                let receipt = harness
                    .inner
                    .executor
                    .start_background(request)
                    .map_err(|error| HarnessError::Execution(error.to_string()))?;
                let detached = harness.inner.executor.execution_is_detached(&receipt.execution_id)
                    .map_err(|error| HarnessError::Execution(error.to_string()))?;
                let remote = !matches!(harness.inner.executor.execution_backend(&receipt.execution_id)?,
                    aros_execution::BackendConfig::Local { .. });
                Ok((receipt, detached, remote))
            })
            .await?;
        let state_changed = self.inner.store.state_notify_for(id)?;
        let mut first_observation = true;
        loop {
            if first_observation || receipt.status == ExecutionStatus::Queued {
                first_observation = false;
                let current = receipt.clone();
                let original = call.clone();
                if let Some(result) = self.persist_received(id, (original, current), |harness, id, (call, receipt)| {
                    harness.shell_background_result(id, call, receipt)
                }).await? {
                    return Ok(ToolProgress::Finished(result));
                }
            }
            if receipt.status.is_terminal() {
                if (detached || remote) && self.inner.shutting_down.load(std::sync::atomic::Ordering::Acquire) {
                    return Ok(ToolProgress::Waiting);
                }
                break;
            }
            if receipt.status == ExecutionStatus::Unknown && !remote {
                let uncertain = call.clone();
                self.blocking_run(id, move |harness, id| {
                    harness.mark_tool_uncertain(id, &uncertain)
                })
                .await?;
                return Ok(ToolProgress::Suspended {
                    reason: "uncertain_tool",
                    error: Some(ErrorInfo {code:"unknown_execution".into(),message:"executor cannot establish the prior process outcome; no automatic replay".into(),retryable:false,details:Default::default()}),
                    evidence: json!({"execution":receipt}),
                });
            }
            let status = self.blocking_run(id, Self::control_state).await?.0;
            if status == RunStatus::Paused
                || ((detached || remote) && self.inner.shutting_down.load(std::sync::atomic::Ordering::Acquire))
            {
                return Ok(ToolProgress::Waiting);
            }
            if matches!(status, RunStatus::Cancelling | RunStatus::Cancelled) {
                let cancel_id = execution_id.clone();
                receipt = self
                    .blocking(move |harness| {
                        harness
                            .inner
                            .executor
                            .request_cancel(&cancel_id)
                            .map_err(|error| HarnessError::Execution(error.to_string()))
                    })
                    .await?;
                if receipt.status.is_terminal() {
                    break;
                }
            }
            let waiting = self.wait_execution(&execution_id, Duration::from_secs(1));
            tokio::pin!(waiting);
            loop {
                let notified = state_changed.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                let status = self.blocking_run(id, Self::control_state).await?.0;
                if status == RunStatus::Paused
                    || ((detached || remote) && self.inner.shutting_down.load(std::sync::atomic::Ordering::Acquire))
                {
                    return Ok(ToolProgress::Waiting);
                }
                if matches!(status, RunStatus::Cancelling | RunStatus::Cancelled) {
                    let cancel_id = execution_id.clone();
                    self.blocking(move |harness| {
                        harness
                            .inner
                            .executor
                            .request_cancel(&cancel_id)
                            .map_err(|error| HarnessError::Execution(error.to_string()))
                    })
                    .await?;
                }
                tokio::select! {
                    result=&mut waiting=>{receipt=result?;break;}
                    _=notified=>{}
                }
            }
        }
        let call = call.clone();
        let result = self
            .blocking(move |harness| harness.execution_result(&call, receipt))
            .await?;
        Ok(ToolProgress::Finished(result))
    }

    fn shell_background_result(&self, id: &str, call: &ToolCall, receipt: &ExecutionReceipt) -> Result<Option<ToolResult>> {
        if call.name != "shell" || matches!(self.control_state(id)?.0,
            RunStatus::Paused | RunStatus::Cancelling | RunStatus::Cancelled) {
            return Ok(None);
        }
        let watched: bool = self.inner.store.reader()?.query_row(
            aros_storage::Sql::new("shell job owner",
                "SELECT EXISTS(SELECT 1 FROM job_watches WHERE execution_id=?1 AND run_id=?2 AND tool_call_id=?3)",
                "SELECT EXISTS(SELECT 1 FROM job_watches WHERE execution_id=$1 AND run_id=$2 AND tool_call_id=$3)"),
            aros_storage::params![receipt.execution_id, id, call.tool_call_id], |row| row.get(0),
        )?;
        let waiting_for_resources = receipt.status == ExecutionStatus::Queued
            && self.inner.executor.execution_waiting_for_resources(&receipt.execution_id)?;
        if !watched {
            if !waiting_for_resources {
                return Ok(None);
            }
            self.watch_job(id, call, &receipt.execution_id)?;
        }
        let mut value = crate::job_tools::model_receipt(receipt);
        value["message"] = json!("The command is retained as a background job. Its final output will arrive automatically; use job status/output/cancel with this execution_id. Do not submit this command again.");
        if waiting_for_resources {
            value["waiting_reason"] = json!("resources");
        }
        let mut result = tool_value(call, value);
        result.execution_id = Some(receipt.execution_id.clone());
        result.is_error = matches!(receipt.status, ExecutionStatus::Failed | ExecutionStatus::TimedOut | ExecutionStatus::Unknown);
        Ok(Some(result))
    }

    pub(crate) fn execution_result(
        &self,
        call: &ToolCall,
        receipt: ExecutionReceipt,
    ) -> Result<ToolResult> {
        let execution_id = receipt.execution_id.clone();
        let request = self.inner.executor.execution_request(&execution_id)
            .map_err(|error| HarnessError::Execution(error.to_string()))?;
        let remote = self.inner.executor.execution_uses_remote_workspace(&request)
            .map_err(|error| HarnessError::Execution(error.to_string()))?;
        let cwd = if remote { request.cwd.clone() } else { aros_execution::workspace_uri(&request.cwd) };
        let mut output_errors = BTreeMap::new();
        let mut read = |stream: OutputStream| -> Option<OutputChunk> {
            match crate::execution_output::read(&self.inner.executor, &execution_id, stream, 0, 32_768) {
                Ok(output) => Some(output),
                Err(error) => {
                    output_errors.insert(stream.as_str(), error);
                    None
                }
            }
        };
        let stdout = read(OutputStream::Stdout);
        let stderr = read(OutputStream::Stderr);
        let stdout_text = stdout.as_ref().map(|output| crate::output_text::output_text(&self.inner.executor, &receipt, OutputStream::Stdout, output));
        let stderr_text = stderr.as_ref().map(|output| crate::output_text::output_text(&self.inner.executor, &receipt, OutputStream::Stderr, output));
        let mut value = json!({
            "execution_id":execution_id,"backend_id":receipt.backend_id,"cwd":cwd,"status":receipt.status,"exit_code":receipt.exit_code,
            "stdout":stdout_text.as_ref().map(|output| &output.text),"stderr":stderr_text.as_ref().map(|output| &output.text),
            "stdout_encoding":stdout_text.as_ref().map(|output| &output.encoding),"stderr_encoding":stderr_text.as_ref().map(|output| &output.encoding),
            "stdout_lossy":stdout_text.as_ref().map(|output| output.lossy),"stderr_lossy":stderr_text.as_ref().map(|output| output.lossy),
            "stdout_next_offset":stdout.as_ref().zip(stdout_text.as_ref()).map(|(output, text)| output.offset + text.consumed as u64),
            "stderr_next_offset":stderr.as_ref().zip(stderr_text.as_ref()).map(|(output, text)| output.offset + text.consumed as u64),
            "stdout_truncated":stdout.as_ref().is_some_and(|output| output.truncated)||receipt.stdout_truncated,
            "stderr_truncated":stderr.as_ref().is_some_and(|output| output.truncated)||receipt.stderr_truncated,
            "error":receipt.error,"environment":receipt.environment.as_ref().map(crate::environment_tools::binding_view),
            "resources":receipt.resources.as_ref().map(crate::job_tools::model_resources)
        });
        let output_failed = !output_errors.is_empty();
        if output_failed {
            value["output_errors"] = json!(output_errors);
        }
        let mut result = tool_value(call, value);
        result.execution_id = Some(execution_id);
        result.is_error =
            receipt.status != ExecutionStatus::Completed || receipt.exit_code != Some(0) || output_failed;
        result.assets = receipt.stdout.into_iter().chain(receipt.stderr).collect();
        Ok(result)
    }

    pub(crate) async fn drain_executions(&self) -> Result<()> {
        self.drain_executions_for(None).await
    }

    pub(crate) async fn drain_executions_for(&self, run_id: Option<&str>) -> Result<()> {
        self.collect_executions(run_id, false).await
    }

    pub(crate) async fn collect_recovered_executions(&self, run_id: &str) -> Result<()> {
        self.collect_executions(Some(run_id), true).await
    }

    async fn collect_executions(&self, run_id: Option<&str>, recovering: bool) -> Result<()> {
        let shutdown_drain = run_id.is_none();
        let run_id = run_id.map(str::to_owned);
        let mut pending = self
            .blocking(move |harness| {
                let connection = harness.inner.store.reader()?;
                let mut statement = connection.prepare(if recovering {
                    crate::store::queries::RECOVERED_EXECUTIONS
                } else { crate::store::queries::DRAIN_EXECUTIONS })?;
                let values = statement
                    .query_map([run_id.as_deref()], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, String>(3)?,
                        ))
                    })?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                drop(statement);
                drop(connection);
                values
                    .into_iter()
                    .map(|(id, call, execution, status)| {
                        Ok((
                            id,
                            serde_json::from_str::<ToolCall>(&call)?,
                            execution,
                            status != "completed",
                        ))
                    })
                    .collect::<Result<Vec<_>>>()
            })
            .await?;
        let mut failure = None;
        // Unknown remote cancellation stays attached to its existing driver.
        // Native refreshes are spaced; intervening reads still collect a newly
        // persisted terminal receipt without waiting for the next refresh.
        let mut unknown_refresh = BTreeMap::<String, Instant>::new();
        while !pending.is_empty() {
            if recovering && self.inner.shutting_down.load(std::sync::atomic::Ordering::Acquire) {
                return failure.map_or(Ok(()), Err);
            }
            let mut waiting = Vec::new();
            for (id, call, execution_id, needs_result) in pending {
                let receipt_id = execution_id.clone();
                let refresh = unknown_refresh
                    .get(&execution_id)
                    .is_none_or(|next| Instant::now() >= *next);
                let receipt = self
                    .blocking(move |harness| {
                        let executor = &harness.inner.executor;
                        (if refresh {
                            executor.receipt_observed(&receipt_id)
                        } else {
                            executor.receipt_snapshot(&receipt_id)
                        })
                        .map_err(|error| HarnessError::Execution(error.to_string()))
                    })
                    .await;
                let receipt = match receipt {
                    Ok(receipt) => receipt,
                    Err(error) => {
                        if failure.is_none() {
                            failure = Some(error);
                        }
                        continue;
                    }
                };
                let Some(receipt) = receipt else {
                    // Only a tool without an accepted receipt may dispatch for
                    // the first time after recovery. Committed job receipts are
                    // not changed into a second start command.
                    if needs_result {
                        self.blocking_run(&id, move |harness, id| {
                            harness.inner.store.mutate_state(id, |transaction, _| {
                                transaction.execute(
                                    crate::store::queries::RETRY_TOOL,
                                    [&call.tool_call_id],
                                )?;
                                Ok(())
                            })
                        })
                        .await?;
                    }
                    continue;
                };
                if shutdown_drain
                    && self.inner.shutting_down.load(std::sync::atomic::Ordering::Acquire)
                {
                    let retained_id = execution_id.clone();
                    if self.blocking(move |harness| {
                        let executor = &harness.inner.executor;
                        Ok(executor.execution_is_detached(&retained_id)?
                            || !matches!(executor.execution_backend(&retained_id)?, aros_execution::BackendConfig::Local { .. }))
                    }).await? {
                        continue;
                    }
                }
                if recovering && needs_result && call.name == "shell" {
                    let current = receipt.clone();
                    let original = call.clone();
                    if let Some(result) = self.persist_received(&id, (original, current), |harness, id, (call, receipt)| {
                        harness.shell_background_result(id, call, receipt)
                    }).await? {
                        self.persist_received(&id, (call, result), |harness, id, (call, result)| {
                            harness.commit_tool_result(id, call, result)
                        }).await?;
                        continue;
                    }
                }
                if receipt.status == ExecutionStatus::Unknown {
                    let check_id = execution_id.clone();
                    let known_remote = unknown_refresh.contains_key(&execution_id);
                    let can_observe = self
                        .blocking_run(&id, move |harness, id| {
                            Ok(!harness
                                .inner
                                .shutting_down
                                .load(std::sync::atomic::Ordering::Acquire)
                                && (recovering || harness.control_state(id)?.0 == RunStatus::Cancelling)
                                && (known_remote
                                    || !matches!(
                                        harness
                                            .inner
                                            .executor
                                            .execution_backend(&check_id)
                                            .map_err(|error| HarnessError::Execution(
                                                error.to_string()
                                            ))?,
                                        aros_execution::BackendConfig::Local { .. }
                                    )))
                        })
                        .await?;
                    if can_observe {
                        if refresh {
                            unknown_refresh.insert(
                                execution_id.clone(),
                                Instant::now() + Duration::from_secs(1),
                            );
                        }
                        waiting.push((id, call, execution_id, needs_result));
                        continue;
                    }
                    if failure.is_none() {
                        failure = Some(HarnessError::Execution(format!(
                            "cannot drain execution {} with unknown outcome",
                            execution_id
                        )));
                    }
                    continue;
                }
                if !receipt.status.is_terminal() {
                    waiting.push((id, call, execution_id, needs_result));
                    continue;
                }
                if needs_result {
                    // Job-start tool results already have a committed receipt;
                    // their final output belongs to the job inbox, not a second
                    // model tool result. Shell results are committed once here.
                    let (call, result) = self.blocking(move |harness| {
                        let result = harness.execution_result(&call, receipt)?;
                        Ok((call, result))
                    })
                    .await?;
                    self.persist_received(&id, (call, result), |harness, id, (call, result)| {
                        harness.commit_tool_result(id, call, result)
                    }).await?;
                }
            }
            pending = waiting;
            if !pending.is_empty() {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
        failure.map_or(Ok(()), Err)
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests;

#[cfg(all(test, target_os = "linux"))]
mod concurrency_tests;

#[cfg(all(test, target_os = "linux"))]
mod resource_wait_tests;

#[cfg(all(test, target_os = "linux"))]
mod environment_tests;
