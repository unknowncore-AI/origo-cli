use crate::{
    error::{execution_blocking, execution_json, ApiError},
    files::chunk_limit,
    Host,
};
use aros_execution::TerminalCommandWait;
use aros_protocol::*;
use axum::{
    extract::{
        ws::{Message as WsMessage, WebSocket, WebSocketUpgrade},
        Path, Query, State,
    },
    response::{IntoResponse, Response},
    Json,
};
use futures_util::future::BoxFuture;
use serde::{de::DeserializeOwned, Deserialize};
use std::time::Duration;

#[derive(Deserialize)]
pub struct ListQuery {
    backend_id: Option<String>,
    limit: Option<usize>,
    after: Option<String>,
}

pub async fn list(
    State(host): State<Host>,
    Query(query): Query<ListQuery>,
) -> Result<Json<ExecutionPage>, ApiError> {
    execution_blocking(move || host.executor.list_terminals(
        query.backend_id.as_deref(), query.limit.unwrap_or(100), query.after.as_deref(),
    )).await.map(Json)
}

pub async fn create(
    State(host): State<Host>,
    Json(request): Json<TerminalRequest>,
) -> Result<Json<ExecutionReceipt>, ApiError> {
    let prepared = crate::executions::bind_run(&host, request.execution, Some(request.size)).await?;
    execution_blocking(move || prepared.launch()).await.map(Json)
}

#[derive(Deserialize)]
pub struct AttachQuery {
    cursor: Option<u64>,
    max_bytes: Option<usize>,
}

pub async fn attach(
    State(host): State<Host>,
    Path(id): Path<String>,
    Query(query): Query<AttachQuery>,
) -> Result<Response, ApiError> {
    let limit = chunk_limit(query.max_bytes)?;
    execution_json(move || {
        host.executor
            .attach_terminal(&id, query.cursor.unwrap_or(0), limit)
    })
    .await
}

pub async fn input(
    State(host): State<Host>,
    Path(id): Path<String>,
    Json(request): Json<TerminalInputRequest>,
) -> Result<Json<TerminalInputReceipt>, ApiError> {
    terminal_command(move || host.executor.submit_terminal_input(&id, request))
        .await
        .map(Json)
}

pub async fn resize(
    State(host): State<Host>,
    Path(id): Path<String>,
    Json(size): Json<TerminalSize>,
) -> Result<Json<TerminalSize>, ApiError> {
    terminal_command(move || host.executor.submit_terminal_resize(&id, size))
        .await
        .map(Json)
}

