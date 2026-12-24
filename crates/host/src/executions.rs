use crate::{
    error::{blocking, execution_blocking, execution_json, ApiError},
    files::chunk_limit,
    request_json::RequestJson,
    Host,
};
use aros_execution::{ExecutionError, OutputStream};
use aros_protocol::{ExecutionReceipt, ExecutionRequest, ExecutionStatus};
use axum::{
    extract::{Path, Query, State},
    http::HeaderMap,
    response::{
        sse::{Event, KeepAlive, Sse},
        IntoResponse, Response,
    },
    Json,
};
use serde::Deserialize;
use std::{convert::Infallible, time::Duration};

pub async fn start(
    State(host): State<Host>,
    RequestJson(request): RequestJson<ExecutionRequest>,
) -> Result<Json<ExecutionReceipt>, ApiError> {
    let prepared = bind_run(&host, request, None).await?;
    execution_blocking(move || prepared.launch()).await.map(Json)
}

pub(crate) async fn bind_run(
    host: &Host,
    request: ExecutionRequest,
    terminal: Option<aros_protocol::TerminalSize>,
) -> Result<aros_execution::PreparedExecution, ApiError> {
    if let Some(run) = request.run_id.clone() {
        let harness = host.harness.clone();
        let (scope, _) = blocking(move || harness.run_identity(&run)).await?;
        host.validate_user(&scope.user_id)?;
    }
    if let Some(image_id) = request.container_image_id.clone() {
        let executor = host.executor.clone();
        let id = request.execution_id.clone();
        let retained = execution_blocking(move || match executor.execution_request(&id) {
            Ok(stored) => Ok(stored.container_image_id.as_deref() == Some(&image_id)),
            Err(ExecutionError::NotFound(_)) => Ok(false),
            Err(error) => Err(error),
        })
        .await?;
        if !retained {
            return Err(ApiError::invalid(
                "container_image_id is retained by the Host; select backend_id or environment_ref for a new execution",
            ));
        }
    }
    let harness = host.harness.clone();
    blocking(move || harness.prepare_owned_execution(request, terminal)).await
}

pub async fn receipt(
    State(host): State<Host>,
    Path(id): Path<String>,
) -> Result<Json<ExecutionReceipt>, ApiError> {
    execution_blocking(move || {
        host.executor
            .receipt_observed(&id)?
            .ok_or(ExecutionError::NotFound(id))
    })
    .await
    .map(Json)
}

pub async fn cancel(
    State(host): State<Host>,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    host.control_executor.clone().execute(move || {
        Ok(Json(host.executor.request_cancel(&id)?).into_response())
    }).await
}

#[derive(Deserialize)]
pub struct OutputQuery {
    stream: Option<OutputStream>,
    offset: Option<u64>,
    max_bytes: Option<usize>,
    follow: Option<bool>,
}

pub async fn output(
    State(host): State<Host>,
    Path(id): Path<String>,
    Query(query): Query<OutputQuery>,
) -> Result<Response, ApiError> {
    let limit = chunk_limit(query.max_bytes)?;
    execution_json(move || {
        host.executor.read_output(
            &id,
            query.stream.unwrap_or(OutputStream::Stdout),
            query.offset.unwrap_or(0),
            limit,
        )
    })
    .await
}

