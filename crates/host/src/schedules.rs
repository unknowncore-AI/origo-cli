//! Tenant-bound HTTP/worker adapter. Construct one service per authenticated
//! host owner; a payload cannot select another user's scheduler or workspace.
use crate::{error::ApiError, Host};
use aros_control::*;
use aros_protocol::{CreateRunRequest, ErrorInfo, ScheduleDeleteRequest, Scope};
use axum::{
    body::{to_bytes, Body},
    extract::{Path, Query, State},
    http::{Method, Request, StatusCode},
    routing::{get, post},
    Json, Router,
};
use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use serde::Deserialize;
use serde_json::{json, Value};
use std::time::Duration;

#[derive(Clone)]
pub struct ScheduleService {
    pub store: ScheduleStore,
    host: Host,
}

impl ScheduleService {
    pub fn new(host: Host, store: ScheduleStore) -> Self {
        Self { host, store }
    }
    pub fn router(self) -> Router {
        Router::new()
            .route("/v1/schedules", get(list).post(put))
            .route("/v1/schedules/{id}", get(get_one).delete(delete))
            .route("/v1/schedules/{id}/delete", post(delete))
            .route("/v1/schedules/{id}/enabled", post(enabled))
            .route("/v1/schedules/{id}/history", get(history))
            .with_state(self)
    }
    /// Host passes its own shutdown signal. The worker only submits durable
    /// owner commands; closing this worker does not cancel admitted Runs.
    pub fn spawn(
        self,
        mut shutdown: tokio::sync::watch::Receiver<bool>,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let notify = self.store.change_notify();
            let changed = notify.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let external_changes = self.store.observes_external_changes();
            let mut next_scan = Some(tokio::time::Instant::now());
            let mut deliveries = tokio::task::JoinSet::new();
            loop {
                if *shutdown.borrow() {
                    break;
                }
                let wait = async move {
                    match next_scan {
                        Some(at) => tokio::time::sleep_until(at).await,
                        None => std::future::pending::<()>().await,
                    }
                };
                tokio::select! {
                    changed = shutdown.changed() => if changed.is_err() { break; },
                    _ = &mut changed => {
                        changed.set(notify.notified());
                        changed.as_mut().enable();
                        next_scan = Some(tokio::time::Instant::now());
                    },
                    settled = deliveries.join_next(), if !deliveries.is_empty() => {
                        if let Some(settled) = settled { report_delivery(settled); }
                        next_scan = Some(tokio::time::Instant::now());
                    },
                    _ = wait, if deliveries.len() < 16 => {
                        match self.claim_with_next_wake(now_ms(), 16 - deliveries.len()).await {
                            Ok((claims, next)) => {
                                for firing in claims {
                                    let service = self.clone();
                                    deliveries.spawn(async move { service.deliver(firing).await });
                                }
                                let now = tokio::time::Instant::now();
                                next_scan = if external_changes {
                                    next.map(|due| now + Duration::from_millis(due.saturating_sub(now_ms())))
                                } else { Some(now + Duration::from_millis(500)) };
                            },
                            Err(error) => {
                                tracing::error!(%error, "schedule discovery deferred");
                                next_scan = Some(tokio::time::Instant::now() + Duration::from_millis(500));
                            },
                        }
                    },
                }
            }
            // Already claimed commands keep their receipt/lease settlement;
            // stopping discovery does not abandon successful destination work.
            while let Some(settled) = deliveries.join_next().await {
                report_delivery(settled);
            }
        })
    }

    async fn claim_with_next_wake(
        &self,
        now: u64,
        capacity: usize,
    ) -> std::result::Result<(Vec<ScheduleFiring>, Option<u64>), String> {
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || {
            let claims = store.claim_due(now, capacity)?;
            let next = if store.observes_external_changes() { store.next_wake_at_ms()? } else { None };
            Ok::<_, aros_control::ControlError>((claims, next))
        })
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())
    }

    async fn deliver(&self, firing: ScheduleFiring) -> std::result::Result<ScheduleFiring, String> {
        let outcome = tokio::time::timeout(Duration::from_secs(20), self.dispatch(&firing))
            .await
            .unwrap_or_else(|_| {
                Err(DispatchError {
                    message: "owner command response timed out; retry retains its identity".into(),
                    retryable: true,
                })
            });
        let store = self.store.clone();
        let lease = firing.lease_token.clone().unwrap();
        tokio::task::spawn_blocking(move || match outcome {
            Ok(receipt) => store.delivered(&firing.id, &lease, receipt),
            Err(e) if e.retryable => store.retry(&firing.id, &lease, &e.message, now_ms()),
            Err(e) => store.rejected(&firing.id, &lease, &e.message),
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
    }

    pub async fn tick(&self, now: u64) -> std::result::Result<Vec<ScheduleFiring>, String> {
        let mut deliveries = tokio::task::JoinSet::new();
        for firing in self.claim_with_next_wake(now, 16).await?.0 {
            let service = self.clone();
            deliveries.spawn(async move { service.deliver(firing).await });
        }
        let mut result = Vec::new();
        let mut first_error = None;
        while let Some(settled) = deliveries.join_next().await {
            match settled.map_err(|e| e.to_string()).and_then(|r| r) {
                Ok(firing) => result.push(firing),
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        if let Some(error) = first_error {
            return Err(error);
        }
        Ok(result)
    }
    pub async fn validate_target(&self, spec: &ScheduleSpec) -> std::result::Result<(), ApiError> {
        self.store.validate(spec).map_err(control_error)?;
        if let ScheduleTarget::Run { spec: run } = &spec.target {
            let root = std::fs::canonicalize(&run.workspace_root)
                .map_err(|_| ApiError::invalid("Run workspace does not exist"))?;
            if root != self.host.executor.workspace().root() {
                return Err(ApiError::invalid("Run workspace differs from this host"));
            }
        }
        if let Some(session) = &spec.session_id {
            self.validate_session(session, &spec.scope)
                .await
                .map_err(dispatch_api)?;
        }
        Ok(())
    }
    async fn validate_session(
        &self,
        id: &str,
        scope: &Scope,
    ) -> std::result::Result<(), DispatchError> {
        require_session(&self.host, id, scope).await
    }
    async fn dispatch(&self, firing: &ScheduleFiring) -> std::result::Result<Value, DispatchError> {
        if let Some(id) = &firing.session_id {
            self.validate_session(id, &firing.scope).await?;
        }
        let store = self.store.clone();
        let id = firing.id.clone();
        let lease = firing.lease_token.clone().unwrap();
        tokio::task::spawn_blocking(move || store.authorize_dispatch(&id, &lease))
            .await
            .map_err(|error| DispatchError {
                message: error.to_string(),
                retryable: true,
            })?
            .map_err(|error| DispatchError {
                retryable: !matches!(error, ControlError::Conflict(_) | ControlError::NotFound(_)),
                message: error.to_string(),
            })?;
        match &firing.target {
            ScheduleTarget::Run { spec } => {
                let mut spec = (**spec).clone();
                spec.run_id = firing.run_id();
                spec.domain.id = firing.id.clone();
                let harness = self.host.harness.clone();
                let command_id = firing.command_id();
                let snapshot = tokio::task::spawn_blocking(move || {
                    harness.submit_command(CreateRunRequest {
                        spec,
                        command_id,
                        initial_job_deliveries: Vec::new(),
                        initial_context_refresh: None,
                    })
                })
                .await
                .map_err(|e| DispatchError {
                    message: e.to_string(),
                    retryable: true,
                })?
                .map_err(|e| DispatchError {
                    retryable: matches!(
                        e,
                        aros_harness::HarnessError::Database(_) | aros_harness::HarnessError::Io(_)
                    ),
                    message: e.to_string(),
                })?;
                let id = snapshot.spec.run_id;
                self.host.drive(id.clone());
                Ok(json!({"kind":"run","run_id":id}))
            }
            ScheduleTarget::Research { operation, payload } => {
                let mut payload = payload.clone();
                payload["command_id"] = Value::String(firing.command_id());
                let path = if matches!(
                    operation,
                    ResearchOperation::CreateSession | ResearchOperation::Task
                ) {
                    payload["scope"] = serde_json::to_value(&firing.scope).unwrap();
                    payload["workspace_root"] = Value::String(
                        self.host
                            .executor
                            .workspace()
                            .root()
                            .to_string_lossy()
                            .into(),
                    );
                    if *operation == ResearchOperation::Task {
                        payload["session_id"] = serde_json::to_value(&firing.session_id).unwrap();
                        "/v1/research/scheduled-tasks/execute".to_string()
                    } else {
                        payload["session_id"] = Value::String(format!("scheduled-{}", firing.id));
                        "/v1/research/sessions?view=receipt".to_string()
                    }
                } else {
                    let session = firing.session_id.as_deref().ok_or_else(|| DispatchError {
                        message: "session target missing".into(),
                        retryable: false,
                    })?;
                    let action = match operation {
                        ResearchOperation::Message => "messages",
                        ResearchOperation::StartLoop => "loops",
                        ResearchOperation::Spirit => "spirit",
                        ResearchOperation::CreateSession | ResearchOperation::Task => {
                            unreachable!()
                        }
                    };
                    format!("/v1/research/sessions/{session}/{action}")
                };
                let response =
                    research_request(&self.host, Method::POST, &path, Some(payload)).await?;
                if *operation == ResearchOperation::Task {
                    // Acceptance and the reply's actual state belong to Research.
                    return Ok(response);
                }
                Ok(
                    json!({"kind":"research","operation":operation,"id":response.get("id"),"run_id":response.get("run_id"),"command_id":firing.command_id()}),
                )
            }
        }
    }
}

fn report_delivery(
    settled: std::result::Result<
        std::result::Result<ScheduleFiring, String>,
        tokio::task::JoinError,
    >,
) {
    if let Err(error) = settled
        .map_err(|error| error.to_string())
        .and_then(|result| result)
    {
        tracing::error!(%error, "schedule delivery deferred");
    }
}

pub(crate) struct DispatchError {
    message: String,
    retryable: bool,
}
pub(crate) fn dispatch_api(error: DispatchError) -> ApiError {
    ApiError(
        if error.retryable {
            StatusCode::BAD_GATEWAY
        } else {
            StatusCode::BAD_REQUEST
        },
        ErrorInfo {
            code: "schedule_target".into(),
            message: error.message,
            retryable: error.retryable,
            ..Default::default()
        },
    )
}
pub(crate) async fn require_session(
    host: &Host,
    id: &str,
    scope: &Scope,
) -> std::result::Result<(), DispatchError> {
    // Scope checks depend on current Session identity, not its growing goal,
    // messages or research history. Research owns this small access projection.
    let value = research_request(
        host,
        Method::GET,
        &format!(
            "/v1/research/sessions/{}/access",
            utf8_percent_encode(id, NON_ALPHANUMERIC)
        ),
        None,
    )
    .await?;
    let actual: Scope = serde_json::from_value(value.get("scope").cloned().unwrap_or(Value::Null))
        .map_err(|_| DispatchError {
            message: "research session has no scope".into(),
            retryable: false,
        })?;
    if value["session_id"] != id || &actual != scope {
        return Err(DispatchError {
            message: "research session belongs to another scope".into(),
            retryable: false,
        });
    }
    Ok(())
}

async fn research_request(
    host: &Host,
    method: Method,
    path: &str,
    payload: Option<Value>,
) -> std::result::Result<Value, DispatchError> {
    let mut request = Request::builder().method(method).uri(path);
    if payload.is_some() {
        request = request.header("content-type", "application/json");
    }
    let request = request
        .body(payload.map_or_else(Body::empty, |v| Body::from(v.to_string())))
        .map_err(|e| DispatchError {
            message: e.to_string(),
            retryable: false,
        })?;
    // Use the same tenant-bound proxy as interactive research requests.
    let response = crate::research::proxy(State(host.clone()), request)
        .await
        .map_err(|e| DispatchError {
            message: e.1.message,
            retryable: e.0.is_server_error(),
        })?;
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1024 * 1024)
        .await
        .map_err(|e| DispatchError {
            message: e.to_string(),
            retryable: true,
        })?;
    let value: Value = serde_json::from_slice(&bytes).map_err(|_| DispatchError {
        message: "research response is not JSON".into(),
        retryable: status.is_success() || status.is_server_error(),
    })?;
    if !status.is_success() {
        return Err(DispatchError {
            message: value
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("research command rejected")
                .into(),
            retryable: status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS,
        });
    }
    Ok(value)
}

pub(crate) fn control_error(error: ControlError) -> ApiError {
    let status = match &error {
        ControlError::Invalid(_) => StatusCode::BAD_REQUEST,
        ControlError::Conflict(_) => StatusCode::CONFLICT,
        ControlError::NotFound(_) => StatusCode::NOT_FOUND,
        ControlError::Scope => StatusCode::FORBIDDEN,
        ControlError::Execution(_) => StatusCode::CONFLICT,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    let message = if status.is_server_error() {
        tracing::error!(%error,"control storage failed");
        "Control storage operation failed".into()
    } else {
        error.to_string()
    };
    ApiError(
        status,
        ErrorInfo {
            code: if status.is_server_error() {
                "control_store"
            } else {
                "control_request"
            }
            .into(),
            message,
            ..Default::default()
        },
    )
}
pub(crate) async fn blocking_control<T: Send + 'static>(
    f: impl FnOnce() -> aros_control::Result<T> + Send + 'static,
) -> std::result::Result<T, ApiError> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| control_error(ControlError::Io(std::io::Error::other(e))))?
        .map_err(control_error)
}
pub use aros_control::{ScheduleEnabledRequest, SchedulePutRequest};
#[derive(Deserialize, Default)]
struct ListQuery {
    project_id: Option<String>,
    session_id: Option<String>,
    after: Option<String>,
    limit: Option<usize>,
}
#[derive(Deserialize, Default)]
struct HistoryQuery {
    before_seq: Option<u64>,
    limit: Option<usize>,
}
async fn put(
    State(service): State<ScheduleService>,
    Json(request): Json<SchedulePutRequest>,
) -> std::result::Result<Json<ScheduleSnapshot>, ApiError> {
    service.validate_target(&request.spec).await?;
    Ok(Json(
        blocking_control(move || {
            service.store.put(
                request.spec,
                request.expected_revision,
                &request.command_id,
                now_ms(),
            )
        })
        .await?,
    ))
}
async fn get_one(
    State(service): State<ScheduleService>,
    Path(id): Path<String>,
) -> std::result::Result<Json<ScheduleSnapshot>, ApiError> {
    Ok(Json(
        blocking_control(move || service.store.get(&id)).await?,
    ))
}
async fn list(
    State(service): State<ScheduleService>,
    Query(q): Query<ListQuery>,
) -> std::result::Result<Json<Vec<ScheduleSnapshot>>, ApiError> {
    Ok(Json(
        blocking_control(move || {
            service.store.list(
                q.project_id.as_deref(),
                q.session_id.as_deref(),
                q.after.as_deref(),
                q.limit.unwrap_or(50),
            )
        })
        .await?,
    ))
}
async fn enabled(
    State(service): State<ScheduleService>,
    Path(id): Path<String>,
    Json(request): Json<ScheduleEnabledRequest>,
) -> std::result::Result<Json<ScheduleSnapshot>, ApiError> {
    Ok(Json(
        blocking_control(move || {
            service.store.set_enabled(
                &id,
                request.enabled,
                request.expected_revision,
                &request.command_id,
                now_ms(),
            )
        })
        .await?,
    ))
}
async fn delete(
    State(service): State<ScheduleService>,
    Path(id): Path<String>,
    Json(request): Json<ScheduleDeleteRequest>,
) -> std::result::Result<Json<ScheduleSnapshot>, ApiError> {
    Ok(Json(
        blocking_control(move || {
            service.store.delete(
                &id,
                request.expected_revision,
                &request.command_id,
                now_ms(),
            )
        })
        .await?,
    ))
}
async fn history(
    State(service): State<ScheduleService>,
    Path(id): Path<String>,
    Query(q): Query<HistoryQuery>,
) -> std::result::Result<Json<Vec<ScheduleFiring>>, ApiError> {
    Ok(Json(
        blocking_control(move || {
            service
                .store
                .history(&id, q.before_seq, q.limit.unwrap_or(50))
        })
        .await?,
    ))
}
