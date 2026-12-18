use crate::{error::execution_blocking, request_json::RequestJson, ApiError, Host};
use axum::{extract::State, http::StatusCode, Json};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeMap, time::Duration};

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SmtpRequest {
    host: String,
    port: u16,
    tls: SmtpTls,
    from_address: String,
    to_address: String,
    message_base64: String,
    username: Option<String>,
    secret: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum SmtpTls {
    Plain,
    Starttls,
    Tls,
}

pub(crate) async fn smtp(
    State(host): State<Host>,
    RequestJson(input): RequestJson<SmtpRequest>,
) -> Result<Json<Value>, ApiError> {
    if input.host.is_empty() || input.port == 0 || input.message_base64.len() > 128 * 1024 {
        return Err(ApiError::invalid(
            "SMTP requires a destination and a bounded notification message",
        ));
    }
    let request = host.executor.product_worker_request(
        "aros_research.notifications.smtp_worker",
        Default::default(),
    )?;
    let prepared = host.executor.prepare_stdio(
        &request.command,
        host.executor.workspace().root(),
        &BTreeMap::new(),
    )?;
    let mut body = serde_json::to_vec(&input).map_err(aros_execution::ExecutionError::from)?;
    body.push(b'\n');
    let result =
        execution_blocking(move || prepared.capture(body, Duration::from_secs(30), 8192)).await?;
    if !result.status.success() {
        let mut error = missing_acknowledgement();
        error.1.message = format!("SMTP worker exited without a delivery acknowledgement ({})", result.status);
        return Err(error);
    }
    let value: Value =
        serde_json::from_slice(&result.stdout).map_err(|_| missing_acknowledgement())?;
    Ok(Json(value))
}

fn missing_acknowledgement() -> ApiError {
    ApiError(
        StatusCode::BAD_GATEWAY,
        aros_protocol::ErrorInfo {
            code: "smtp_acknowledgement_missing".into(),
            message: "SMTP worker exited without a delivery acknowledgement".into(),
            ..Default::default()
        },
    )
}
