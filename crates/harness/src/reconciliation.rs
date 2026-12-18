//! Resolve an observed unknown outcome on its original tool ledger entry.
//! This records evidence supplied by the caller; it never dispatches a tool or
//! manufactures an execution/MCP receipt.
use crate::store::{emit, queries};
use crate::{existing_command, record_command, validate_id, Harness, HarnessError, Result};
use aros_protocol::*;
use aros_storage::{params, OptionalExtension, Sql, Transaction};
use serde_json::json;

const LIST: Sql<'static> = Sql::new("tool_reconciliation_page",
    "SELECT rowid,turn_id,position,call,execution_id FROM tool_calls WHERE run_id=?1 AND status='uncertain' AND rowid>?2 ORDER BY rowid LIMIT ?3",
    "SELECT row_order,turn_id,position,call,execution_id FROM tool_calls WHERE run_id=$1 AND status='uncertain' AND row_order>$2 ORDER BY row_order LIMIT $3");
pub(crate) const REATTACH: Sql<'static> = Sql::new("reattach_known_tool_operation",
    "UPDATE tool_calls SET status='pending' WHERE run_id=?1 AND tool_call_id=?2 AND status='uncertain'",
    "UPDATE tool_calls SET status='pending' WHERE run_id=$1 AND tool_call_id=$2 AND status='uncertain'");
pub(crate) const TOOL_STATUS: Sql<'static> = Sql::new(
    "tool_reconciliation_status",
    "SELECT status FROM tool_calls WHERE run_id=?1 AND tool_call_id=?2",
    "SELECT status FROM tool_calls WHERE run_id=$1 AND tool_call_id=$2",
);
const STATE: Sql<'static> = Sql::new(
    "tool_reconciliation_state",
    "SELECT call,status,result,execution_id FROM tool_calls WHERE run_id=?1 AND tool_call_id=?2",
    "SELECT call,status,result,execution_id FROM tool_calls WHERE run_id=$1 AND tool_call_id=$2",
);
const MARK: Sql<'static> = Sql::new("mark_tool_outcome_unknown",
    "UPDATE tool_calls SET status='uncertain' WHERE run_id=?1 AND tool_call_id=?2 AND status='running'",
    "UPDATE tool_calls SET status='uncertain' WHERE run_id=$1 AND tool_call_id=$2 AND status='running'");

