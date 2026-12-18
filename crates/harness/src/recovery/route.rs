//! Prepare lossless fallback requests outside the owning write transaction.
//! A revision match connects that work to the current Run's control authority.
use super::{selected_model, RouteAdvance};
use crate::{domain_control, model::{capabilities, ModelClient}, store::emit, Harness, Result};
use aros_protocol::{ErrorInfo, RunEventKind, RunSnapshot, RunStatus};
use aros_storage::params;
use serde_json::{json, Value};

enum Selection {
    Selected { index: u32, request: String, event: Value },
    Waiting(ErrorInfo),
    Unavailable,
}

impl Harness {
    pub(super) fn advance_route(&self, id: &str, source: &aros_protocol::ModelConfig, reason: &str) -> Result<RouteAdvance> {
        loop {
            let before = self.get_run(id)?;
            if selected_model(&before)? != source { return Ok(RouteAdvance::Changed); }
            if before.status != RunStatus::Running
                || before.model_index as usize >= before.spec.fallback_models.len()
            {
                return Ok(RouteAdvance::Unavailable);
            }
            let selection = self.prepare_route(&before, reason)?;
            if let Some(result) = self.commit_route(id, before.revision, selection)? {
                return Ok(result);
            }
            // An accepted input, configuration change or control command won
            // the boundary while preparation ran. Read its new authority.
        }
    }

    fn prepare_route(&self, snapshot: &RunSnapshot, reason: &str) -> Result<Selection> {
        let source = selected_model(snapshot)?;
        let input_estimate = if let Some((_, request)) = self.pending_turn(&snapshot.spec.run_id)? {
            self.context_input_estimate(snapshot, source, &request)?.map(|(_, estimate)| estimate)
        } else { None };
        let mut rejected = Vec::new();
        let mut last_error = None;
        let mut spec = snapshot.spec.clone();
        let mut messages = snapshot.messages.clone();
        messages.extend(crate::output_continuation::instruction(&messages));
        messages.extend(crate::finalization::instruction(snapshot));
        for next in snapshot.model_index + 1..=snapshot.spec.fallback_models.len() as u32 {
            let model = &snapshot.spec.fallback_models[(next - 1) as usize];
            let assessment = capabilities::assess(model, &snapshot.spec.model,
                &snapshot.messages, &snapshot.spec.tools, input_estimate);
            let request: Result<String> = (|| {
                self.inner.model.check_assigned_configuration(model)?;
                if let Some(reference) = &model.credential_ref { self.inner.connections.resolve_model(reference, model)?; }
                assessment.check()?;
                spec.model = model.clone();
                Ok(serde_json::to_string(&ModelClient::request_body(&spec, &messages)?)?)
            })();
            match request {
                Ok(request) => return Ok(Selection::Selected {
                    index: next, request,
                    event: json!({"model_index":next,"model":model,"reason":reason,
                        "skipped_routes":rejected,"capability_check":assessment,
                        "input_estimate_basis":input_estimate.map(|_| "source_route_observed_usage_and_request_growth")}),
                }),
                Err(error) => {
                    let mut info = error.info();
                    info.details.insert("attempted_model_index".into(), json!(next));
                    info.details.insert("attempted_provider".into(), json!(model.provider));
                    info.details.insert("attempted_model".into(), json!(model.model));
                    info.details.insert("fallback_reason".into(), json!(reason));
                    rejected.push(json!({"model_index":next,"provider":model.provider,
                        "model":model.model,"error":info,"capability_check":assessment}));
                    last_error = Some(info);
                }
            }
        }
        Ok(match last_error {
            Some(mut info) => {
                info.details.insert("rejected_routes".into(), json!(rejected));
                Selection::Waiting(info)
            }
            None => Selection::Unavailable,
        })
    }

