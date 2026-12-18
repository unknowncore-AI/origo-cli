//! Exact persisted provider bodies for an individual physical model attempt.
use crate::store::{emit, terminal};
use crate::{
    check_revision, existing_command, record_command, validate_id, Harness, HarnessError, Result,
};
use aros_protocol::{
    ControlRequest, ErrorInfo, ModelAttemptRecord, RunEventKind, RunSnapshot, RunStatus,
};
use aros_storage::{params, OptionalExtension, Sql, Transaction};
use serde_json::{json, Value};

const READ: Sql<'static> = Sql::new(
    "read_model_attempt",
    "SELECT a.turn_id,a.status,a.started_at,a.finished_at,a.request,a.response,a.error,m.config \
     FROM model_attempts a JOIN turns t ON t.turn_id=a.turn_id \
     LEFT JOIN attempt_models m ON m.attempt_id=a.attempt_id \
     WHERE t.run_id=?1 AND a.attempt_id=?2",
    "SELECT a.turn_id,a.status,a.started_at,a.finished_at,a.request,a.response,a.error,m.config \
     FROM model_attempts a JOIN turns t ON t.turn_id=a.turn_id \
     LEFT JOIN attempt_models m ON m.attempt_id=a.attempt_id \
     WHERE t.run_id=$1 AND a.attempt_id=$2",
);

const OWNED_STATUS: Sql<'static> = Sql::new(
    "owned_model_attempt_status",
    "SELECT a.status,t.status FROM model_attempts a JOIN turns t ON t.turn_id=a.turn_id WHERE t.run_id=?1 AND a.attempt_id=?2",
    "SELECT a.status,t.status FROM model_attempts a JOIN turns t ON t.turn_id=a.turn_id WHERE t.run_id=$1 AND a.attempt_id=$2",
);

const SET_ERROR: Sql<'static> = Sql::new(
    "model_attempt_control_error",
    "UPDATE model_attempts SET error=?2 WHERE attempt_id=?1",
    "UPDATE model_attempts SET error=$2 WHERE attempt_id=$1",
);

const INTERRUPT_REQUESTED: Sql<'static> = Sql::new(
    "model_attempt_interrupt_requested",
    "SELECT EXISTS(SELECT 1 FROM model_attempts WHERE attempt_id=?1 AND status='requesting' AND json_extract(error,'$.code')='model_attempt_interrupt_requested')",
    "SELECT EXISTS(SELECT 1 FROM model_attempts WHERE attempt_id=$1 AND status='requesting' AND error::jsonb->>'code'='model_attempt_interrupt_requested')",
);

pub(super) const HAS_PENDING_INTERRUPT: Sql<'static> = Sql::new(
    "run_pending_model_attempt_interrupt",
    "SELECT EXISTS(SELECT 1 FROM model_attempts a JOIN turns t ON t.turn_id=a.turn_id WHERE t.run_id=?1 AND a.status='requesting' AND json_extract(a.error,'$.code')='model_attempt_interrupt_requested')",
    "SELECT EXISTS(SELECT 1 FROM model_attempts a JOIN turns t ON t.turn_id=a.turn_id WHERE t.run_id=$1 AND a.status='requesting' AND a.error::jsonb->>'code'='model_attempt_interrupt_requested')",
);

pub(super) fn interruption_info(attempt_id: &str, status: &str) -> ErrorInfo {
    ErrorInfo {
        code: "model_attempt_interrupted".into(),
        message: match status {
            "requesting" => "Stopping the current model request and saving received output. This Run stays paused; existing jobs are unchanged.",
            "completed" => "The model reply completed before interruption. Its response is saved; this Run stays paused and existing jobs are unchanged.",
            "failed" => "The model request failed before interruption finished. Its output and error are saved; this Run stays paused and existing jobs are unchanged.",
            _ => "The current model request was interrupted. Received output and reported usage are saved; existing jobs are unchanged. Continue this Run when ready.",
        }.into(),
        retryable: false,
        details: [
            ("attempt_id".into(), json!(attempt_id)),
            ("attempt_status".into(), json!(status)),
        ].into(),
    }
}

