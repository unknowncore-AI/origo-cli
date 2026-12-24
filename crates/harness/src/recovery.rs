mod route;
pub(crate) mod images;

use crate::store::emit;
use crate::{Harness, HarnessError, Result};
use aros_protocol::*;
use aros_storage::{params, OptionalExtension};
use serde_json::json;
use std::time::Duration;

fn retry_delay_ms(backoff: u64, retry_after: Option<u64>) -> u64 {
    let spread = backoff / 2;
    let floor = (backoff - spread).max(retry_after.unwrap_or(0));
    let sample = uuid::Uuid::new_v4().as_u128() as u64;
    floor.saturating_add(sample % (spread + 1))
}

enum RecoveryDecision {
    Retry(Duration),
    Stop,
    Reprepare,
}

enum RouteAdvance {
    Selected,
    Unavailable,
    Waiting,
    Changed,
}

pub(crate) fn selected_model(snapshot: &RunSnapshot) -> Result<&ModelConfig> {
    if snapshot.model_index == 0 {
        return Ok(&snapshot.spec.model);
    }
    snapshot
        .spec
        .fallback_models
        .get((snapshot.model_index - 1) as usize)
        .ok_or_else(|| HarnessError::Configuration("selected model route is absent".into()))
}

impl Harness {
    pub(crate) fn saved_context_recovery(&self, id: &str) -> Result<Option<(u64, ErrorInfo)>> {
        let state = self.inner.store.get_state(id)?;
        if !matches!(state.status, RunStatus::Waiting | RunStatus::Paused) { return Ok(None); }
        let Some(error) = &state.error else { return Ok(None); };
        if !matches!(error.code.as_str(), "invalid_request" | "context_limit") { return Ok(None); }
        let request: Option<String> = {
            let reader = self.inner.store.reader()?;
            reader.query_row(crate::store::queries::PENDING_TURN, [id], |row| row.get(1)).optional()?
        };
        let Some(request) = request else { return Ok(None); };
        Ok(crate::model::retained_context_error(error, &serde_json::from_str(&request)?)
            .map(|error| (state.revision, error)))
    }

    pub(crate) fn configured_route(&self, id: &str) -> Result<bool> {
        loop {
            self.apply_pending_model_update(id)?;
            let snapshot = self.inner.store.get_state(id)?;
            if !matches!(snapshot.status, RunStatus::Running | RunStatus::Ready) { return Ok(false); }
            let model = selected_model(&snapshot)?;
            let check = self.inner.model.check_assigned_configuration(model).and_then(|_| {
                if let Some(reference) = &model.credential_ref {
                    self.inner.connections.resolve_model(reference, model)?;
                }
                Ok(())
            });
            match check {
                Ok(()) => return Ok(true),
                Err(error) => match self.advance_route(id, model, "configuration_incomplete")? {
                    RouteAdvance::Selected | RouteAdvance::Changed => continue,
                    RouteAdvance::Waiting => return Ok(false),
                    RouteAdvance::Unavailable => {
                        if self.wait_model_error(id, model, "configuration", &error)? {
                            continue;
                        }
                        return Ok(false);
                    }
                },
            }
        }
    }

    pub(crate) fn recover_request_configuration(
        &self,
        id: &str,
        model: &ModelConfig,
        error: &HarnessError,
    ) -> Result<bool> {
        match self.advance_route(id, model, &error.info().code)? {
            RouteAdvance::Selected | RouteAdvance::Changed => Ok(true),
            RouteAdvance::Waiting => Ok(false),
            RouteAdvance::Unavailable => self.wait_model_error(id, model, "configuration", error),
        }
    }

    pub(crate) async fn recover_model_error(
        &self,
        id: &str,
        turn: &str,
        model: &ModelConfig,
        error: &HarnessError,
    ) -> Result<bool> {
        let turn = turn.to_owned();
        let info = error.info();
        let attempted_model = model.clone();
        if crate::model::rejected_image_input(&info) {
            let model = model.clone();
            let error = info.clone();
            if self.blocking_run(id, move |harness, id|
                harness.recover_image_input(id, &model, &error)).await? {
                return Ok(true);
            }
        }
        let decision = self
            .blocking_run(id, move |harness, id| {
                harness.model_recovery_decision(id, &turn, &attempted_model, info)
            })
            .await?;
        match decision {
            RecoveryDecision::Reprepare => Ok(true),
            RecoveryDecision::Stop => Ok(false),
            RecoveryDecision::Retry(delay) => {
                let changed = self.inner.store.state_notify_for(id)?;
                let timer = tokio::time::sleep(delay);
                tokio::pin!(timer);
                loop {
                    let notified = changed.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    let attempted = model.clone();
                    let (stopped, changed_route) = self
                        .blocking_run(id, move |harness, id| {
                            harness.apply_pending_model_update(id)?;
                            let stopped = harness.should_stop(id)?;
                            let state = harness.inner.store.get_state(id)?;
                            Ok((stopped, selected_model(&state)? != &attempted))
                        })
                        .await?;
                    if stopped {
                        return Ok(false);
                    }
                    if changed_route {
                        return Ok(true);
                    }
                    tokio::select! { _ = &mut timer => return Ok(true), _ = notified => {} }
                }
            }
        }
    }

