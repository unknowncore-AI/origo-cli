//! Operation identity adds ownership to the original physical attempt ledger.
use super::{failure, vectors};
use crate::{
    store::{now, queries},
    Harness, HarnessError, Result,
};
use aros_protocol::{EmbeddingRequest, EmbeddingResponse, ErrorInfo, ModelConfig, Usage};
use aros_storage::{params, Connection, OptionalExtension, Sql};
use serde_json::{json, Value};
use uuid::Uuid;

const OPERATION: Sql<'static> = Sql::new(
    "embedding operation identity",
    "SELECT request FROM model_operations WHERE operation_key=?1",
    "SELECT request FROM model_operations WHERE operation_key=$1",
);
const LATEST: Sql<'static> = Sql::new("embedding physical result",
    "SELECT a.attempt_id,a.status,a.response,a.error,u.input_tokens,u.output_tokens,u.total_tokens FROM model_attempts a LEFT JOIN attempt_usage u ON u.attempt_id=a.attempt_id WHERE a.operation_key=?1 ORDER BY a.rowid DESC LIMIT 1",
    "SELECT a.attempt_id,a.status,a.response,a.error,u.input_tokens,u.output_tokens,u.total_tokens FROM model_attempts a LEFT JOIN attempt_usage u ON u.attempt_id=a.attempt_id WHERE a.operation_key=$1 ORDER BY a.row_order DESC LIMIT 1");

pub(super) fn waiting(request: &EmbeddingRequest, error: ErrorInfo) -> EmbeddingResponse {
    EmbeddingResponse {
        operation_id: request.operation_id.clone(),
        command_id: request.command_id.clone(),
        status: "waiting".into(),
        error: Some(error),
        ..Default::default()
    }
}

fn result(
    db: &Connection,
    key: &str,
    request: &EmbeddingRequest,
) -> Result<Option<EmbeddingResponse>> {
    let Some(row) = db.query(LATEST, [key])?.into_iter().next() else {
        return Ok(None);
    };
    let status: String = row.get(1)?;
    let raw: Option<String> = row.get(2)?;
    let error: Option<String> = row.get(3)?;
    Ok(Some(EmbeddingResponse {
        operation_id: request.operation_id.clone(),
        command_id: request.command_id.clone(),
        status: if status == "requesting" {
            "waiting".into()
        } else {
            status.clone()
        },
        attempt_id: Some(row.get(0)?),
        embeddings: if status == "completed" {
            Some(
                vectors(
                    &serde_json::from_str(raw.as_deref().unwrap_or("null"))?,
                    request,
                )
                .map_err(|error| HarnessError::Configuration(error.message))?,
            )
        } else {
            None
        },
        usage: Some(Usage {
            input_tokens: row.get(4)?,
            output_tokens: row.get(5)?,
            total_tokens: row.get(6)?,
        }),
        error: if status == "requesting" {
            Some(failure(
                "in_flight",
                "embedding attempt has no settled response yet",
                false,
            ))
        } else {
            error.map(|text| serde_json::from_str(&text)).transpose()?
        },
    }))
}

fn check_budget(
    db: &Connection,
    request: &EmbeddingRequest,
) -> Result<crate::budgets::GroupConfiguration> {
    let budget = crate::budgets::group_configuration(db, &request.budget_group_id)?;
    if budget.session_id.is_some()
        || budget.scope.user_id != request.scope.user_id
        || budget.scope.workspace_id != request.scope.workspace_id
        || budget.scope.project_id.is_some() && budget.scope.project_id != request.scope.project_id
    {
        return Err(HarnessError::Conflict(
            "embedding and workspace budget owners differ".into(),
        ));
    }
    Ok(budget)
}

