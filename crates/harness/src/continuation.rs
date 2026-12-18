//! Research-owned tools and human questions retain their original tool identity
//! while the Rust Harness waits. Consumers deliver results through one command.
mod context;
use crate::store::{emit, terminal};
use crate::{
    check_revision, existing_command, record_command, validate_id, Harness, HarnessError, Result,
};
use aros_protocol::*;
use aros_storage::{params, OptionalExtension, Transaction};
use serde_json::json;

impl Harness {
    pub fn pending_tools(&self, id: &str) -> Result<Vec<ToolCall>> {
        self.run_identity(id)?;
        let connection = self.inner.store.reader()?;
        let mut statement = connection.prepare(crate::store::queries::PENDING_EXTERNAL_TOOL)?;
        let rows = statement
            .query_map([id], |row| row.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        drop(statement);
        drop(connection);
        rows.into_iter()
            .map(|value| Ok(serde_json::from_str(&value)?))
            .collect()
    }

    pub fn complete_tool_command(
        &self,
        id: &str,
        request: ToolResultRequest,
    ) -> Result<RunSnapshot> {
        self.record_tool_result(id, request, false)
    }

    /// An admitted request keeps its route. Active Runs retain the latest choice
    /// until the next model boundary; stopped Runs can apply it immediately.
    pub fn update_model_command(
        &self,
        id: &str,
        request: ModelUpdateRequest,
    ) -> Result<RunSnapshot> {
        validate_id(&request.command_id, "command_id")?;
        let value = json!({"op":"update_model","run_id":id,"request":request});
        self.inner.store.mutate(id,|transaction,snapshot| {
            if let Some(receipt)=existing_command(transaction,&request.command_id,&value)? {return Ok(receipt);}
            check_revision(snapshot,request.expected_revision)?;
            if terminal(&snapshot.status) || snapshot.status == RunStatus::Cancelling {
                return Err(HarnessError::Conflict("cannot change the model of a finished or cancelling Run".into()));
            }
            let requesting:bool=transaction.query_row(crate::store::queries::HAS_REQUESTING_ATTEMPT,[id],|row|row.get(0))?;
            let update = PendingModelUpdate { command_id: request.command_id.clone(), model: request.model.clone(), fallback_models: request.fallback_models.clone() };
            if requesting || matches!(snapshot.status, RunStatus::Running | RunStatus::Ready) {
                snapshot.pending_model_update = Some(update);
                emit(transaction,snapshot,RunEventKind::ModelUpdateRequested,json!({"pending_model_update":snapshot.pending_model_update}))?;
            } else {
                apply_model_update(transaction, snapshot, &update)?;
            }
            record_command(transaction,&request.command_id,&value,snapshot)?;
            Ok(snapshot.clone())
        })
    }

    pub(crate) fn apply_pending_model_update(&self, id: &str) -> Result<bool> {
        if self.inner.store.get_state(id)?.pending_model_update.is_none() {
            return Ok(false);
        }
        self.inner.store.mutate(id, |transaction, snapshot| {
            if terminal(&snapshot.status) || snapshot.status == RunStatus::Cancelling {
                return Ok(false);
            }
            let Some(update) = snapshot.pending_model_update.clone() else { return Ok(false) };
            let requesting: bool = transaction.query_row(crate::store::queries::HAS_REQUESTING_ATTEMPT,[id],|row|row.get(0))?;
            if requesting { return Ok(false); }
            let body = match model_update_body(snapshot, &update) {
                Ok(body) => body,
                Err(error @ (HarnessError::Configuration(_) | HarnessError::UnsupportedContent(_) | HarnessError::InvalidRequest(_) | HarnessError::Model { .. })) => {
                    if snapshot.status != RunStatus::Paused {
                        snapshot.status = RunStatus::Waiting;
                        snapshot.waiting_reason = Some("configuration".into());
                    }
                    snapshot.error = Some(error.info());
                    emit(transaction, snapshot, RunEventKind::StatusChanged,
                        json!({"status":snapshot.status,"waiting_reason":snapshot.waiting_reason,"error":snapshot.error,"pending_model_update":snapshot.pending_model_update}))?;
                    return Ok(false);
                }
                Err(error) => return Err(error),
            };
            apply_model_update_body(transaction, snapshot, &update, &body)?;
            Ok(true)
        })
    }

    /// Update a budget at a stopped boundary without resetting accumulated work.
    pub fn update_budget_command(&self,id:&str,request:BudgetUpdateRequest)->Result<RunSnapshot> {
        validate_id(&request.command_id,"command_id")?;
        if request.budget.max_turns==Some(Some(0)) || request.budget.max_total_tokens==Some(Some(0)) {
            return Err(HarnessError::InvalidRequest("budget limits must be positive".into()));
        }
        let value=json!({"op":"update_budget","run_id":id,"request":request});
        self.inner.store.mutate(id,|transaction,snapshot| {
            if let Some(receipt)=existing_command(transaction,&request.command_id,&value)? {return Ok(receipt);}
            check_revision(snapshot,request.expected_revision)?;
            if !matches!(snapshot.status,RunStatus::Waiting|RunStatus::Paused|RunStatus::Ready) {
                return Err(HarnessError::Conflict("change budget at a ready, waiting or paused boundary".into()));
            }
            if let Some(limit)=request.budget.max_turns {
                snapshot.spec.budget.max_turns=limit;
                if snapshot.finalization.as_ref().is_some_and(|state| state.reason=="turn_budget")
                    && limit.is_none_or(|limit| snapshot.spec.finalization.as_ref().is_none_or(|policy|
                        limit.saturating_sub(snapshot.turn_count)>policy.final_turns.saturating_add(1)))
                {
                    snapshot.finalization=None;
                }
            }
            if let Some(limit)=request.budget.max_total_tokens {
                snapshot.spec.budget.max_total_tokens=limit;
            }
            if snapshot.status==RunStatus::Waiting && snapshot.waiting_reason.as_deref()==Some("budget") {
                snapshot.status=RunStatus::Ready;snapshot.waiting_reason=None;snapshot.error=None;
            }
            emit(transaction,snapshot,RunEventKind::BudgetChanged,json!({"budget":snapshot.spec.budget,"command_id":request.command_id}))?;
            record_command(transaction,&request.command_id,&value,snapshot)?;
            Ok(snapshot.clone())
        })
    }

    pub(crate) fn defer_tool(&self, id: &str, call: &ToolCall, human: bool) -> Result<()> {
        self.inner.store.mutate_state(id,|transaction,snapshot| {
            let changed=transaction.execute(crate::store::queries::DEFER_TOOL,params![call.tool_call_id,if human {"human"} else {"external"}])?;
            if changed>0 {emit(transaction,snapshot,RunEventKind::ToolRequested,json!({"tool_call":call,"audience":if human {"human"}else{"worker"},"scope":snapshot.spec.scope,"domain":snapshot.spec.domain}))?;}
            Ok(())
        })
    }

    pub(crate) fn settle_tool_wait(&self, id: &str) -> Result<bool> {
        let waiting: bool = {
            let connection = self.inner.store.reader()?;
            connection.query_row(crate::store::queries::HAS_WAITING_TOOL, [id], |row| row.get(0))?
        };
        if !waiting { return Ok(true); }
        self.inner.store.mutate_state(id,|transaction,snapshot| {
            let waiting:Option<String>=transaction.query_row(crate::store::queries::WAITING_TOOL_KIND,[id],|row|row.get(0)).optional()?;
            let Some(waiting)=waiting else {return Ok(true)};
            if !terminal(&snapshot.status) && snapshot.status==RunStatus::Running {
                snapshot.status=RunStatus::Waiting;
                snapshot.waiting_reason=Some(if waiting=="human" {"human"}else{"external_tools"}.into());
                emit(transaction,snapshot,RunEventKind::StatusChanged,json!({"status":"waiting","waiting_reason":snapshot.waiting_reason}))?;
            }
            Ok(false)
        })
    }
}

fn apply_model_update(transaction: &Transaction<'_>, snapshot: &mut RunSnapshot, update: &PendingModelUpdate) -> Result<()> {
    let body = model_update_body(snapshot, update)?;
    apply_model_update_body(transaction, snapshot, update, &body)
}

fn model_update_body(snapshot: &RunSnapshot, update: &PendingModelUpdate) -> Result<String> {
    let mut selected = snapshot.spec.clone();
    selected.model = update.model.clone();
    selected.fallback_models = update.fallback_models.clone();
    let mut messages = snapshot.messages.clone();
    messages.extend(crate::output_continuation::instruction(&messages));
    messages.extend(crate::finalization::instruction(snapshot));
    let body = crate::model::ModelClient::request_body(&selected, &messages)?;
    Ok(serde_json::to_string(&body)?)
}

fn apply_model_update_body(transaction: &Transaction<'_>, snapshot: &mut RunSnapshot, update: &PendingModelUpdate, body: &str) -> Result<()> {
    transaction.execute(crate::store::queries::UPDATE_RETRY_REQUEST,
        params![snapshot.spec.run_id,body])?;
    snapshot.spec.model = update.model.clone();
    snapshot.spec.fallback_models = update.fallback_models.clone();
    snapshot.model_index = 0;
    snapshot.pending_model_update = None;
    if snapshot.status == RunStatus::Waiting && matches!(snapshot.waiting_reason.as_deref(),
        Some("configuration"|"model_error"|"model_recovery"|"provider_unavailable"|"model_limit"|"context_limit"|"context_refresh"|"output_limit")) {
        snapshot.status = RunStatus::Ready;
        snapshot.waiting_reason = None;
    }
    snapshot.error = None;
    emit(transaction, snapshot, RunEventKind::ModelChanged,
        json!({"model":snapshot.spec.model,"reason":"user_configuration","command_id":update.command_id}))?;
    Ok(())
}
