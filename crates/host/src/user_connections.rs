use crate::{error::{blocking, execution_blocking, ApiError}, request_json::RequestJson, Host};
use aros_protocol::{ComputeTarget, ComputeTargetWrite, CurrentNetworkSelection, ErrorInfo, NetworkConnection, NetworkConnectionWrite, UserConnections};
use axum::{body::Body, extract::{Path, State, OriginalUri, WebSocketUpgrade, ws::Message}, http::{HeaderMap, StatusCode, header}, response::{IntoResponse, Response}, Json};
use futures_util::{SinkExt, StreamExt};
use http_body_util::BodyExt;
use hyper_util::rt::TokioIo;
use std::{collections::BTreeMap, time::Duration};

mod desktop_transport;

pub async fn list(State(host): State<Host>) -> Result<Json<UserConnections>, ApiError> {
    execution_blocking(move || {
        let enabled = host.executor.user_connections_enabled();
        let (adapters, detail) = match host.executor.network_adapters() {
            Ok(adapters) => (adapters, (!enabled).then(|| "Personal network connections are not enabled on this deployment.".into())),
            Err(error) => {
                tracing::warn!(%error, "Connection adapter catalog could not be loaded");
                (Vec::new(), Some("The connection client catalog could not be loaded. Existing connections remain available.".into()))
            }
        };
        let view = UserConnections {
            enabled,
            detail,
            current_network_connection_id: host.executor.current_network_connection_id()?,
            adapters,
            networks: host.executor.network_connections()?,
            computers: host.executor.compute_targets()?,
        };
        if enabled {
            if let Err(error) = host.executor.publish_connection_guide(&view.networks, &view.computers, view.current_network_connection_id.as_deref()) {
                tracing::warn!(%error, "Connection guide could not be updated");
            }
        }
        Ok(view)
    }).await.map(Json)
}

pub async fn select_network(State(host): State<Host>, RequestJson(selection): RequestJson<CurrentNetworkSelection>) -> Result<Json<UserConnections>, ApiError> {
    let executor = host.executor.clone();
    execution_blocking(move || executor.set_current_network(selection)).await?;
    list(State(host)).await
}

pub async fn save_network(State(host): State<Host>, Path(id): Path<String>, RequestJson(value): RequestJson<NetworkConnectionWrite>) -> Result<Json<NetworkConnection>, ApiError> {
    if value.connection_id != id { return Err(ApiError::invalid("connection identity does not match the selected connection")); }
    execution_blocking(move || update_guide(&host.executor, host.executor.save_network_connection(value))).await.map(Json)
}

pub async fn connect(State(host): State<Host>, Path(id): Path<String>) -> Result<Json<NetworkConnection>, ApiError> {
    let executor = host.executor.clone();
    let selected = id.clone();
    let value = execution_blocking(move || executor.network_connections()?.into_iter().find(|item| item.connection_id == selected)
        .ok_or_else(|| aros_execution::ExecutionError::NotFound(selected))).await?;
    let harness = host.harness.clone();
    let credentials = blocking(move || {
        value.credential_refs.iter().map(|(name, reference)| {
            let reference = reference.strip_prefix("secret:").ok_or_else(|| aros_harness::HarnessError::InvalidRequest("select a saved credential".into()))?;
            let credential = harness.stored_credential_value(reference)?;
            let value = credential.api_key.ok_or_else(|| aros_harness::HarnessError::InvalidRequest("saved credential has no value".into()))?;
            Ok((name.clone(), value))
        }).collect::<aros_harness::Result<BTreeMap<_, _>>>()
    }).await?;
    execution_blocking(move || update_guide(&host.executor, host.executor.connect_network(&id, credentials))).await.map(Json)
}

pub async fn disconnect(State(host): State<Host>, Path(id): Path<String>) -> Result<Json<NetworkConnection>, ApiError> {
    execution_blocking(move || update_guide(&host.executor, host.executor.disconnect_network(&id))).await.map(Json)
}