pub async fn stream(
    State(host): State<Host>,
    Path(id): Path<String>,
    Query(query): Query<OutputQuery>,
    headers: HeaderMap,
) -> Result<impl IntoResponse, ApiError> {
    let mut cursor = match headers.get("last-event-id") {
        Some(value) => value
            .to_str()
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .ok_or_else(|| ApiError::invalid("Last-Event-ID must be an unsigned byte offset"))?,
        None => query.offset.unwrap_or(0),
    };
    let limit = chunk_limit(query.max_bytes)?;
    let output_stream = query.stream.unwrap_or(OutputStream::Stdout);
    let executor = host.executor.clone();
    let check_id = id.clone();
    let initial =
        execution_blocking(move || executor.read_output(&check_id, output_stream, cursor, limit))
            .await?;
    if cursor > initial.total_bytes {
        return Err(ApiError::invalid(
            "output cursor is ahead of retained output",
        ));
    }
    let mut shutdown = host.shutdown.subscribe();
    let historical_end = (!query.follow.unwrap_or(true)).then_some(initial.total_bytes);
    let stream = async_stream::stream! {
        loop {
            if *shutdown.borrow() { break; }
            let executor = host.executor.clone(); let target = id.clone();
            let read_limit=historical_end.map(|end|(end.saturating_sub(cursor) as usize).min(limit)).unwrap_or(limit);
            let observed = execution_blocking(move || {
                // Output pages use retained state; the common observer refreshes
                // live remote jobs without a second network request per page.
                let receipt = executor.receipt_observed(&target)?.ok_or(ExecutionError::NotFound(target.clone()))?;
                let output = executor.read_output(&target, output_stream, cursor, read_limit)?;
                let had_data = !output.data.is_empty();
                let next_cursor = if had_data { output.next_offset } else { cursor };
                let more = output.truncated || had_data;
                // Observe the receipt before the bytes: a terminal receipt then
                // guarantees the retained output tail was included by this read.
                let finished = historical_end.is_some_and(|end| next_cursor >= end)
                    || (!had_data && (receipt.status.is_terminal()
                        || receipt.status == ExecutionStatus::Unknown
                        || !query.follow.unwrap_or(true)));
                let mut frames = Vec::with_capacity(2);
                if had_data {
                    frames.push(Event::default().event("output").id(next_cursor.to_string())
                        .json_data(output).expect("OutputChunk is JSON serializable"));
                }
                if finished {
                    frames.push(Event::default().event("receipt")
                        .json_data(receipt).expect("ExecutionReceipt is JSON serializable"));
                }
                Ok((next_cursor, more, finished, frames))
            }).await;
            let (next_cursor, more, finished, frames) = match observed {
                Ok(value) => value,
                Err(error) => { yield Ok::<_, Infallible>(Event::default().event("stream_error").json_data(error.1).unwrap()); break; }
            };
            cursor = next_cursor;
            for frame in frames { yield Ok(frame); }
            if finished { break; }
            if more { continue; }
            tokio::select! {
                _ = shutdown.changed() => {},
                _ = tokio::time::sleep(Duration::from_millis(100)) => {},
            }
        }
    };
    Ok(Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15))))
}

#[derive(Deserialize)]
pub struct ListQuery {
    run_id: Option<String>,
    limit: Option<usize>,
    after: Option<String>,
}
pub async fn list(
    State(host): State<Host>,
    Query(query): Query<ListQuery>,
) -> Result<Json<aros_protocol::ExecutionPage>, ApiError> {
    execution_blocking(move || {
        host.executor.list(
            query.run_id.as_deref(),
            query.limit.unwrap_or(100),
            query.after.as_deref(),
        )
    })
    .await
    .map(Json)
}
pub async fn snapshot(
    State(host): State<Host>,
    headers: HeaderMap,
    Json(request): Json<aros_protocol::WorkspaceSnapshotRequest>,
) -> Result<Response, ApiError> {
    snapshot_response(headers, "snapshot", move || host.executor.snapshot(&request)).await
}

async fn snapshot_response<T: serde::Serialize + Send + 'static>(
    headers: HeaderMap,
    event_name: &'static str,
    work: impl FnOnce() -> aros_execution::Result<T> + Send + 'static,
) -> Result<Response, ApiError> {
    let operation = execution_blocking(work);
    if headers.get(axum::http::header::ACCEPT).and_then(|v| v.to_str().ok())
        == Some("text/event-stream")
    {
        // Capture may outlast an HTTP idle deadline. Keep the connection alive
        // while the existing command owner saves the same immutable receipt.
        // A dropped reader neither cancels that owner nor creates a new command.
        let stream = async_stream::stream! {
            let event = match operation.await {
                Ok(receipt) => Event::default().event(event_name).json_data(receipt),
                Err(mut error) => {
                    error.1.details.insert("http_status".into(), serde_json::json!(error.0.as_u16()));
                    Event::default().event("stream_error").json_data(error.1)
                },
            };
            yield Ok::<_, Infallible>(event.expect("Snapshot result is JSON serializable"));
        };
        Ok(Sse::new(stream).keep_alive(KeepAlive::default()).into_response())
    } else {
        operation.await.map(|value| Json(value).into_response())
    }
}
pub async fn restore_snapshot(
    State(host): State<Host>,
    Path(id):Path<String>,
    headers: HeaderMap,
    Json(mut request): Json<aros_protocol::WorkspaceSnapshotRestoreRequest>,
) -> Result<Response, ApiError> {
    if request.snapshot_id!=id {return Err(ApiError::invalid("Snapshot URL and request identity differ"));}
    snapshot_response(headers, "restore", move || {
        let root = host.executor.workspace().root();
        let target = std::path::Path::new(&request.target_root);
        let target = if target.is_absolute() {
            target.to_path_buf()
        } else {
            root.join(target)
        };
        let relative=target.strip_prefix(root).map_err(|_|ExecutionError::InvalidPath("restore target must belong to this workspace".into()))?;
        if relative.components().any(|c|!matches!(c,std::path::Component::Normal(_))) {return Err(ExecutionError::InvalidPath("restore target must be a workspace-relative new directory".into()));}
        let parent = host.executor.workspace().ensure_directory(
            &relative.parent().unwrap_or(std::path::Path::new("")).to_string_lossy(),
        )?;
        let name = target.file_name().ok_or_else(|| {
            ExecutionError::InvalidPath("restore target needs a new directory name".into())
        })?;
        request.target_root = parent.join(name).to_string_lossy().into_owned();
        host.executor.restore_snapshot_command(&request)
    })
    .await
}