async fn terminal_command<T: DeserializeOwned + Clone + Send + 'static>(
    submit: impl FnOnce() -> aros_execution::Result<TerminalCommandWait<T>> + Send + 'static,
) -> Result<T, ApiError> {
    let mut command = execution_blocking(submit).await?;
    loop {
        // Only receipt IO uses a blocking worker. Unread PTY input can wait for
        // seconds; it must not fill the pool shared by files and cancellation.
        let (observed, result) = execution_blocking(move || {
            let result = command.try_result()?;
            Ok((command, result))
        })
        .await?;
        command = observed;
        if let Some(result) = result {
            return Ok(result);
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

pub async fn close(
    State(host): State<Host>,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    host.control_executor.clone().execute(move || {
        Ok(Json(host.executor.request_close_terminal(&id)?).into_response())
    }).await
}

pub async fn websocket(
    State(host): State<Host>,
    Path(id): Path<String>,
    Query(query): Query<AttachQuery>,
    ws: WebSocketUpgrade,
) -> Result<impl IntoResponse, ApiError> {
    let limit = chunk_limit(query.max_bytes)?;
    let executor = host.executor.clone();
    let target = id.clone();
    let initial = execution_blocking(move || {
        executor.attach_terminal(&target, query.cursor.unwrap_or(0), limit)
    })
    .await?;
    Ok(ws
        .max_message_size(1024 * 1024)
        .on_upgrade(move |socket| connection(socket, host, id, initial, limit)))
}

async fn send(socket: &mut WebSocket, message: TerminalServerMessage) -> bool {
    // Attachments/output can contain a full byte page. Encoding their numeric
    // JSON arrays on an HTTP worker blocks unrelated interactive connections.
    let text = tokio::task::spawn_blocking(move || serde_json::to_string(&message)).await;
    match text {
        Ok(Ok(text)) => socket.send(WsMessage::Text(text.into())).await.is_ok(),
        Ok(Err(error)) => {
            tracing::error!(%error, "terminal response encoding failed");
            false
        }
        Err(error) => {
            tracing::error!(%error, "terminal response worker failed");
            false
        }
    }
}

async fn connection(
    mut socket: WebSocket,
    host: Host,
    id: String,
    initial: TerminalAttachment,
    limit: usize,
) {
    let mut cursor = initial.output.next_cursor;
    let mut backlog = cursor < initial.output.end_cursor;
    let mut state = (
        initial.receipt.status,
        initial.size.clone(),
        initial.writable,
    );
    let mut eof = initial.output.eof;
    if !send(
        &mut socket,
        TerminalServerMessage::Attached {
            attachment: initial,
        },
    )
    .await
    {
        return;
    }
    let mut shutdown = host.shutdown.subscribe();
    let mut poll = tokio::time::interval(Duration::from_millis(100));
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut pending: Option<BoxFuture<'static, Result<TerminalServerMessage, ApiError>>> = None;
    loop {
        if (eof && pending.is_none()) || *shutdown.borrow() {
            break;
        }
        tokio::select! {
            _ = shutdown.changed() => break,
            // Keep input/resize order while allowing output to progress during
            // the one outstanding acknowledgement. The native queue owns it.
            message = socket.recv(), if pending.is_none() => {
                let request = match message {
                    Some(Ok(WsMessage::Text(text))) => {
                        match tokio::task::spawn_blocking(move || serde_json::from_str::<TerminalClientMessage>(&text)).await {
                            Ok(result) => result.map_err(|error| ApiError::invalid(error.to_string())),
                            Err(error) => Err(ApiError::from(aros_execution::ExecutionError::Io(std::io::Error::other(error)))),
                        }
                    },
                    Some(Ok(WsMessage::Ping(data))) => { if socket.send(WsMessage::Pong(data)).await.is_err() { break; } continue; },
                    Some(Ok(WsMessage::Pong(_))) => continue,
                    Some(Ok(WsMessage::Close(_))) | Some(Err(_)) | None => break,
                    _ => Err(ApiError::invalid("terminal input must be a typed JSON text frame")),
                };
                let response: BoxFuture<'static, Result<TerminalServerMessage, ApiError>> = match request {
                    Ok(TerminalClientMessage::Input { input }) => {
                        let executor = host.executor.clone(); let target = id.clone();
                        Box::pin(async move {
                            terminal_command(move || executor.submit_terminal_input(&target, input)).await
                                .map(|receipt| TerminalServerMessage::InputAck { receipt })
                        })
                    },
                    Ok(TerminalClientMessage::Resize { size }) => {
                        let executor = host.executor.clone(); let target = id.clone();
                        Box::pin(async move {
                            terminal_command(move || executor.submit_terminal_resize(&target, size)).await
                                .map(|size| TerminalServerMessage::Resized { size })
                        })
                    },
                    Err(error) => Box::pin(async { Err(error) }),
                };
                pending = Some(response);
            },
            response = async { pending.as_mut().unwrap().await }, if pending.is_some() => {
                pending = None;
                let response = response.unwrap_or_else(|error| TerminalServerMessage::Error { error: error.1 });
                if !send(&mut socket, response).await { break; }
            },
            // Already committed pages need no timer. Each awaited read/send
            // keeps transport backpressure and the select remains fair to input.
            _ = async { if !backlog { poll.tick().await; } }, if !eof => {
                let executor = host.executor.clone(); let target = id.clone();
                let attachment = execution_blocking(move || executor.attach_terminal(&target, cursor, limit)).await;
                match attachment {
                    Ok(attachment) => {
                        cursor = attachment.output.next_cursor;
                        backlog = cursor < attachment.output.end_cursor;
                        eof = attachment.output.eof;
                        let next = (attachment.receipt.status, attachment.size.clone(), attachment.writable);
                        if state != next {
                            state = next;
                            if !send(&mut socket, TerminalServerMessage::Attached { attachment }).await { break; }
                        } else if !attachment.output.data.is_empty() || attachment.output.gap || eof {
                            if !send(&mut socket, TerminalServerMessage::Output { output: attachment.output }).await { break; }
                        }
                    },
                    Err(error) => { send(&mut socket, TerminalServerMessage::Error { error: error.1 }).await; break; },
                }
            },
        }
    }
    let _ = socket.send(WsMessage::Close(None)).await;
    // Dropping a connection never calls close_terminal; explicit HTTP close owns that intent.
}
