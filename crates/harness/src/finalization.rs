//! Owner-directed closing within a Run's existing model and tool ledgers.
//! The policy supplies domain instructions; this module only bounds admission.
use crate::{
    budgets, context_pressure, domain_control, store::emit, Harness, HarnessError, Result,
};
use aros_protocol::*;
use aros_storage::{Connection, Transaction};
use serde_json::{json, Value};

enum Boundary {
    LastWork,
    Finalizing,
    Exhausted,
}

fn boundary(snapshot: &RunSnapshot) -> Option<Boundary> {
    let policy = snapshot.spec.finalization.as_ref()?;
    if snapshot.status != RunStatus::Running {
        return None;
    }
    match &snapshot.finalization {
        Some(state) if state.stage == RunFinalizationStage::Finalizing => {
            (state.final_turns_started >= policy.final_turns).then_some(Boundary::Exhausted)
        }
        Some(state) => {
            (snapshot.turn_count >= state.last_work_turn).then_some(Boundary::Finalizing)
        }
        None => snapshot.spec.budget.max_turns
            .filter(|limit| limit.saturating_sub(snapshot.turn_count) <= policy.final_turns.saturating_add(1))
            .map(|_| Boundary::LastWork),
    }
}

fn last_work(snapshot: &RunSnapshot, reason: &str) -> Result<RunFinalizationState> {
    Ok(RunFinalizationState {
        stage: RunFinalizationStage::LastWork,
        reason: reason.into(),
        last_work_turn: snapshot
            .turn_count
            .checked_add(1)
            .ok_or_else(|| HarnessError::Conflict("logical turn ordinal is exhausted".into()))?,
        final_turns_started: 0,
    })
}

fn closing_state(snapshot: &RunSnapshot, reason: &str, pressure: &[Value], forecast: &budgets::RequestForecast) -> Result<RunFinalizationState> {
    let answer_now = forecast.last_work_and_answer_tokens.is_some_and(|required|
        pressure.iter().any(|budget| budget["remaining_tokens_upper_bound"].as_u64()
            .is_some_and(|remaining| remaining < required)));
    if answer_now {
        return Ok(RunFinalizationState {
            stage: RunFinalizationStage::Finalizing,
            reason: reason.into(),
            last_work_turn: snapshot.turn_count,
            final_turns_started: 0,
        });
    }
    last_work(snapshot, reason)
}

pub(crate) fn budget_closing(transaction: &Transaction<'_>, snapshot: &mut RunSnapshot, pressure: &[Value], forecast: &budgets::RequestForecast) -> Result<()> {
    snapshot.finalization = Some(closing_state(snapshot, "token_budget", pressure, forecast)?);
    emit(transaction, snapshot, RunEventKind::StatusChanged,
        json!({"status":snapshot.status,"finalization":snapshot.finalization,"token_budgets":pressure,
            "estimated_closing_tokens":forecast.closing_tokens,
            "last_work_and_answer_tokens":forecast.last_work_and_answer_tokens,"basis":"shared_admission_reservations"}))
}

fn exhausted(transaction: &Transaction<'_>, snapshot: &mut RunSnapshot) -> Result<()> {
    snapshot.status = RunStatus::Failed;
    snapshot.pending_model_update = None;
    snapshot.waiting_reason = None;
    snapshot.error = Some(ErrorInfo {
        code: "finalization_exhausted".into(),
        message: "The final-response turns ended without a final answer; the Run owner must decide how to continue.".into(),
        retryable: false,
        details: [("finalization".into(), json!(snapshot.finalization))].into(),
    });
    emit(
        transaction,
        snapshot,
        RunEventKind::StatusChanged,
        json!({
            "status":snapshot.status, "error":snapshot.error, "finalization":snapshot.finalization,
        }),
    )
}

impl Harness {
    /// Called only after the previous Turn's tools and input have settled, with
    /// no pending retry and no natural final answer. A last working reply may
    /// therefore finish normally or execute all its requested tools first.
    pub(crate) fn finalization_boundary(&self, snapshot: crate::store::RunState) -> Result<crate::store::RunState> {
        if boundary(&snapshot).is_none() {
            return Ok(snapshot);
        }
        self.inner
            .store
            .mutate_state(&snapshot.spec.run_id, |transaction, current| {
                domain_control::enforce(transaction, current)?;
                // A response segment did not finish the last working batch or
                // the current final answer. The driver still checks actual
                // model-turn, token and context limits before its continuation.
                if current.finalization.is_some()
                    && crate::output_continuation::pending(transaction, &current.spec.run_id)?
                {
                    return Ok(current.clone());
                }
                match boundary(current) {
                    Some(Boundary::LastWork) => {
                        current.finalization = Some(last_work(current, "turn_budget")?)
                    }
                    Some(Boundary::Finalizing) => {
                        current.finalization.as_mut().expect("phase exists").stage =
                            RunFinalizationStage::Finalizing;
                    }
                    Some(Boundary::Exhausted) => {
                        exhausted(transaction, current)?;
                        return Ok(current.clone());
                    }
                    None => return Ok(current.clone()),
                }
                emit(
                    transaction,
                    current,
                    RunEventKind::StatusChanged,
                    json!({
                        "status":current.status, "finalization":current.finalization,
                    }),
                )?;
                Ok(current.clone())
            })
    }