pub(super) fn prepare(
    h: &Harness,
    key: &str,
    request: &EmbeddingRequest,
) -> Result<Option<EmbeddingResponse>> {
    let mut db = h
        .inner
        .store
        .connection
        .lock()
        .map_err(|_| HarnessError::LockPoisoned)?;
    let tx = db.transaction()?;
    check_budget(&tx, request)?;
    let mut value = serde_json::to_value(request)?;
    value.as_object_mut().unwrap().remove("retry_attempt_id");
    if let Some(saved) = tx
        .query_row(OPERATION, [key], |r| r.get::<_, String>(0))
        .optional()?
    {
        if serde_json::from_str::<Value>(&saved)? != value {
            return Err(HarnessError::Conflict(
                "embedding command reused with a different request".into(),
            ));
        }
    } else {
        tx.execute(Sql::new("save embedding command",
            "INSERT INTO model_operations(operation_key,request,budget_group_id,index_data) VALUES(?1,?2,?3,?4)",
            "INSERT INTO model_operations(operation_key,request,budget_group_id,index_data) VALUES($1,$2,$3,$4)"),
            params![key,serde_json::to_string(&value)?,request.budget_group_id,crate::store::content_index::model_operation(&value)])?;
    }
    let saved = result(&tx, key, request)?;
    tx.commit()?;
    if saved.as_ref().is_some_and(|result| {
        matches!(result.status.as_str(), "failed" | "interrupted")
            && request.retry_attempt_id.is_some()
            && request.retry_attempt_id == result.attempt_id
    }) {
        return Ok(None);
    }
    Ok(saved)
}

pub(super) fn body(request: &EmbeddingRequest) -> Value {
    let mut body = json!({"model":request.configuration.model,"input":request.input,"encoding_format":"float"});
    if let Some(dimensions) = request.configuration.dimensions {
        body["dimensions"] = json!(dimensions);
    }
    body
}

pub(super) fn admit(
    h: &Harness,
    key: &str,
    request: &EmbeddingRequest,
) -> Result<std::result::Result<String, EmbeddingResponse>> {
    admit_prepared(h, key, request, None)
}

fn admit_prepared(
    h: &Harness,
    key: &str,
    request: &EmbeddingRequest,
    measured: Option<u64>,
) -> Result<std::result::Result<String, EmbeddingResponse>> {
    let mut db = h
        .inner
        .store
        .connection
        .lock()
        .map_err(|_| HarnessError::LockPoisoned)?;
    let tx = db.transaction()?;
    let budget = check_budget(&tx, request)?;
    if crate::budgets::exhausted(&tx, &request.budget_group_id, budget.max_total_tokens)? {
        return Ok(Err(waiting(
            request,
            failure(
                "budget_exhausted",
                "workspace model token budget reached",
                true,
            ),
        )));
    }
    if h.inner
        .shutting_down
        .load(std::sync::atomic::Ordering::Acquire)
    {
        return Ok(Err(waiting(
            request,
            failure(
                "host_shutdown",
                "embedding admission waits for the host to resume",
                true,
            ),
        )));
    }
    let attempt = Uuid::new_v4().to_string();
    let config = &request.configuration;
    let model = ModelConfig {
        provider: config.provider.clone(),
        base_url: config.base_url.clone().unwrap_or_default(),
        model: config.model.clone(),
        credential_ref: config.credential_ref.clone(),
        pricing: config.pricing.clone(),
        ..Default::default()
    };
    let estimated = if let Some(limit) = budget.max_total_tokens {
        let estimate = crate::budgets::operation_estimate(&tx, &request.budget_group_id, &model, &body(request))?;
        let Some(tokens) = estimate.or(measured) else {
            // No route history. Measure outside the writer, then recheck the
            // allowance and competing requests in the admitting transaction.
            drop(tx);
            drop(db);
            let bpe = tiktoken_rs::o200k_base_singleton();
            let tokens = request.input.iter().map(|text| bpe.count_ordinary(text) as u64).sum();
            return admit_prepared(h, key, request, Some(tokens));
        };
        if let Some(pressure) = crate::budgets::group_reservation_pressure(&tx, &request.budget_group_id, limit, Some(tokens))? {
            return Ok(Err(waiting(request, crate::budgets::wait_error(vec![pressure], Some(tokens)))));
        }
        Some(tokens)
    } else { None };
    tx.execute(Sql::new("admit embedding attempt",
        "INSERT INTO model_attempts(attempt_id,operation_key,status,started_at,request) VALUES(?1,?2,'requesting',?3,?4)",
        "INSERT INTO model_attempts(attempt_id,operation_key,status,started_at,request) VALUES($1,$2,'requesting',$3,$4)"),
        params![attempt,key,now(),serde_json::to_string(&body(request))?])?;
    tx.execute(
        queries::INSERT_ATTEMPT_MODEL,
        params![attempt, serde_json::to_string(&model)?],
    )?;
    tx.execute(
        queries::INSERT_ATTEMPT_USAGE,
        params![attempt, Option::<String>::None],
    )?;
    tx.execute(Sql::new("reserve embedding request",
        "UPDATE attempt_usage SET estimated_total_tokens=?2 WHERE attempt_id=?1",
        "UPDATE attempt_usage SET estimated_total_tokens=$2 WHERE attempt_id=$1"), params![attempt,estimated])?;
    tx.commit()?;
    Ok(Ok(attempt))
}