/// Resolve current configured backend availability without blocking HTTP readers.
pub async fn backends(State(host): State<Host>) -> Result<Json<Vec<aros_protocol::ExecutionBackendCapabilities>>, ApiError> {
    execution_blocking(move || host.executor.backend_capabilities()).await.map(Json)
}

/// Host-wide aggregate reservations without other tenants' execution identities.
pub async fn resources(State(host): State<Host>) -> Result<Json<serde_json::Value>, ApiError> {
    execution_blocking(move || {
        let snapshot = host.executor.resource_snapshot()?;
        Ok(serde_json::json!({
            "configured": snapshot.is_some(), "scope": "local_host", "snapshot": snapshot
        }))
    })
    .await
    .map(Json)
}

pub async fn account_resources(State(host): State<Host>) -> Result<Json<aros_protocol::AccountResources>, ApiError> {
    let user_id = host.account_user_id()?.to_owned();
    let executor = host.executor;
    let harness = host.harness;
    let mut resources = execution_blocking(move || executor.account_resources()).await?;
    resources.model_requests_active = Some(blocking(move || harness.account_model_requests_active(&user_id)).await?);
    Ok(Json(resources))
}

pub async fn environments(State(host): State<Host>, Query(query): Query<aros_protocol::ExecutionEnvironmentQuery>) -> Result<Json<Vec<aros_protocol::ExecutionEnvironmentDescriptor>>, ApiError> {
    execution_blocking(move || {
        if query.refresh { host.executor.refresh_local_software()?; }
        host.executor.execution_environments()
    }).await.map(Json)
}

pub async fn register_environment(State(host): State<Host>, Json(definition): Json<aros_protocol::EnvironmentConfig>) -> Result<Json<aros_protocol::ExecutionEnvironmentDescriptor>, ApiError> {
    execution_blocking(move || host.executor.register_environment(definition)).await.map(Json)
}

pub async fn disable_environment(State(host): State<Host>, Json(reference): Json<aros_protocol::ExecutionEnvironmentRef>) -> Result<Json<aros_protocol::ExecutionEnvironmentDescriptor>, ApiError> {
    execution_blocking(move || host.executor.disable_environment(&reference)).await.map(Json)
}

pub async fn enable_environment(State(host): State<Host>, Json(reference): Json<aros_protocol::ExecutionEnvironmentRef>) -> Result<Json<aros_protocol::ExecutionEnvironmentDescriptor>, ApiError> {
    execution_blocking(move || host.executor.enable_environment(&reference)).await.map(Json)
}

#[cfg(test)]
mod tests {
    use super::Host;
    use aros_execution::LocalExecutor;
    use aros_harness::Harness;
    use aros_protocol::ExecutionBackendCapabilities;
    use axum::{
        body::{to_bytes, Body},
        http::{Request, StatusCode},
    };
    use std::sync::Arc;
    use tower::ServiceExt;

    #[tokio::test]
    async fn refreshing_an_existing_execution_catalog_restores_backend_lookup() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let executor =
            Arc::new(LocalExecutor::open(root.join("workspace"), root.join("execution")).unwrap());
        let harness = Harness::open(root.join("harness.sqlite"), executor.clone()).unwrap();
        let app = Host::new(harness, executor.clone()).router();
        let catalog = "System/infra/execution.json";
        executor.workspace().write(
            catalog,
            br#"{"_generated":"aros-software-view:v1","format_version":1,"availability_query":"/v1/execution/backends"}"#,
            None,
        ).unwrap();

        let get = |path: &str| {
            app.clone()
                .oneshot(Request::get(path).body(Body::empty()).unwrap())
        };
        let refresh = get("/v1/execution-environments?refresh=true")
            .await
            .unwrap();
        assert_eq!(refresh.status(), StatusCode::OK);

        let file = executor.workspace().open_read(catalog).unwrap();
        let view: serde_json::Value = serde_json::from_reader(file).unwrap();
        let response = get(view["availability_query"].as_str().unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        let backends: Vec<ExecutionBackendCapabilities> = serde_json::from_slice(&body).unwrap();
        assert!(backends.iter().any(|backend| backend.backend_id == "local"));
    }
}