    /// Request growth is calibrated to this selected route's reported usage.
    /// Context and token allowances are independent: a model with no declared
    /// context capacity can still close before a Run/shared token cap.
    pub(crate) fn request_finalization(
        &self,
        snapshot: &mut RunSnapshot,
        model: &ModelConfig,
        estimate: Option<&context_pressure::ContextEstimate>,
    ) -> Result<bool> {
        let Some(policy) = snapshot
            .spec
            .finalization
            .as_ref()
            .filter(|_| snapshot.finalization.as_ref().is_none_or(|state| {
                state.stage == RunFinalizationStage::LastWork
                    && snapshot.turn_count < state.last_work_turn
                    && crate::output_continuation::unfinished_response(&snapshot.messages).is_none()
            }))
        else {
            return Ok(false);
        };
        let Some(estimate) = estimate else {
            return Ok(false);
        };
        let window = model.context_window.filter(|n| *n > 0);
        let reserve = context_pressure::output_reserve(model, estimate.observed_output);
        let context = closing_context(snapshot, model, estimate.estimated_input, reserve.map(|(tokens, _)| tokens));
        // A short tool request does not forecast a complete final response.
        // Use the owner's closing headroom, bounded by this route's output
        // allowance, for final replies. A very large model ceiling alone must
        // not end useful work. Earlier response segments also become input to
        // later closing requests. Missing usage keeps this forecast unknown.
        let output = estimate.observed_output;
        let closing_output = output.map(|observed| observed.max(
            reserve.map(|(tokens, _)| tokens.min(policy.context_reserve_tokens)).unwrap_or(observed)));
        let forecast = budgets::request_forecast(snapshot, model, Some(estimate), false, false);
        let required = forecast.closing_tokens;
        let budgets = if let Some(required) = required {
            let mut reader = self.inner.store.reader()?;
            let connection = reader.snapshot_transaction()?;
            let pressure = closing_budget_pressure(&connection, snapshot, required)?;
            connection.commit()?;
            pressure
        } else {
            Vec::new()
        };
        if context.is_none() && budgets.is_empty() {
            return Ok(false);
        }
        let entered =
            self.inner
                .store
                .mutate_state(&snapshot.spec.run_id, |transaction, current| {
                    domain_control::enforce(transaction, current)?;
                    if current.status != RunStatus::Running
                        || current.revision != snapshot.revision
                        || current.finalization != snapshot.finalization
                        || current.context_version != snapshot.context_version
                        || current.turn_count != snapshot.turn_count
                        || current.model_index != snapshot.model_index
                    {
                        return Ok(None);
                    }
                    // Shared allowances can change while a Run is active.
                    // Recheck under the phase transaction before irrevocably
                    // closing work because of an older budget observation.
                    let budgets = required.map(|required| closing_budget_pressure(transaction, current, required))
                        .transpose()?.unwrap_or_default();
                    let context = closing_context(current, model, estimate.estimated_input, reserve.map(|(tokens, _)| tokens));
                    if context.is_none() && budgets.is_empty() {
                        return Ok(None);
                    }
                    let reason = if budgets.is_empty() { context.expect("context threshold reached").0 } else { "token_budget" };
                    let finalization = closing_state(current, reason, &budgets, &forecast)?;
                    if current.finalization.is_some() && finalization.stage == RunFinalizationStage::LastWork {
                        return Ok(None);
                    }
                    current.finalization = Some(finalization);
                    emit(
                        transaction,
                        current,
                        RunEventKind::StatusChanged,
                        json!({
                            "status":current.status, "finalization":current.finalization,
                            "context_window":window, "observed_input_tokens":estimate.observed_input,
                            "observed_output_tokens":estimate.observed_output,
                            "estimated_input_tokens":estimate.estimated_input, "reserved_output_tokens":reserve.map(|(tokens, _)| tokens),
                            "reserved_output_basis":reserve.map(|(_, basis)| basis),
                            "context_reserve_tokens":policy.context_reserve_tokens,
                            "target_input_tokens":current.spec.context_policy.as_ref().map(|policy| policy.target_input_tokens),
                            "closing_input_threshold_tokens":context.map(|(_, threshold)| threshold),
                            "estimated_output_tokens":output, "closing_output_reserve_tokens":closing_output,
                            "estimated_closing_tokens":required,
                            "last_work_and_answer_tokens":forecast.last_work_and_answer_tokens,
                            "token_budgets":budgets,
                            "basis":"observed_usage_and_request_growth",
                        }),
                    )?;
                    Ok(Some((current.finalization.clone(), current.revision, current.last_event_seq, current.updated_at.clone())))
                })?;
        if let Some((finalization, revision, last_event_seq, updated_at)) = entered {
            snapshot.finalization = finalization;
            snapshot.revision = revision;
            snapshot.last_event_seq = last_event_seq;
            snapshot.updated_at = updated_at;
            Ok(true)
        } else {
            // The prepared body still belongs to its original revision. A
            // concurrent control change must not bless it with a newer one.
            Ok(false)
        }
    }
}

