//! Process maintenance uses the existing admission flag, never a human pause.
use crate::Host;
use aros_protocol::ErrorInfo;
use axum::{
    extract::{Request, State},
    http::{Method, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    Json,
};

impl Host {
    /// Close every producer synchronously before awaiting active work. A shared
    /// server calls this for all accounts before waiting for the first one.
    pub fn begin_shutdown(&self) -> Result<(), String> {
        self.close_events();
        self.harness
            .begin_shutdown()
            .map_err(|error| error.to_string())
    }

    pub fn is_draining(&self) -> bool {
        *self.shutdown.borrow()
    }
}

pub(crate) async fn admission(State(host): State<Host>, request: Request, next: Next) -> Response {
    if host.is_draining() && !continuation(request.method(), request.uri().path()) {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(ErrorInfo {
                code: "host_draining".into(),
                message:
                    "The host is saving active work before shutdown; retry new work after restart"
                        .into(),
                retryable: true,
                ..Default::default()
            }),
        )
            .into_response();
    }
    next.run(request).await
}

fn continuation(method: &Method, path: &str) -> bool {
    if matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS) {
        return true;
    }
    if *method != Method::POST {
        return false;
    }
    let path = path
        .strip_prefix("/api/")
        .unwrap_or(path.trim_start_matches('/'));
    let parts = path.split('/').collect::<Vec<_>>();
    match parts.as_slice() {
        // Persist late messages, human controls and completed external tool
        // receipts. Harness admission is closed; none starts another Turn.
        ["v1", "runs", _, action] => matches!(
            *action,
            "input"
                | "pause"
                | "resume"
                | "cancel"
                | "context"
                | "context-policy"
                | "tool-results"
                | "tool-reconciliations"
                | "model"
                | "budget"
        ),
        ["v1", "run-domains", "control"] => true,
        ["v1", "runs", _, "attempts", _, "interrupt"] => true,
        ["v1", "jobs", _, "deliver"] => true,
        ["v1", "executions", _, "cancel"] | ["v1", "terminals", _, "close"] => true,
        _ => false,
    }
}