pub async fn remove_network(State(host): State<Host>, Path(id): Path<String>) -> Result<StatusCode, ApiError> {
    execution_blocking(move || update_guide(&host.executor, host.executor.remove_network_connection(&id))).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn save_computer(State(host): State<Host>, Path(id): Path<String>, RequestJson(value): RequestJson<ComputeTargetWrite>) -> Result<Json<ComputeTarget>, ApiError> {
    let _update = host.connection_updates.lock().await;
    if value.target_id != id { return Err(ApiError::invalid("server identity does not match the selected server")); }
    let reference = value.credential_ref.strip_prefix("secret:").ok_or_else(|| ApiError::invalid("select a saved SSH credential"))?.to_owned();
    let harness = host.harness.clone();
    let credential = blocking(move || harness.stored_credential_value(&reference)).await?;
    let credential = credential.api_key.ok_or_else(|| ApiError::invalid("saved SSH credential has no value"))?;
    let executor = host.executor.clone();
    execution_blocking(move || update_guide(&executor, executor.save_compute_target(value, &credential))).await.map(Json)
}

pub async fn check_computer(State(host): State<Host>, Path(id): Path<String>) -> Result<Json<ComputeTarget>, ApiError> {
    execution_blocking(move || update_guide(&host.executor, host.executor.check_compute_target(&id))).await.map(Json)
}

pub async fn remove_computer(State(host): State<Host>, Path(id): Path<String>) -> Result<StatusCode, ApiError> {
    execution_blocking(move || update_guide(&host.executor, host.executor.remove_compute_target(&id))).await?;
    Ok(StatusCode::NO_CONTENT)
}

fn update_guide<T>(executor: &aros_execution::LocalExecutor, result: aros_execution::Result<T>) -> aros_execution::Result<T> {
    if let Err(error) = executor.refresh_connection_guide() {
        tracing::warn!(%error, "Connection guide could not be updated");
    }
    result
}

pub async fn browser(State(host): State<Host>, Path((id, path)): Path<(String, String)>, OriginalUri(uri): OriginalUri, headers: HeaderMap, ws: Result<WebSocketUpgrade, axum::extract::ws::rejection::WebSocketUpgradeRejection>) -> Result<Response, ApiError> {
    let document = path.ends_with(".html") && ws.is_err();
    let location = uri.to_string();
    let chinese = headers.get(header::ACCEPT_LANGUAGE).and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(',').next()).is_some_and(|value| value.trim().to_ascii_lowercase().starts_with("zh"));
    match proxy_browser(host, id, path, uri, ws).await {
        Err(error) if document => Ok(desktop_error_page(error, &location, chinese)),
        result => result,
    }
}