// Both thresholds use the actual selected route and the owner's current policy.
// The working target can close only Runs explicitly designated for that purpose.
fn closing_context(snapshot: &RunSnapshot, model: &ModelConfig, input: u64, reserve: Option<u64>) -> Option<(&'static str, u64)> {
    let policy = snapshot.spec.finalization.as_ref()?;
    let capacity = model.context_window.filter(|window| *window > 0).map(|window|
        ("context_capacity", window.saturating_sub(reserve.unwrap_or(0))
            .saturating_sub(policy.context_reserve_tokens)));
    let working = snapshot.spec.context_policy.as_ref().filter(|_| policy.close_at_working_target)
        .map(|working| ("working_context", working.target_input_tokens.saturating_sub(policy.context_reserve_tokens)));
    capacity.into_iter().chain(working).filter(|(_, threshold)| input >= *threshold)
        .min_by_key(|(_, threshold)| *threshold)
}

fn closing_budget_pressure(
    connection: &Connection,
    snapshot: &RunSnapshot,
    required: u64,
) -> Result<Vec<Value>> {
    budgets::reservation_pressure(connection, snapshot, required)
}

/// Record a final slot in the same transaction that inserts a new logical
/// Turn. Physical attempts of an existing Turn never pass through this gate.
pub(crate) fn admit_turn(
    transaction: &Transaction<'_>,
    snapshot: &mut RunSnapshot,
) -> Result<bool> {
    let Some(state) = snapshot
        .finalization
        .as_mut()
        .filter(|state| state.stage == RunFinalizationStage::Finalizing)
    else {
        return Ok(true);
    };
    // Continuation uses a real new model Turn, but retains this final-response
    // opportunity. Physical retries still use the existing logical Turn.
    if crate::output_continuation::pending(transaction, &snapshot.spec.run_id)? {
        return Ok(true);
    }
    let policy = snapshot.spec.finalization.as_ref().ok_or_else(|| {
        HarnessError::Conflict("finalization state is missing its Run policy".into())
    })?;
    if state.final_turns_started >= policy.final_turns {
        exhausted(transaction, snapshot)?;
        return Ok(false);
    }
    state.final_turns_started += 1;
    Ok(true)
}

/// Admitted instructions remain in native context. The durable phase also
/// supplies the current instruction after an explicit context replacement.
pub(crate) fn instruction(snapshot: &RunSnapshot) -> Option<Message> {
    // The existing answer already follows its closing instruction. A truncated
    // segment needs only its suffix, not another request for a complete answer.
    if crate::output_continuation::unfinished_response(&snapshot.messages).is_some() {
        return None;
    }
    let state = snapshot.finalization.as_ref()?;
    let policy = snapshot.spec.finalization.as_ref()?;
    // A failed attempt already admitted its trailing instruction. Route
    // fallback and explicit model changes must reuse that native prefix;
    // a request-only duplicate would disappear after the next response.
    if snapshot.messages.last().is_some_and(|message| {
        message.role == MessageRole::User
            && message.provider_extensions.get("aros").is_some_and(|value| {
                value["observation"] == "run_finalization"
                    && value["stage"].as_str() == Some(state.stage.as_str())
            })
    }) {
        return None;
    }
    let text = match state.stage {
        RunFinalizationStage::LastWork => &policy.last_work_instructions,
        RunFinalizationStage::Finalizing => &policy.final_response_instructions,
    };
    Some(Message {
        message_id: format!(
            "runtime-finalization:{}:{}:{}",
            snapshot.spec.run_id,
            state.stage.as_str(),
            snapshot.turn_count.saturating_add(1)
        ),
        role: MessageRole::User,
        content: vec![ContentBlock::Text {
            text: format!("Run finalization ({})\n{text}", state.stage.as_str()),
        }],
        provider_extensions: [(
            "aros".into(),
            json!({"observation":"run_finalization","stage":state.stage}),
        )]
        .into(),
        ..Default::default()
    })
}

pub(crate) fn closed_tool(call: &ToolCall) -> ToolResult {
    let error = ErrorInfo {
        code: "tool_phase_closed".into(),
        message: "The Run is finalizing. This new tool call was not executed; use the existing results to produce the final response.".into(),
        retryable: false,
        ..Default::default()
    };
    ToolResult {
        tool_call_id: call.tool_call_id.clone(),
        is_error: true,
        content: vec![ContentBlock::Text {
            text: json!({"error":error}).to_string(),
        }],
        ..Default::default()
    }
}
