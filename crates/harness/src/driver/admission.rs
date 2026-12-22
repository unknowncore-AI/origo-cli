//! Bind prepared native requests to their original Run revision before any
//! physical model call. A changed boundary is prepared again without a charge.
use crate::{
    budgets, domain_control,
    store::{emit, now},
    Harness, HarnessError, Result,
};
use aros_protocol::*;
use aros_storage::params;
use serde_json::{json, Value};
use uuid::Uuid;

impl Harness {
    #[cfg(test)]
    pub(crate) fn begin_attempt(&self, id: &str, revision: u64, pending: Option<String>, request: &Value, model: &ModelConfig) -> Result<Option<(String, String)>> {
        self.begin_attempt_prepared(id, revision, pending, request, model, &[], &budgets::RequestForecast::default())
    }

    pub(crate) fn begin_attempt_prepared(
        &self,
        id: &str,
        revision: u64,
        pending: Option<String>,
        request: &Value,
        model: &ModelConfig,
        prepared: &[crate::store::messages::PreparedMessage],
        forecast: &budgets::RequestForecast,
    ) -> Result<Option<(String, String)>> {
        // The request is already prepared. Encoding it has no mutable ledger
        // dependency; admission still checks control and shared budget below.
        let request_body = serde_json::to_string(request)?;
        self.inner.store.mutate_state(id,|transaction,snapshot| {
            domain_control::enforce(transaction,snapshot)?;
            if matches!(snapshot.status,RunStatus::Paused|RunStatus::Cancelling|RunStatus::Cancelled) {return Ok(None);}
            if snapshot.status != RunStatus::Running || snapshot.revision != revision { return Ok(None); }
            if pending.is_none() && transaction.query_row(crate::store::queries::HAS_INPUTS, [id], |row| row.get::<_,bool>(0))? {
                return Ok(None);
            }
            // Every physical attempt, including a retry of an existing Turn,
            // observes the Run cap. Unknown counters remain visible but cannot
            // permanently lock out the configured recovery policy.
            if let Some(limit)=snapshot.spec.budget.max_total_tokens {
                if budgets::run_usage(transaction,id)?.known_total_tokens>=limit {
                    snapshot.status=RunStatus::Waiting;snapshot.waiting_reason=Some("budget".into());
                    snapshot.error=Some(HarnessError::InvalidRequest("total token budget reached".into()).info());
                    emit(transaction,snapshot,RunEventKind::StatusChanged,json!({"status":snapshot.status,"waiting_reason":snapshot.waiting_reason,"error":snapshot.error}))?;
                    return Ok(None);
                }
            }
            if let Some(reason)=budgets::admission(transaction,id)? {
                snapshot.status=RunStatus::Waiting;snapshot.waiting_reason=Some("budget_group".into());
                snapshot.error=Some(HarnessError::InvalidRequest(reason).info());
                emit(transaction,snapshot,RunEventKind::StatusChanged,json!({"status":snapshot.status,"waiting_reason":snapshot.waiting_reason,"error":snapshot.error}))?;
                return Ok(None);
            }
            let group_limit = snapshot.spec.budget_group_id.as_deref()
                .map(|group| budgets::group_configuration(transaction, group).map(|config| config.max_total_tokens))
                .transpose()?.flatten();
            let working = snapshot.finalization.is_none() && pending.is_none();
            let last_work = pending.is_none() && snapshot.finalization.as_ref().is_some_and(|state|
                state.stage == RunFinalizationStage::LastWork && snapshot.turn_count < state.last_work_turn)
                && crate::output_continuation::unfinished_response(&snapshot.messages).is_none();
            let required = forecast.request_tokens.map(|request| {
                if working { request.saturating_add(forecast.remaining_closing_tokens.unwrap_or(0)) }
                else if last_work { forecast.last_work_and_answer_tokens.unwrap_or(request) }
                else { request }
            });
            let pressure = budgets::competing_pressure(transaction, snapshot, group_limit, required)?;
            if !pressure.is_empty() {
                if snapshot.spec.finalization.is_some() && required != forecast.request_tokens
                    && budgets::competing_pressure(transaction, snapshot, group_limit, forecast.request_tokens)?.is_empty()
                {
                    crate::finalization::budget_closing(transaction, snapshot, &pressure, forecast)?;
                    return Ok(None);
                }
                snapshot.status = RunStatus::Waiting;
                snapshot.waiting_reason = Some(if pressure.iter().any(|item| item["scope"] == "budget_group") { "budget_group" } else { "budget" }.into());
                snapshot.error = Some(ErrorInfo { code: "budget_headroom_reserved".into(),
                    message: "Available model allowance is reserved for in-flight requests and retained closing work.".into(),
                    retryable: true, details: [("token_budgets".into(), json!(pressure))].into() });
                emit(transaction, snapshot, RunEventKind::StatusChanged, json!({"status":snapshot.status,"waiting_reason":snapshot.waiting_reason,"error":snapshot.error}))?;
                return Ok(None);
            }
            let turn_id = pending.unwrap_or_else(||Uuid::new_v4().to_string());
            let exists:bool = transaction.query_row(crate::store::queries::TURN_EXISTS,[&turn_id],|row|row.get(0))?;
            if !exists {
                if snapshot.spec.budget.max_turns.is_some_and(|limit| snapshot.turn_count >= limit) {
                    snapshot.status=RunStatus::Waiting;snapshot.waiting_reason=Some("budget".into());
                    snapshot.error=Some(HarnessError::InvalidRequest("maximum model turns reached".into()).info());
                    emit(transaction,snapshot,RunEventKind::StatusChanged,json!({"status":snapshot.status,"waiting_reason":snapshot.waiting_reason,"error":snapshot.error}))?;
                    return Ok(None);
                }
                if !crate::finalization::admit_turn(transaction, snapshot)? {return Ok(None);}
                snapshot.turn_count += 1;
                transaction.execute(crate::store::queries::INSERT_TURN,params![turn_id,id,snapshot.turn_count,request_body])?;
            } else { transaction.execute(crate::store::queries::REQUEST_TURN,[&turn_id])?; }
            crate::store::messages::upsert(transaction, id, prepared)?;
            let attempt_id=Uuid::new_v4().to_string();
            transaction.execute(crate::store::queries::INSERT_ATTEMPT,params![attempt_id,turn_id,now(),request_body])?;
            transaction.execute(crate::store::queries::INSERT_ATTEMPT_MODEL,params![attempt_id,serde_json::to_string(model)?])?;
            snapshot.waiting_reason = None;
            transaction.execute(crate::store::queries::INSERT_ATTEMPT_USAGE,params![attempt_id,id])?;
            let allocated = budgets::retain_reservation(transaction, snapshot, model, &attempt_id, forecast, group_limit)?;
            emit(transaction,snapshot,RunEventKind::TurnStarted,json!({"turn_id":turn_id,"attempt_id":attempt_id,"turn_count":snapshot.turn_count,"model":model,"finalization":snapshot.finalization,
                "budget_forecast":{"request_tokens":forecast.request_tokens,"remaining_closing_tokens":forecast.remaining_closing_tokens,"allocated_closing_tokens":allocated}}))?;
            Ok(Some((turn_id,attempt_id)))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ModelClient;
    use aros_execution::LocalExecutor;
    use std::sync::Arc;

    #[test]
    fn late_human_input_and_model_changes_reprepare_before_creating_an_attempt() {
        let root = tempfile::tempdir().unwrap();
        let executor = Arc::new(
            LocalExecutor::open(root.path().join("workspace"), root.path().join("execution"))
                .unwrap(),
        );
        let harness = Harness::open(root.path().join("harness.sqlite"), executor.clone()).unwrap();
        harness
            .submit_run(RunSpec {
                run_id: "admission".into(),
                scope: Scope {
                    user_id: "owner".into(),
                    workspace_id: "research".into(),
                    ..Default::default()
                },
                model: ModelConfig {
                    base_url: "http://127.0.0.1:9/v1".into(),
                    model: "original".into(),
                    ..Default::default()
                },
                messages: vec![Message::text(
                    "goal",
                    MessageRole::User,
                    "Original question",
                )],
                workspace_root: executor.workspace().root().to_string_lossy().into(),
                ..Default::default()
            })
            .unwrap();
        assert!(!harness.should_stop("admission").unwrap());
        let before = harness.get_run("admission").unwrap();
        let body = ModelClient::request_body(&before.spec, &before.messages).unwrap();
        harness
            .send_input(
                "admission",
                Message::text(
                    "correction",
                    MessageRole::User,
                    "Use the corrected question",
                ),
            )
            .unwrap();
        assert!(harness
            .begin_attempt(
                "admission",
                before.revision,
                None,
                &body,
                &before.spec.model
            )
            .unwrap()
            .is_none());
        let after = harness.get_run("admission").unwrap();
        assert!(harness
            .begin_attempt("admission", after.revision, None, &body, &after.spec.model)
            .unwrap()
            .is_none());
        assert_eq!(harness.get_run("admission").unwrap().turn_count, 0);
        harness.apply_inputs("admission").unwrap();
        let prepared = harness.get_run("admission").unwrap();
        let body = ModelClient::request_body(&prepared.spec, &prepared.messages).unwrap();
        assert!(body.to_string().contains("Use the corrected question"));

        let paused = harness.pause("admission").unwrap();
        let mut model = paused.spec.model.clone();
        model.model = "chosen-later".into();
        harness
            .update_model_command(
                "admission",
                ModelUpdateRequest {
                    command_id: "late-model".into(),
                    model,
                    fallback_models: vec![],
                    expected_revision: Some(paused.revision),
                },
            )
            .unwrap();
        harness.resume("admission").unwrap();
        assert!(!harness.should_stop("admission").unwrap());
        assert!(harness
            .begin_attempt(
                "admission",
                prepared.revision,
                None,
                &body,
                &prepared.spec.model
            )
            .unwrap()
            .is_none());
        let current = harness.get_run("admission").unwrap();
        assert_eq!(current.turn_count, 0);
        let body = ModelClient::request_body(&current.spec, &current.messages).unwrap();
        assert_eq!(body["model"], "chosen-later");
        let (turn, attempt) = harness
            .begin_attempt(
                "admission",
                current.revision,
                None,
                &body,
                &current.spec.model,
            )
            .unwrap()
            .unwrap();
        assert_eq!(harness.get_run("admission").unwrap().turn_count, 1);

        // A physical retry belongs to this admitted Turn. A newer human message
        // stays queued until that attempt settles instead of rewriting it.
        harness
            .record_attempt_error(
                "admission",
                &turn,
                &attempt,
                &HarnessError::Provider("temporary interruption".into()),
                "failed",
            )
            .unwrap();
        harness
            .send_input(
                "admission",
                Message::text("next", MessageRole::User, "For the next turn"),
            )
            .unwrap();
        let retry = harness.get_run("admission").unwrap();
        let (pending, request) = harness.pending_turn("admission").unwrap().unwrap();
        assert_eq!(pending, turn);
        assert!(!request.to_string().contains("For the next turn"));
        let (retried, _) = harness
            .begin_attempt(
                "admission",
                retry.revision,
                Some(pending),
                &request,
                &retry.spec.model,
            )
            .unwrap()
            .unwrap();
        assert_eq!(retried, turn);
        assert_eq!(harness.get_run("admission").unwrap().turn_count, 1);
    }

    #[test]
    fn budget_updates_win_over_stale_observations_and_apply_at_physical_admission() {
        let root = tempfile::tempdir().unwrap();
        let executor = Arc::new(LocalExecutor::open(root.path().join("workspace"), root.path().join("execution")).unwrap());
        let harness = Harness::open(root.path().join("harness.sqlite"), executor.clone()).unwrap();
        harness.submit_run(RunSpec {
            run_id: "budget-boundary".into(),
            scope: Scope { user_id: "owner".into(), workspace_id: "research".into(), ..Default::default() },
            model: ModelConfig { base_url: "http://127.0.0.1:9/v1".into(), model: "model".into(), ..Default::default() },
            budget: RunBudget { max_turns: Some(1), ..Default::default() },
            messages: vec![Message::text("goal", MessageRole::User, "Continue the research")],
            workspace_root: executor.workspace().root().to_string_lossy().into(),
            ..Default::default()
        }).unwrap();
        assert!(!harness.should_stop("budget-boundary").unwrap());
        let before = harness.get_run("budget-boundary").unwrap();
        let body = ModelClient::request_body(&before.spec, &before.messages).unwrap();
        let (turn, attempt) = harness.begin_attempt("budget-boundary", before.revision, None, &body, &before.spec.model).unwrap().unwrap();
        harness.commit_reply("budget-boundary", &turn, &attempt, &crate::model::ModelReply {
            raw: json!({"message":"intermediate result"}),
            message: Message::text("result", MessageRole::Assistant, "An intermediate result"),
            usage: Usage::default(), finish_reason: "stop".into(),
        }).unwrap();
        let old_limit = harness.get_run("budget-boundary").unwrap();
        assert_eq!(old_limit.turn_count, 1);
        let paused = harness.pause("budget-boundary").unwrap();
        harness.update_budget_command("budget-boundary", BudgetUpdateRequest {
            command_id: "increase".into(), budget: RunBudgetPatch { max_turns: Some(Some(2)), ..Default::default() },
            expected_revision: Some(paused.revision),
        }).unwrap();
        harness.resume("budget-boundary").unwrap();
        assert!(!harness.should_stop("budget-boundary").unwrap());
        assert!(harness.budget_allows_turn(&old_limit).unwrap());
        let raised = harness.get_run("budget-boundary").unwrap();
        assert_eq!(raised.status, RunStatus::Running);
        let body = ModelClient::request_body(&raised.spec, &raised.messages).unwrap();
        let (turn, attempt) = harness.begin_attempt("budget-boundary", raised.revision, None, &body, &raised.spec.model).unwrap().unwrap();
        harness.commit_reply("budget-boundary", &turn, &attempt, &crate::model::ModelReply {
            raw: json!({"message":"second result"}),
            message: Message::text("result-2", MessageRole::Assistant, "Another intermediate result"),
            usage: Usage::default(), finish_reason: "stop".into(),
        }).unwrap();
        // Admission independently respects the current cap, including a Run
        // which reached it while waiting for a model slot.
        let capped = harness.get_run("budget-boundary").unwrap();
        let body = ModelClient::request_body(&capped.spec, &capped.messages).unwrap();
        assert!(harness.begin_attempt("budget-boundary", capped.revision, None, &body, &capped.spec.model).unwrap().is_none());
        let retained = harness.get_run("budget-boundary").unwrap();
        assert_eq!(retained.turn_count, 2);
        assert_eq!(retained.waiting_reason.as_deref(), Some("budget"));
        assert_eq!(retained.messages.len(), 3);
    }

}