    fn model_recovery_decision(
        &self,
        id: &str,
        turn: &str,
        attempted: &ModelConfig,
        info: ErrorInfo,
    ) -> Result<RecoveryDecision> {
        let snapshot = self.inner.store.get_state(id)?;
        let model = selected_model(&snapshot)?;
        if model != attempted {
            return Ok(RecoveryDecision::Reprepare);
        }
        if snapshot.status != RunStatus::Running {
            if snapshot.status == RunStatus::Waiting && snapshot.waiting_reason.as_deref() == Some("host_shutdown") {
                // The provider failed after the host stopped accepting work.
                // Preserve that failure for restart without dispatching a retry.
                let reason = info.code.clone();
                self.wait_model_error_info(id, attempted, &reason, info)?;
            }
            return Ok(RecoveryDecision::Stop);
        }
        let route = serde_json::to_string(model)?;
        let count: u32 = {
            let connection = self.inner.store.reader()?;
            connection.query_row(
                crate::store::queries::ROUTE_ATTEMPTS,
                params![turn, route],
                |row| row.get(0),
            )?
        };
        let transient = info.retryable
            && matches!(
                info.code.as_str(),
                "rate_limited"
                    | "service_unavailable"
                    | "network"
                    | "timeout"
                    | "stream_interrupted"
            );
        if transient && count < snapshot.spec.recovery.max_attempts {
            let backoff = snapshot
                .spec
                .recovery
                .initial_delay_ms
                .saturating_mul(1u64 << count.saturating_sub(1).min(16));
            let delay = retry_delay_ms(backoff.min(snapshot.spec.recovery.max_delay_ms),
                info.details.get("retry_after_ms").and_then(serde_json::Value::as_u64));
            return self.record_model_retry(id, turn, snapshot.revision, info, delay);
        }

        let can_switch = transient
            || matches!(
                info.code.as_str(),
                "quota_exhausted" | "authentication" | "configuration_incomplete"
            );
        if can_switch {
            match self.advance_route(id, attempted, &info.code)? {
                RouteAdvance::Selected | RouteAdvance::Changed => return Ok(RecoveryDecision::Reprepare),
                RouteAdvance::Waiting => return Ok(RecoveryDecision::Stop),
                RouteAdvance::Unavailable => (),
            }
        }
        if transient && snapshot.spec.recovery.max_attempts > 0 {
            let delay = retry_delay_ms(snapshot.spec.recovery.max_delay_ms,
                info.details.get("retry_after_ms").and_then(serde_json::Value::as_u64));
            return self.record_model_retry(id, turn, snapshot.revision, info, delay);
        }
        let reason = info.code.clone();
        Ok(if self.wait_model_error_info(id, attempted, &reason, info)? {
            RecoveryDecision::Reprepare
        } else {
            RecoveryDecision::Stop
        })
    }

    fn record_model_retry(&self, id: &str, turn: &str, revision: u64, info: ErrorInfo, delay: u64) -> Result<RecoveryDecision> {
        self.inner.store.mutate_state(id, |transaction, snapshot| {
            if snapshot.revision != revision || snapshot.status != RunStatus::Running {
                return Ok(RecoveryDecision::Reprepare);
            }
            emit(transaction, snapshot, RunEventKind::ModelAttemptFailed,
                json!({"turn_id":turn,"error":info,"retry_in_ms":delay,"model_index":snapshot.model_index}))?;
            Ok(RecoveryDecision::Retry(Duration::from_millis(delay)))
        })
    }
    /// A provider failure belongs to the route which produced it. Human control
    /// may have changed that route after the attempt settled; never let an old
    /// error suspend or skip the newly selected route.
    pub(super) fn wait_model_error(
        &self,
        id: &str,
        model: &ModelConfig,
        reason: &str,
        error: &HarnessError,
    ) -> Result<bool> {
        self.wait_model_error_info(id, model, reason, error.info())
    }

    fn wait_model_error_info(
        &self,
        id: &str,
        model: &ModelConfig,
        reason: &str,
        error: ErrorInfo,
    ) -> Result<bool> {
        let reason = match reason {
            "context_limit" | "output_limit" | "model_limit" | "configuration" => reason,
            "configuration_incomplete" => "configuration",
            _ => "model_error",
        };
        loop {
            self.apply_pending_model_update(id)?;
            let snapshot = self.inner.store.get_state(id)?;
            if selected_model(&snapshot)? != model {
                return Ok(true);
            }
            if snapshot.status != RunStatus::Running
                && !(snapshot.status == RunStatus::Waiting
                    && snapshot.waiting_reason.as_deref() == Some("host_shutdown"))
            {
                return Ok(false);
            }
            if self.wait_error_if_current(id, snapshot.revision, reason, error.clone())? {
                return Ok(false);
            }
        }
    }
}

#[cfg(test)]
mod retry_tests {
    use super::retry_delay_ms;
    use std::collections::HashSet;

    #[test]
    fn concurrent_retries_spread_without_violating_provider_waits() {
        for (backoff, retry_after, lower, upper) in [
            (1_000, None, 500, 1_000),
            (1_000, Some(100), 500, 1_000),
            (1_000, Some(60_000), 60_000, 60_500),
        ] {
            let delays: HashSet<_> = (0..128).map(|_| retry_delay_ms(backoff, retry_after)).collect();
            assert!(delays.len() > 32);
            assert!(delays.iter().all(|delay| (lower..=upper).contains(delay)));
        }
        assert_eq!(retry_delay_ms(0, Some(60_000)), 60_000);
        assert_eq!(retry_delay_ms(1_000, Some(u64::MAX)), u64::MAX);
    }
}