pub(super) fn finish(
    h: &Harness,
    key: &str,
    request: &EmbeddingRequest,
    attempt: &str,
    raw: Option<&Value>,
    error: Option<&ErrorInfo>,
) -> Result<EmbeddingResponse> {
    let mut db = h
        .inner
        .store
        .connection
        .lock()
        .map_err(|_| HarnessError::LockPoisoned)?;
    let tx = db.transaction()?;
    tx.execute(Sql::new("settle embedding attempt",
        "UPDATE model_attempts SET status=?2,finished_at=?3,response=?4,error=?5 WHERE attempt_id=?1",
        "UPDATE model_attempts SET status=$2,finished_at=$3,response=$4,error=$5 WHERE attempt_id=$1"),
        params![attempt,if error.is_some() { "failed" } else { "completed" },now(),
            raw.map(serde_json::to_string).transpose()?,error.map(serde_json::to_string).transpose()?])?;
    let reported = crate::budgets::recover_attempt_usage(&tx, attempt)?;
    let released = if let Some(error) = error {
        crate::budgets::release_rejected(&tx, attempt, error)?
    } else { false };
    let ready = if released || reported.is_some_and(|usage| usage.total_tokens.is_some()) {
        crate::budgets::group_reservation_released(&tx, &request.budget_group_id, None)?
    } else { Vec::new() };
    crate::costs::record(&tx, attempt)?;
    let response =
        result(&tx, key, request)?.ok_or_else(|| HarnessError::NotFound(attempt.into()))?;
    tx.commit()?;
    h.inner.store.notify_states(&ready)?;
    Ok(response)
}

pub(super) fn recover(h: &Harness) -> Result<()> {
    let mut db = h
        .inner
        .store
        .connection
        .lock()
        .map_err(|_| HarnessError::LockPoisoned)?;
    let tx = db.transaction()?;
    let attempts = tx.query(Sql::new("interrupted embedding attempts",
        "SELECT attempt_id FROM model_attempts WHERE operation_key IS NOT NULL AND status='requesting'",
        "SELECT attempt_id FROM model_attempts WHERE operation_key IS NOT NULL AND status='requesting'"), [])?;
    for row in attempts {
        let attempt: String = row.get(0)?;
        tx.execute(queries::FAIL_ATTEMPT, params![attempt,"interrupted",now(),serde_json::to_string(&failure(
            "interrupted", "host stopped before recording the embedding response; provider usage is unknown", true))?])?;
        crate::budgets::recover_attempt_usage(&tx, &attempt)?;
        crate::costs::record(&tx, &attempt)?;
    }
    tx.commit()?;
    Ok(())
}