    fn commit_route(&self, id: &str, revision: u64, selection: Selection) -> Result<Option<RouteAdvance>> {
        self.inner.store.mutate_state(id, |transaction, snapshot| {
            domain_control::enforce(transaction, snapshot)?;
            if snapshot.status != RunStatus::Running { return Ok(Some(RouteAdvance::Unavailable)); }
            if snapshot.revision != revision { return Ok(None); }
            Ok(Some(match selection {
                Selection::Selected { index, request, event } => {
                    // A retry retains its original Turn identity. Only this
                    // selected request changes; completed tools stay committed.
                    transaction.execute(crate::store::queries::UPDATE_RETRY_REQUEST, params![id, request])?;
                    snapshot.model_index = index;
                    emit(transaction, snapshot, RunEventKind::ModelChanged, event)?;
                    RouteAdvance::Selected
                }
                Selection::Waiting(info) => {
                    snapshot.status = RunStatus::Waiting;
                    snapshot.waiting_reason = Some("configuration".into());
                    snapshot.error = Some(info);
                    emit(transaction, snapshot, RunEventKind::StatusChanged,
                        json!({"status":snapshot.status,"waiting_reason":snapshot.waiting_reason,"error":snapshot.error}))?;
                    RouteAdvance::Waiting
                }
                Selection::Unavailable => RouteAdvance::Unavailable,
            }))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aros_execution::LocalExecutor;
    use aros_protocol::*;
    use std::{sync::{mpsc, Arc}, time::Duration};

    #[test]
    fn prepared_fallback_does_not_occupy_the_writer_or_override_later_user_control() {
        let root = tempfile::tempdir().unwrap();
        let executor = Arc::new(LocalExecutor::open(root.path().join("workspace"), root.path().join("execution")).unwrap());
        let harness = Harness::open(root.path().join("harness.sqlite"), executor.clone()).unwrap();
        let model = ModelConfig { base_url: "http://127.0.0.1:9/v1".into(), model: "primary".into(), ..Default::default() };
        let mut alternate = model.clone();
        alternate.model = "old-fallback".into();
        harness.submit_run(RunSpec {
            run_id: "route-control".into(),
            scope: Scope { user_id: "owner".into(), workspace_id: "research".into(), ..Default::default() },
            model, fallback_models: vec![alternate],
            messages: vec![Message::text("goal", MessageRole::User, "Long research context. ".repeat(50_000))],
            workspace_root: executor.workspace().root().to_string_lossy().into(),
            ..Default::default()
        }).unwrap();
        assert!(!harness.should_stop("route-control").unwrap());
        let before = harness.get_run("route-control").unwrap();
        let revision = before.revision;
        let old_model = before.spec.model.clone();
        let (sender, receiver) = mpsc::channel();
        let prepare = harness.clone();
        let writer = harness.inner.store.connection.lock().unwrap();
        let worker = std::thread::spawn(move || {
            sender.send(prepare.prepare_route(&before, "quota_exhausted")).unwrap();
        });
        let prepared = receiver.recv_timeout(Duration::from_secs(2));
        drop(writer);
        worker.join().unwrap();
        let selection = prepared.expect("fallback request preparation waited for the shared writer").unwrap();

        let paused = harness.pause("route-control").unwrap();
        let mut chosen = paused.spec.model;
        chosen.model = "user-selected".into();
        harness.update_model_command("route-control", ModelUpdateRequest {
            command_id: "choose-new-route".into(), model: chosen, fallback_models: vec![],
            expected_revision: Some(paused.revision),
        }).unwrap();
        harness.resume("route-control").unwrap();
        assert!(!harness.should_stop("route-control").unwrap());
        assert!(harness.commit_route("route-control", revision, selection).unwrap().is_none());
        let current = harness.get_run("route-control").unwrap();
        assert_eq!(current.spec.model.model, "user-selected");
        assert_eq!(current.model_index, 0);
        assert_eq!(current.turn_count, 0);
        assert_eq!(current.messages.len(), 1);
        assert!(!harness.read_events("route-control", 0, 100).unwrap().iter().any(|event| event.data["reason"] == "quota_exhausted"));
        let failure = crate::HarnessError::Model {
            code: "quota_exhausted".into(),
            message: "The old route has no credits".into(),
            retryable: false,
            retry_after_ms: None,
            details: Default::default(),
        };
        assert!(matches!(
            harness
                .model_recovery_decision(
                    "route-control",
                    "settled-turn",
                    &old_model,
                    failure.info()
                )
                .unwrap(),
            super::super::RecoveryDecision::Reprepare
        ));
        assert!(matches!(
            harness
                .advance_route("route-control", &old_model, "quota_exhausted")
                .unwrap(),
            RouteAdvance::Changed
        ));
        assert!(harness
            .wait_model_error("route-control", &old_model, "model_error", &failure)
            .unwrap());
        let retained = harness.get_run("route-control").unwrap();
        assert_eq!(retained.status, RunStatus::Running);
        assert!(retained.error.is_none());
        assert_eq!(retained.revision, current.revision);
    }
}