pub(super) fn settle_interrupt(
    tx: &Transaction<'_>,
    snapshot: &mut RunSnapshot,
    attempt_id: &str,
    status: &str,
) -> Result<bool> {
    if !tx.query_row(INTERRUPT_REQUESTED, [attempt_id], |row| {
        row.get::<_, bool>(0)
    })? {
        return Ok(false);
    }
    let error = interruption_info(attempt_id, status);
    if status == "interrupted" {
        tx.execute(
            SET_ERROR,
            params![attempt_id, serde_json::to_string(&error)?],
        )?;
    }
    if snapshot.status == RunStatus::Paused
        && snapshot.error.as_ref().is_some_and(|previous| {
            previous.code == "model_attempt_interrupted"
                && previous.details.get("attempt_id").and_then(Value::as_str) == Some(attempt_id)
        })
    {
        snapshot.error = Some(error);
        emit(
            tx,
            snapshot,
            RunEventKind::StatusChanged,
            json!({"status":snapshot.status,"waiting_reason":snapshot.waiting_reason,"error":snapshot.error}),
        )?;
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ModelClient, ModelReply};
    use aros_execution::LocalExecutor;
    use aros_protocol::{
        DomainKind, DomainRef, Message, MessageRole, ModelConfig, ModelUpdateRequest, RunSpec,
        Scope, Usage,
    };
    use std::sync::Arc;

    #[test]
    fn interruption_settles_real_outcome_and_preserves_explicit_resume_after_restart() {
        for outcome in ["completed", "failed", "interrupted"] {
            let root = tempfile::tempdir().unwrap();
            let executor = Arc::new(
                LocalExecutor::open(root.path().join("workspace"), root.path().join("execution"))
                    .unwrap(),
            );
            let path = root.path().join("harness.sqlite");
            let harness = Harness::open(&path, executor.clone()).unwrap();
            harness
                .submit_run(RunSpec {
                    run_id: "run".into(),
                    workspace_root: executor.workspace().root().to_string_lossy().into(),
                    scope: Scope {
                        user_id: "owner".into(),
                        workspace_id: "research".into(),
                        ..Default::default()
                    },
                    domain: DomainRef {
                        kind: DomainKind::ResearchStep,
                        session_id: Some("session".into()),
                        loop_id: Some("loop".into()),
                        step_id: Some("step".into()),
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
                        "Continue the original research",
                    )],
                    ..Default::default()
                })
                .unwrap();
            assert!(!harness.should_stop("run").unwrap());
            let before = harness.get_run("run").unwrap();
            let request = ModelClient::request_body(&before.spec, &before.messages).unwrap();
            let (turn, attempt) = harness
                .begin_attempt("run", before.revision, None, &request, &before.spec.model)
                .unwrap()
                .unwrap();
            harness.inner.store.append_model_delta("run", json!({"turn_id":turn,"attempt_id":attempt,
                "event_type":"message","data":{"choices":[],"usage":{"prompt_tokens":2,"completion_tokens":3,"total_tokens":5}}})).unwrap();
            let command = ControlRequest {
                command_id: "interrupt".into(),
                expected_revision: None,
            };
            let accepted = harness
                .interrupt_model_attempt("run", &attempt, command.clone())
                .unwrap();
            let mut invalid = before.spec.model.clone();
            invalid.provider = "unsupported-fixture".into();
            harness
                .update_model_command(
                    "run",
                    ModelUpdateRequest {
                        command_id: "queue-invalid-model".into(),
                        model: invalid,
                        ..Default::default()
                    },
                )
                .unwrap();
            assert_eq!(
                harness
                    .run_control_state("run")
                    .unwrap()
                    .active_attempt_id
                    .as_deref(),
                Some(attempt.as_str())
            );
            assert!(matches!(
                harness.resume("run"),
                Err(HarnessError::Conflict(_))
            ));
            assert_eq!(
                harness
                    .interrupt_model_attempt("run", &attempt, command.clone())
                    .unwrap(),
                accepted
            );
            match outcome {
                "completed" => {
                    harness.commit_reply("run", &turn, &attempt, &ModelReply {
                        raw: json!({"choices":[{"message":{"role":"assistant","content":"Complete authored answer"},"finish_reason":"stop"}]}),
                        message: Message::text("answer", MessageRole::Assistant, "Complete authored answer"),
                        usage: Usage { input_tokens: Some(2), output_tokens: Some(3), total_tokens: Some(5) },
                        finish_reason: "stop".into(),
                    }).unwrap();
                    assert!(harness.pending_turn("run").unwrap().is_none());
                }
                "failed" => {
                    let failure = HarnessError::Provider("Provider closed the connection".into());
                    harness
                        .record_attempt_error("run", &turn, &attempt, &failure, "failed")
                        .unwrap();
                    assert_eq!(
                        harness.read_model_attempt("run", &attempt).unwrap().error,
                        json!(failure.info())
                    );
                }
                _ => (),
            }
            drop(harness);
            let harness = Harness::open(&path, executor.clone()).unwrap();
            harness.recover().unwrap();
            let retained = harness.get_run("run").unwrap();
            assert_eq!(retained.status, RunStatus::Paused);
            assert_eq!(
                retained.waiting_reason.as_deref(),
                Some("model_attempt_interrupted")
            );
            assert_eq!(
                retained.error.as_ref().unwrap().details["attempt_status"],
                outcome
            );
            assert_eq!(retained.spec.domain, before.spec.domain);
            assert_eq!(retained.turn_count, 1);
            let settled = harness.read_model_attempt("run", &attempt).unwrap();
            assert_eq!(settled.status, outcome);
            assert_eq!(settled.request, request);
            assert_eq!(
                harness.run_control_state("run").unwrap().active_attempt_id,
                None
            );
            assert_eq!(
                harness.run_usage_summary("run").unwrap().known_total_tokens,
                5
            );
            assert_eq!(
                harness
                    .interrupt_model_attempt("run", &attempt, command)
                    .unwrap(),
                accepted
            );
            if outcome == "completed" {
                assert!(settled
                    .response
                    .to_string()
                    .contains("Complete authored answer"));
                assert!(settled.error.is_null());
                assert_eq!(
                    retained.messages.last().unwrap().content,
                    Message::text("", MessageRole::Assistant, "Complete authored answer").content
                );
            } else {
                assert_eq!(
                    harness.pending_turn("run").unwrap().unwrap(),
                    (turn, request)
                );
            }
            assert!(!harness.apply_pending_model_update("run").unwrap());
            let configuration = harness.run_control_state("run").unwrap();
            assert_eq!(configuration.status, RunStatus::Paused);
            assert_eq!(
                configuration.waiting_reason.as_deref(),
                Some("model_attempt_interrupted")
            );
            assert_ne!(
                configuration.error.unwrap().code,
                "model_attempt_interrupted"
            );
            let mut selected = before.spec.model;
            selected.model = "replacement".into();
            harness
                .update_model_command(
                    "run",
                    ModelUpdateRequest {
                        command_id: "replace-model".into(),
                        model: selected,
                        ..Default::default()
                    },
                )
                .unwrap();
            let state = harness.run_control_state("run").unwrap();
            assert_eq!(state.status, RunStatus::Paused);
            assert_eq!(
                state.waiting_reason.as_deref(),
                Some("model_attempt_interrupted")
            );
            assert!(state.error.is_none());
            assert_eq!(harness.resume("run").unwrap().status, RunStatus::Ready);
            assert!(!harness.should_stop("run").unwrap());
            let resumed = harness.get_run("run").unwrap();
            let pending = harness.pending_turn("run").unwrap().map(|(turn, _)| turn);
            let body = ModelClient::request_body(&resumed.spec, &resumed.messages).unwrap();
            let (_, next_attempt) = harness
                .begin_attempt("run", resumed.revision, pending, &body, &resumed.spec.model)
                .unwrap()
                .unwrap();
            let replay = harness
                .interrupt_model_attempt(
                    "run",
                    &attempt,
                    ControlRequest {
                        command_id: "interrupt".into(),
                        expected_revision: None,
                    },
                )
                .unwrap();
            assert_eq!(replay, accepted);
            let state = harness.run_control_state("run").unwrap();
            assert_eq!(state.status, RunStatus::Running);
            assert_eq!(state.active_attempt_id, Some(next_attempt));
        }
    }
}