async fn proxy_browser(host: Host, id: String, path: String, uri: axum::http::Uri, ws: Result<WebSocketUpgrade, axum::extract::ws::rejection::WebSocketUpgradeRejection>) -> Result<Response, ApiError> {
    if path.split('/').any(|part| part == "..") || path.contains(['\\', '\r', '\n', '?', '#']) {
        return Err(ApiError::invalid("invalid connection browser path"));
    }
    let suffix = uri.query().map(|value| format!("?{value}")).unwrap_or_default();
    if let Ok(ws) = ws {
        if path != "websockify" { return Err(ApiError::invalid("unknown connection browser stream")); }
        let stream = desktop_transport::open(host.executor.clone(), &id).await?;
        let target = format!("ws://localhost/{path}{suffix}");
        let (remote, _) = tokio::time::timeout(Duration::from_secs(10), tokio_tungstenite::client_async(target, stream))
            .await.map_err(|error| {
                tracing::warn!(connection = %id, %error, "Connection desktop WebSocket timed out");
                desktop_unreachable(true)
            })?
            .map_err(|error| {
                tracing::warn!(connection = %id, %error, "Connection desktop WebSocket failed");
                desktop_unreachable(false)
            })?;
        return Ok(ws.protocols(["binary"]).on_upgrade(move |socket| async move {
            let (mut human_out, mut human_in) = socket.split();
            let (mut remote_out, mut remote_in) = remote.split();
            let send = async {
                while let Some(Ok(message)) = human_in.next().await {
                    let message = match message {
                        Message::Binary(value) => tokio_tungstenite::tungstenite::Message::Binary(value),
                        Message::Text(value) => tokio_tungstenite::tungstenite::Message::Text(value.to_string().into()),
                        Message::Ping(value) => tokio_tungstenite::tungstenite::Message::Ping(value),
                        Message::Pong(value) => tokio_tungstenite::tungstenite::Message::Pong(value),
                        Message::Close(_) => break,
                    };
                    if remote_out.send(message).await.is_err() { break }
                }
            };
            let receive = async {
                while let Some(Ok(message)) = remote_in.next().await {
                    let message = match message {
                        tokio_tungstenite::tungstenite::Message::Binary(value) => Message::Binary(value),
                        tokio_tungstenite::tungstenite::Message::Text(value) => Message::Text(value.to_string().into()),
                        tokio_tungstenite::tungstenite::Message::Ping(value) => Message::Ping(value),
                        tokio_tungstenite::tungstenite::Message::Pong(value) => Message::Pong(value),
                        _ => break,
                    };
                    if human_out.send(message).await.is_err() { break }
                }
            };
            tokio::select! { _ = send => {}, _ = receive => {} }
        }).into_response());
    }
    let stream = desktop_transport::open(host.executor.clone(), &id).await?;
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await
        .map_err(|error| {
            tracing::warn!(connection = %id, %error, "Connection desktop HTTP handshake failed");
            desktop_unreachable(false)
        })?;
    let identity = id.clone();
    let connection = desktop_transport::ConnectionTask(tokio::spawn(async move {
        if let Err(error) = connection.await {
            tracing::debug!(connection = %identity, %error, "Connection desktop HTTP transport closed");
        }
    }));
    let request = axum::http::Request::builder().uri(format!("/{path}{suffix}"))
        .header(header::HOST, "localhost").header(header::CONNECTION, "close")
        .body(Body::empty()).map_err(|_| ApiError::invalid("invalid connection browser path"))?;
    let result = tokio::time::timeout(Duration::from_secs(15), sender.send_request(request)).await
        .map_err(|error| {
            tracing::warn!(connection = %id, %error, "Connection desktop HTTP response timed out");
            desktop_unreachable(true)
        })?
        .map_err(|error| {
            tracing::warn!(connection = %id, %error, "Connection desktop HTTP request failed");
            desktop_unreachable(false)
        })?;
    let mut response = Response::builder().status(result.status()).header(header::CACHE_CONTROL, "no-store");
    if let Some(content_type) = result.headers().get(header::CONTENT_TYPE) { response = response.header(header::CONTENT_TYPE, content_type); }
    let mut body = result.into_body();
    let stream = async_stream::stream! {
        let _connection = connection;
        while let Some(frame) = body.frame().await {
            match frame {
                Ok(frame) => if let Ok(data) = frame.into_data() { yield Ok::<_, hyper::Error>(data); },
                Err(error) => {
                    tracing::warn!(connection = %id, %error, "Connection desktop HTTP response failed");
                    yield Err(error);
                    break;
                }
            }
        }
    };
    Ok(response.body(Body::from_stream(stream)).expect("valid connection browser response"))
}

fn desktop_unreachable(timeout: bool) -> ApiError {
    ApiError(if timeout { StatusCode::GATEWAY_TIMEOUT } else { StatusCode::BAD_GATEWAY }, ErrorInfo {
        code: if timeout { "connection_desktop_timeout" } else { "connection_desktop_unreachable" }.into(),
        message: if timeout {
            "The connection desktop did not respond. The client may still be running; check its connection and retry."
        } else {
            "The product could not reach the connection desktop. Check the client connection and retry."
        }.into(),
        retryable: true,
        ..Default::default()
    })
}

fn desktop_error_page(error: ApiError, location: &str, chinese: bool) -> Response {
    let escape = |value: &str| value.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;");
    let (language, title, message, help, retry) = if chinese {
        let message = match error.1.code.as_str() {
            "connection_desktop_timeout" => "连接桌面响应超时，请重试。",
            "connection_desktop_unreachable" => "暂时无法连接客户端桌面，请重试。",
            _ => &error.1.message,
        };
        ("zh", "连接桌面暂时不可用", message, "本次访问没有重启客户端。你可以返回连接页面查看当前状态。", "重试")
    } else {
        ("en", "Connection desktop unavailable", error.1.message.as_str(),
            "Your connection was not restarted. You can return to Connections to check its current state.", "Retry")
    };
    let message = escape(message);
    let location = escape(location);
    let body = format!(r#"<!doctype html><html lang="{language}"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>{title}</title>
<style>html{{color-scheme:light dark}}body{{margin:0;padding:24px;font:16px/1.6 system-ui,sans-serif;min-height:100vh;box-sizing:border-box;display:grid;place-items:center}}main{{max-width:32rem}}h1{{font-size:22px;line-height:1.3}}p{{margin:16px 0}}a{{color:LinkText}}a:focus-visible{{outline:2px solid currentColor;outline-offset:4px}}</style></head>
<body><main><h1>{title}</h1><p>{message}</p><p>{help}</p><a href="{location}">{retry}</a></main></body></html>"#);
    Response::builder().status(error.0)
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from(body)).expect("valid connection desktop error page")
}
