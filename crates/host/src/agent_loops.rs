//! HTTP attachment to owner-configured external CLI conversations.
use crate::{
    error::ApiError,
    request_json::RequestJson,
    schedules::{blocking_control, dispatch_api, require_session},
    Host,
};
use aros_control::*;
use aros_execution::OutputStream;
use axum::{
    extract::{Path, Query, State},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;
use std::{
    collections::{HashMap, VecDeque},
    time::Duration,
};

#[derive(Clone)]
pub struct AgentLoopService {
    pub store: AgentLoopStore,
    host: Host,
}
impl AgentLoopService {
    pub fn new(host: Host, store: AgentLoopStore) -> Self {
        Self { store, host }
    }
    pub fn router(self) -> Router {
        Router::new()
            .route("/v1/agent-loops", get(list).post(create))
            .route("/v1/agent-loops/profiles", get(profiles))
            .route("/v1/agent-loops/{id}", get(attach))
            .route("/v1/agent-loops/{id}/input", post(input).get(inputs))
            .route("/v1/agent-loops/{id}/output", get(output))
            .route("/v1/agent-loops/{id}/cancel", post(cancel))
            .with_state(self)
    }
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
            let mut cursor = None;
            let mut ready = VecDeque::<String>::new();
            let mut tasks = tokio::task::JoinSet::new();
            let mut active = HashMap::new();
            loop {
                if *shutdown.borrow() {
                    break;
                }
                // Bound outstanding observations, not running native Agents.
                // Each conversation has at most one local progression in flight.
                while tasks.len() < 16 {
                    let Some(id) = ready.pop_front() else {
                        break;
                    };
                    if active.values().any(|current| current == &id) {
                        continue;
                    }
                    let store = self.store.clone();
                    let target = id.clone();
                    let task = tasks.spawn_blocking(move || store.advance_pending(&target));
                    active.insert(task.id(), id);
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
                    settled = tasks.join_next_with_id(), if !tasks.is_empty() => {
                        if let Some(settled) = settled { report_progress(settled, &mut active); }
                    },
                    _ = wait, if ready.is_empty() && tasks.len() < 16 => {
                        let store = self.store.clone();
                        let after = cursor.clone();
                        let continued_page = after.is_some();
                        next_scan = Some(tokio::time::Instant::now() + Duration::from_millis(100));
                        match tokio::task::spawn_blocking(move || store.pending_after(after.as_deref(), 100)).await {
                            Ok(Ok(ids)) => {
                                if ids.is_empty() && !continued_page && external_changes { next_scan = None; }
                                cursor = if ids.len() == 100 { ids.last().cloned() } else { None };
                                ready.extend(ids);
                            },
                            Ok(Err(error)) => tracing::error!(%error,"external loop discovery deferred"),
                            Err(error) => tracing::error!(%error,"external loop worker interrupted"),
                        }
                    }
                }
            }
            // Dispatch already handed to Execution settles its existing receipt;
            // stopping discovery does not cancel native research processes.
            while let Some(settled) = tasks.join_next_with_id().await {
                report_progress(settled, &mut active);
            }
        })
    }
}
fn report_progress(
    settled: std::result::Result<(tokio::task::Id, aros_control::Result<()>), tokio::task::JoinError>,
    active: &mut HashMap<tokio::task::Id, String>,
) {
    match settled {
        Ok((task, result)) => {
            let id = active.remove(&task);
            if let Err(error) = result {
                tracing::error!(loop_id=?id, %error, "external loop deferred");
            }
        }
        Err(error) => {
            let id = active.remove(&error.id());
            tracing::error!(loop_id=?id, %error, "external loop worker interrupted");
        }
    }
}

pub use aros_control::{LoopCreateRequest, LoopInputRequest};
#[derive(Deserialize, Default)]
struct ListQuery {
    project_id: Option<String>,
    session_id: Option<String>,
    after: Option<String>,
    limit: Option<usize>,
}
#[derive(Deserialize, Default)]
struct InputsQuery {
    after_sequence: Option<u64>,
    limit: Option<usize>,
}
#[derive(Deserialize)]
struct OutputQuery {
    input_id: String,
    stream: Option<OutputStream>,
    offset: Option<u64>,
    max_bytes: Option<usize>,
}
async fn profiles(State(service): State<AgentLoopService>) -> Json<Vec<String>> {
    Json(service.store.profiles())
}
async fn create(
    State(service): State<AgentLoopService>,
    Json(r): Json<LoopCreateRequest>,
) -> std::result::Result<Response, ApiError> {
    if r.spec.scope.user_id != service.store.owner().user_id
        || r.spec.scope.workspace_id != service.store.owner().workspace_id
    {
        return Err(crate::schedules::control_error(ControlError::Scope));
    }
    if let Some(id) = &r.spec.session_id {
        require_session(&service.host, id, &r.spec.scope)
            .await
            .map_err(dispatch_api)?;
    }
    control_json(move || service.store.create(r.spec, &r.command_id)).await
}
async fn list(
    State(service): State<AgentLoopService>,
    Query(q): Query<ListQuery>,
) -> std::result::Result<Response, ApiError> {
    control_json(move || {
        service.store.list(
            q.project_id.as_deref(),
            q.session_id.as_deref(),
            q.after.as_deref(),
            q.limit.unwrap_or(50),
        )
    })
    .await
}
async fn attach(
    State(service): State<AgentLoopService>,
    Path(id): Path<String>,
) -> std::result::Result<Response, ApiError> {
    control_json(move || service.store.attach(&id)).await
}
async fn input(
    State(service): State<AgentLoopService>,
    Path(id): Path<String>,
    RequestJson(r): RequestJson<LoopInputRequest>,
) -> std::result::Result<Response, ApiError> {
    control_json(move || service.store.input(&id, &r.text, &r.command_id)).await
}
async fn inputs(
    State(service): State<AgentLoopService>,
    Path(id): Path<String>,
    Query(q): Query<InputsQuery>,
) -> std::result::Result<Response, ApiError> {
    control_json(move || {
        service
            .store
            .inputs(&id, q.after_sequence.unwrap_or(0), q.limit.unwrap_or(50))
    })
    .await
}
async fn output(
    State(service): State<AgentLoopService>,
    Path(id): Path<String>,
    Query(q): Query<OutputQuery>,
) -> std::result::Result<Response, ApiError> {
    control_json(move || {
        service.store.output(
            &id,
            &q.input_id,
            q.stream.unwrap_or(OutputStream::Stdout),
            q.offset.unwrap_or(0),
            q.max_bytes.unwrap_or(32768),
        )
    })
    .await
}
async fn cancel(
    State(service): State<AgentLoopService>,
    Path(id): Path<String>,
    Json(r): Json<LoopCancelRequest>,
) -> std::result::Result<Response, ApiError> {
    control_json(move || service.store.cancel(&id, &r.command_id)).await
}

async fn control_json<T: serde::Serialize + 'static>(
    work: impl FnOnce() -> aros_control::Result<T> + Send + 'static,
) -> std::result::Result<Response, ApiError> {
    blocking_control(move || work().map(|value| Json(value).into_response())).await
}