impl Harness {
    pub fn interrupt_model_attempt(
        &self,
        run_id: &str,
        attempt_id: &str,
        request: ControlRequest,
    ) -> Result<RunSnapshot> {
        validate_id(&request.command_id, "command_id")?;
        validate_id(attempt_id, "attempt_id")?;
        let value = json!({"op":"interrupt_model_attempt","run_id":run_id,"attempt_id":attempt_id,"request":request});
        self.inner.store.mutate(run_id, |tx, snapshot| {
            if let Some(previous) = existing_command(tx, &request.command_id, &value)? {
                return Ok(previous);
            }
            let (attempt_status, turn_status): (String, String) = tx.query_row(
                OWNED_STATUS, [run_id, attempt_id], |row| Ok((row.get(0)?, row.get(1)?)),
            ).optional()?.ok_or_else(|| HarnessError::NotFound(format!("{run_id}/attempts/{attempt_id}")))?;
            check_revision(snapshot, request.expected_revision)?;
            if terminal(&snapshot.status) || snapshot.status == RunStatus::Cancelling
                || attempt_status != "requesting" || turn_status != "requesting"
            {
                return Err(HarnessError::Conflict("The selected model request is no longer active".into()));
            }
            let mut intent = interruption_info(attempt_id, "requesting");
            intent.code = "model_attempt_interrupt_requested".into();
            tx.execute(SET_ERROR, params![attempt_id, serde_json::to_string(&intent)?])?;
            snapshot.status = RunStatus::Paused;
            snapshot.waiting_reason = Some("model_attempt_interrupted".into());
            snapshot.error = Some(interruption_info(attempt_id, "requesting"));
            emit(tx, snapshot, RunEventKind::StatusChanged,
                json!({"status":snapshot.status,"waiting_reason":snapshot.waiting_reason,"error":snapshot.error,"command_id":request.command_id}))?;
            record_command(tx, &request.command_id, &value, snapshot)?;
            Ok(snapshot.clone())
        })
    }

