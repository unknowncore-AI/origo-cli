//! Execution produces receipts; this surface observes and delivers their
//! bounded projections through the same Harness input transaction.
use crate::{
    error::{blocking, blocking_json, execution_blocking, ApiError},
    Host,
};
use aros_protocol::{ExecutionExtendRequest, ExecutionExtension, JobDeliveryRequest, JobControlRequest, RunStatus, Scope};
use axum::{
    extract::{Path, Query, State},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;

pub(crate) fn routes() -> Router<Host> {
    Router::new()
        .route("/v1/jobs", get(list))
        .route("/v1/jobs/control", post(control))
        .route("/v1/jobs/inbox", get(inbox))
        .route("/v1/jobs/{id}", get(result))
        .route("/v1/jobs/{id}/deliver", post(deliver))
        .route("/v1/executions/{id}/extend", post(extend))
}

#[derive(Deserialize)]
struct InboxQuery {
    user_id: Option<String>,
    workspace_id: Option<String>,
    project_id: Option<String>,
    session_id: Option<String>,
    #[serde(alias = "cycle_id")]
    loop_id: Option<String>,
    after: Option<u64>,
    limit: Option<usize>,
}

async fn inbox(
    State(host): State<Host>,
    Query(query): Query<InboxQuery>,
) -> Result<Response, ApiError> {
    if let Some(user) = &query.user_id { host.validate_user(user)?; }
    blocking_json(move || {
        if query.user_id.is_some() || query.workspace_id.is_some() || query.project_id.is_some() || query.loop_id.is_some() {
            let scope = Scope {
                user_id: query.user_id.ok_or_else(|| aros_harness::HarnessError::InvalidRequest("scoped job inbox requires user_id".into()))?,
                workspace_id: query.workspace_id.ok_or_else(|| aros_harness::HarnessError::InvalidRequest("scoped job inbox requires workspace_id".into()))?,
                project_id: query.project_id,
            };
            let session = query.session_id.ok_or_else(|| aros_harness::HarnessError::InvalidRequest("scoped job inbox requires session_id".into()))?;
            return host.harness.job_inbox_scoped(&scope, &session, query.loop_id.as_deref(), query.after.unwrap_or(0), query.limit.unwrap_or(50));
        }
        host.harness.job_inbox_for_user(
            host.user_id.as_deref(),
            query.session_id.as_deref(),
            query.after.unwrap_or(0),
            query.limit.unwrap_or(50),
        )
    })
    .await
}

#[derive(Deserialize)]
struct JobsQuery {
    user_id: String,
    workspace_id: String,
    project_id: Option<String>,
    session_id: String,
    #[serde(alias = "cycle_id")]
    loop_id: Option<String>,
    domain_id: Option<String>,
    origin_run_id: Option<String>,
    #[serde(default)]
    outstanding_only: bool,
    after: Option<String>,
    limit: Option<usize>,
}

async fn list(State(host): State<Host>, Query(query): Query<JobsQuery>) -> Result<Response, ApiError> {
    host.validate_user(&query.user_id)?;
    blocking_json(move || {
        let scope = Scope { user_id: query.user_id, workspace_id: query.workspace_id, project_id: query.project_id };
        host.harness.selected_jobs(&scope, &query.session_id, query.loop_id.as_deref(),
            query.domain_id.as_deref(), query.origin_run_id.as_deref(),
            query.outstanding_only, query.after.as_deref(), query.limit.unwrap_or(100))
    }).await
}

async fn control(State(host): State<Host>, Json(request): Json<JobControlRequest>) -> Result<Response, ApiError> {
    host.validate_user(&request.scope.user_id)?;
    host.control_executor.clone().execute(move || {
        Ok(Json(host.harness.control_jobs(request)?).into_response())
    }).await
}

async fn result(State(host): State<Host>, Path(id): Path<String>) -> Result<Response, ApiError> {
    let harness = host.harness.clone();
    let result = blocking(move || harness.job_result(&id)).await?;
    host.validate_user(&result.scope.user_id)?;
    Ok(Json(result).into_response())
}

async fn deliver(
    State(host): State<Host>,
    Path(id): Path<String>,
    Json(request): Json<JobDeliveryRequest>,
) -> Result<Response, ApiError> {
    let reader = host.harness.clone();
    let source = id.clone();
    let result = blocking(move || reader.job_result(&source)).await?;
    host.validate_user(&result.scope.user_id)?;
    let run_id = request.target_run_id.clone();
    blocking_json(move || {
        let result = host.harness.deliver_job(&id, request)?;
        // A stale consumer receives the winning receipt, without waking its
        // requested target or copying the result to another Run.
        let ready = result.delivered_to_run_id.as_deref() == Some(&run_id)
            && matches!(
                host.harness.run_control_state(&run_id)?.status,
                RunStatus::Ready | RunStatus::Running
            );
        if ready {
            host.drive(run_id);
        }
        Ok(result)
    }).await
}

async fn extend(
    State(host): State<Host>,
    Path(id): Path<String>,
    Json(request): Json<ExecutionExtendRequest>,
) -> Result<Json<ExecutionExtension>, ApiError> {
    execution_blocking(move || host.executor.extend(&id, request.timeout_ms))
        .await
        .map(Json)
}

pub(crate) fn observe(host: &Host) {
    let mut task = host
        .jobs_observer
        .lock()
        .expect("job observer lock poisoned");
    if task.is_some() || host.is_draining() {
        return;
    }
    let harness = host.harness.clone();
    let mut shutdown = host.shutdown.subscribe();
    *task = Some(tokio::spawn(async move {
        let notify = harness.job_notify();
        let changed = notify.notified();
        tokio::pin!(changed);
        changed.as_mut().enable();
        let mut earliest_scan = tokio::time::Instant::now();
        let mut next_scan = Some(earliest_scan);
        let mut cursor = None;
        loop {
            if *shutdown.borrow() { break; }
            let wait = async move {
                match next_scan {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending::<()>().await,
                }
            };
            tokio::select! {
                stopped = shutdown.changed() => if stopped.is_err() { break; },
                _ = &mut changed => {
                    changed.set(notify.notified());
                    changed.as_mut().enable();
                    next_scan = Some(earliest_scan.max(tokio::time::Instant::now()));
                },
                _ = wait => {
                    earliest_scan = tokio::time::Instant::now() + std::time::Duration::from_millis(500);
                    let observer = harness.clone();
                    let after = cursor.clone();
                    match blocking(move || {
                        let controls_pending = if let Err(error) = observer.resume_job_controls() {
                            // A failed control remains durable and retryable;
                            // unrelated results must still enter their inboxes.
                            tracing::error!(%error, "Job control recovery remains incomplete");
                            true
                        } else { false };
                        let ids = observer.pending_job_ids(after.as_deref(), 100)?;
                        let pending = controls_pending || after.is_some() || !ids.is_empty();
                        let next = if ids.len() == 100 { ids.last().cloned() } else { None };
                        for id in ids {
                            if let Err(error) = observer.observe_job(&id) {
                                tracing::error!(execution_id=%id, %error, "Job observation could not start");
                            }
                        }
                        Ok((next, pending))
                    }).await {
                        Ok((next, pending)) => {
                            cursor = next;
                            next_scan = pending.then_some(earliest_scan);
                        },
                        Err(error) => {
                            tracing::error!(error=%error.1.message, "Job discovery failed");
                            next_scan = Some(earliest_scan);
                        },
                    }
                }
            }
        }
        harness.join_job_observations().await;
    }));
}

pub(crate) async fn join(host: &Host) -> Result<(), String> {
    let task = host
        .jobs_observer
        .lock()
        .map_err(|_| "job observer lock poisoned")?
        .take();
    if let Some(task) = task {
        task.await
            .map_err(|error| format!("job receipt observer: {error}"))?;
    }
    Ok(())
}