impl Harness {
    pub(super) fn recover_execution_tools(&self) -> Result<()> {
        let calls = {
            let connection = self.inner.store.reader()?;
            let mut query = connection.prepare(Sql::new("unsettled execution tools",
                "SELECT t.run_id,t.tool_call_id,t.execution_id FROM tool_calls t JOIN runs r ON r.run_id=t.run_id
                 WHERE t.rowid IN (SELECT rowid FROM tool_calls WHERE status='uncertain')
                   AND t.execution_id IS NOT NULL AND json_extract(r.snapshot,'$.status') NOT IN ('completed','cancelled','failed')",
                "SELECT t.run_id,t.tool_call_id,t.execution_id FROM tool_calls t JOIN runs r ON r.run_id=t.run_id WHERE t.status='uncertain' AND t.execution_id IS NOT NULL AND r.snapshot::jsonb->>'status' NOT IN ('completed','cancelled','failed')"))?;
            query.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?)))?
                .collect::<std::result::Result<Vec<_>, _>>()?
        };
        for (id, call_id, execution_id) in calls {
            let Ok(Some(receipt)) = self.inner.executor.receipt_snapshot(&execution_id) else { continue };
            if receipt.status == ExecutionStatus::Unknown {
                let Ok(backend) = self.inner.executor.execution_backend(&execution_id) else { continue };
                if matches!(backend, aros_execution::BackendConfig::Local { .. }) {
                    continue;
                }
            }
            self.inner.store.mutate_state(&id, |transaction, snapshot| {
                if transaction.execute(REATTACH, params![id, call_id])? != 0 {
                    settle_result_wait(transaction, snapshot, None, &call_id)?;
                    crate::domain_control::enforce(transaction, snapshot)?;
                }
                Ok(())
            })?;
        }
        Ok(())
    }

    pub fn tool_reconciliations(
        &self,
        id: &str,
        after: u64,
        limit: usize,
    ) -> Result<ToolReconciliationPage> {
        if !(1..=256).contains(&limit) || after > i64::MAX as u64 {
            return Err(HarnessError::InvalidRequest(
                "reconciliation limit must be 1..256 and after must fit the ledger cursor".into(),
            ));
        }
        self.control_state(id)?;
        let rows = {
            let connection = self
                .inner
                .store
                .connection
                .lock()
                .map_err(|_| HarnessError::LockPoisoned)?;
            let mut statement = connection.prepare(LIST)?;
            let rows = statement
                .query_map(params![id, after as i64, (limit + 1) as i64], |row| {
                    Ok((
                        row.get::<_, u64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, u64>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, Option<String>>(4)?,
                    ))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            rows
        };
        let next_after = (rows.len() > limit).then(|| rows[limit - 1].0);
        let items = rows
            .into_iter()
            .take(limit)
            .map(|(sequence, turn_id, position, call, execution_id)| {
                let tool_call: ToolCall = serde_json::from_str(&call)?;
                let mcp_invocation_id = if is_mcp(&tool_call) {
                    let invocation_id = format!("mcp-{}", tool_call.tool_call_id);
                    match self.inner.mcp.receipt(&invocation_id) {
                        Ok(_) => Some(invocation_id),
                        Err(aros_mcp::McpError::NotFound(_)) => None,
                        Err(error) => return Err(crate::mcp_tools::error(error)),
                    }
                } else {
                    None
                };
                Ok(ToolReconciliation {
                    sequence,
                    turn_id,
                    position,
                    tool_call,
                    execution_id,
                    mcp_invocation_id,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(ToolReconciliationPage {
            run_id: id.into(),
            items,
            next_after,
        })
    }

    /// The same command/result wire contract as worker completion, restricted to
    /// unknown outcomes (or an identical, already committed result on replay).
    pub fn reconcile_tool_command(
        &self,
        id: &str,
        request: ToolResultRequest,
    ) -> Result<RunSnapshot> {
        self.record_tool_result(id, request, true)
    }

    pub(crate) fn record_tool_result(
        &self,
        id: &str,
        request: ToolResultRequest,
        uncertain_only: bool,
    ) -> Result<RunSnapshot> {
        validate_id(&request.command_id, "command_id")?;
        validate_id(&request.result.tool_call_id, "tool_call_id")?;
        self.refresh_reconciliation_receipt(id, &request.result.tool_call_id)?;
        // Both HTTP entrypoints represent the same operation and replay key.
        let value = json!({"op":"tool_result","run_id":id,"request":request});
        let snapshot = self.inner.store.mutate(id, |transaction, snapshot| {
            if let Some(receipt) = existing_command(transaction, &request.command_id, &value)? {
                return Ok(receipt);
            }
            let row: Option<(String, String, Option<String>, Option<String>)> = transaction
                .query_row(STATE, params![id, request.result.tool_call_id], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                })
                .optional()?;
            let (call, status, committed, execution_id) = row.ok_or_else(|| {
                HarnessError::NotFound("tool call does not belong to this Run".into())
            })?;
            let mut result = request.result.clone();
            if let Some(execution_id) = execution_id {
                if result
                    .execution_id
                    .as_ref()
                    .is_some_and(|given| given != &execution_id)
                {
                    return Err(HarnessError::Conflict(
                        "result execution_id differs from the original tool execution".into(),
                    ));
                }
                result.execution_id = Some(execution_id);
            } else if status == "uncertain" && result.execution_id.is_some() {
                return Err(HarnessError::Conflict(
                    "the original tool has no execution_id to replace".into(),
                ));
            }
            if let Some(committed) = committed {
                if serde_json::from_str::<ToolResult>(&committed)? != result {
                    return Err(HarnessError::Conflict(
                        "tool result already committed with different content".into(),
                    ));
                }
            } else {
                let uncertain = status == "uncertain";
                if !uncertain
                    && (uncertain_only || !matches!(status.as_str(), "external" | "human"))
                {
                    return Err(HarnessError::Conflict(
                        if uncertain_only {
                            "tool call is not awaiting reconciliation"
                        } else {
                            "tool call is not awaiting an external or unknown result"
                        }
                        .into(),
                    ));
                }
                let call: ToolCall = serde_json::from_str(&call)?;
                crate::tools::commit_result_recorded(
                    transaction,
                    snapshot,
                    &call,
                    &result,
                    uncertain.then_some(request.command_id.as_str()),
                )?;
                settle_result_wait(
                    transaction,
                    snapshot,
                    Some(&request.command_id),
                    &call.tool_call_id,
                )?;
            }
            record_command(transaction, &request.command_id, &value, snapshot)?;
            Ok(snapshot.clone())
        })?;
        self.inner.scheduler.clear_dependencies(&snapshot.spec.scope.user_id, id, Some(&request.result.tool_call_id))?;
        Ok(snapshot)
    }

    fn refresh_reconciliation_receipt(&self, id: &str, call_id: &str) -> Result<()> {
        let row = {
            let connection = self
                .inner
                .store
                .connection
                .lock()
                .map_err(|_| HarnessError::LockPoisoned)?;
            connection
                .query_row(STATE, params![id, call_id], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<String>>(3)?,
                    ))
                })
                .optional()?
        };
        let Some((call, status, execution_id)) = row else {
            return Ok(());
        };
        if status != "uncertain" {
            return Ok(());
        }
        let call: ToolCall = serde_json::from_str(&call)?;
        if is_mcp(&call) {
            match self.inner.mcp.receipt(&format!("mcp-{call_id}")) {
                Ok(receipt) => self.reconcile_mcp(&receipt)?,
                // Imported historical ledgers may not have an MCP invocation
                // in this installation. Absence is not a failed execution.
                Err(aros_mcp::McpError::NotFound(_)) => {}
                Err(error) => return Err(crate::mcp_tools::error(error)),
            }
        } else if let Some(execution_id) = execution_id {
            let receipt = self
                .inner
                .executor
                .receipt(&execution_id)
                .map_err(|error| HarnessError::Execution(error.to_string()))?;
            if let Some(receipt) =
                receipt.filter(|receipt| receipt.status != ExecutionStatus::Unknown)
            {
                let result = receipt
                    .status
                    .is_terminal()
                    .then(|| self.execution_result(&call, receipt))
                    .transpose()?;
                self.inner.store.mutate(id, |transaction, snapshot| {
                    if let Some(result) = &result {
                        crate::tools::commit_result(transaction, snapshot, &call, result)?;
                    } else {
                        // The existing execution owns its outcome. Reattaching
                        // keeps the stable ID; start() will not run it twice.
                        transaction.execute(REATTACH, params![id, call_id])?;
                    }
                    settle_result_wait(transaction, snapshot, None, call_id)
                })?;
            }
        }
        Ok(())
    }

    pub(crate) fn mark_tool_uncertain(&self, id: &str, call: &ToolCall) -> Result<()> {
        self.inner.store.mutate(id, |transaction, _| {
            transaction.execute(MARK, params![id, call.tool_call_id])?;
            Ok(())
        })
    }

    // Opening an old ledger may find an MCP wait that predated the explicit
    // tool-level marker. Its durable provider receipt establishes the unknown.
    pub(crate) fn mcp_outcome_unknown(&self, call: &ToolCall) -> Result<bool> {
        if !is_mcp(call) {
            return Ok(false);
        }
        match self
            .inner
            .mcp
            .receipt(&format!("mcp-{}", call.tool_call_id))
        {
            Ok(receipt) => Ok(matches!(receipt.status.as_str(), "unknown" | "dispatching")),
            Err(aros_mcp::McpError::NotFound(_)) => Ok(false),
            Err(error) => Err(HarnessError::Execution(error.to_string())),
        }
    }
}

fn is_mcp(call: &ToolCall) -> bool {
    call.name == "mcp" || call.name.starts_with("mcp_")
}

#[cfg(test)]
mod tests;

pub(crate) fn settle_result_wait(
    transaction: &Transaction<'_>,
    snapshot: &mut RunSnapshot,
    command_id: Option<&str>,
    call_id: &str,
) -> Result<()> {
    // A late receipt can enrich a paused/cancelled Run, never resume it.
    if snapshot.status != RunStatus::Waiting
        || !matches!(
            snapshot.waiting_reason.as_deref(),
            Some("uncertain_tool" | "external_tools" | "human" | "mcp_input" | "mcp_reconnect")
        )
    {
        return Ok(());
    }
    let uncertain: bool = transaction.query_row(
        queries::HAS_UNCERTAIN_TOOL,
        [&snapshot.spec.run_id],
        |row| row.get(0),
    )?;
    let waiting: Option<String> = transaction
        .query_row(queries::WAITING_TOOL_KIND, [&snapshot.spec.run_id], |row| {
            row.get(0)
        })
        .optional()?;
    let reason = if uncertain {
        Some("uncertain_tool")
    } else {
        waiting.as_deref().map(|kind| {
            if kind == "human" {
                "human"
            } else {
                "external_tools"
            }
        })
    };
    let status = if reason.is_some() {
        RunStatus::Waiting
    } else {
        RunStatus::Ready
    };
    if snapshot.status != status || snapshot.waiting_reason.as_deref() != reason {
        snapshot.status = status;
        snapshot.waiting_reason = reason.map(str::to_owned);
        snapshot.error = None;
        emit(
            transaction,
            snapshot,
            RunEventKind::StatusChanged,
            json!({"status":snapshot.status,"waiting_reason":snapshot.waiting_reason,
                   "reason":"tool_result","command_id":command_id,"tool_call_id":call_id}),
        )?;
    }
    Ok(())
}