    pub(super) fn model_attempt_interrupt_requested(&self, attempt_id: &str) -> Result<bool> {
        Ok(self
            .inner
            .store
            .reader()?
            .query_row(INTERRUPT_REQUESTED, [attempt_id], |row| row.get(0))?)
    }

    pub fn read_model_attempt(&self, run_id: &str, attempt_id: &str) -> Result<ModelAttemptRecord> {
        let row = self
            .inner
            .store
            .reader()?
            .query(READ, [run_id, attempt_id])?
            .into_iter()
            .next()
            .ok_or_else(|| HarnessError::NotFound(format!("{run_id}/attempts/{attempt_id}")))?;
        let body = |column| -> Result<Value> {
            Ok(row
                .get::<_, Option<String>>(column)?
                .map(|value| serde_json::from_str(&value))
                .transpose()?
                .unwrap_or(Value::Null))
        };
        Ok(ModelAttemptRecord {
            run_id: run_id.into(),
            attempt_id: attempt_id.into(),
            turn_id: row.get(0)?,
            status: row.get(1)?,
            started_at: row.get(2)?,
            finished_at: row.get(3)?,
            request: body(4)?,
            response: body(5)?,
            error: body(6)?,
            model: row
                .get::<_, Option<String>>(7)?
                .map(|value| serde_json::from_str(&value))
                .transpose()?,
        })
    }
}
