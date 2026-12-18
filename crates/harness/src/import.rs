//! A source owner freezes research state before handing it to this ledger.
//! Import never dispatches a model, replays a tool, or adopts an old executor.
pub(crate) mod queries;
#[cfg(test)]
mod tests;

use crate::{commands, costs, store, Harness, HarnessError, Result};
use aros_protocol::*;
use aros_storage::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::collections::BTreeSet;

pub(crate) fn initialize(db: &Connection) -> Result<()> {
    db.execute_batch(queries::SCHEMA)?;
    Ok(())
}

fn invalid(message: &str) -> HarnessError {
    HarnessError::InvalidRequest(message.into())
}

fn validate(request: &RunImportRequest) -> Result<()> {
    commands::validate_id(&request.command_id, "command_id")?;
    commands::validate_spec(&request.spec)?;
    if request.source.identity.trim().is_empty()
        || request.source.sha256.len() != 64
        || !request.source.sha256.bytes().all(|c| c.is_ascii_hexdigit())
        || request.created_at.is_empty()
    {
        return Err(invalid(
            "import needs an immutable source identity, SHA-256 and original creation time",
        ));
    }
    if matches!(
        request.status,
        RunStatus::Ready | RunStatus::Running | RunStatus::Cancelling
    ) || (request.status == RunStatus::Completed && request.result.is_none())
    {
        return Err(invalid(
            "import requires a stopped or terminal state; completion needs its original result",
        ));
    }
    if request.status == RunStatus::Waiting
        && !matches!(
            request.waiting_reason.as_deref(),
            Some("human" | "external_tools" | "uncertain_tool" | "budget" | "budget_group")
        )
    {
        return Err(invalid(
            "import recoverable model work as paused, without automatic dispatch",
        ));
    }
    let mut turns = BTreeSet::new();
    let mut ordinals = BTreeSet::new();
    for turn in &request.turns {
        commands::validate_id(&turn.turn_id, "turn_id")?;
        if !turns.insert(turn.turn_id.as_str())
            || !ordinals.insert(turn.ordinal)
            || turn.ordinal == 0
            || turn.ordinal > request.turn_count
        {
            return Err(invalid(
                "imported turns need unique identities and actual ordinals within turn_count",
            ));
        }
    }
    let mut attempts = BTreeSet::new();
    let mut sources = BTreeSet::new();
    for attempt in &request.attempts {
        commands::validate_id(&attempt.attempt_id, "attempt_id")?;
        if !attempts.insert(attempt.attempt_id.as_str())
            || attempt.source_attempt_id.is_empty()
            || !sources.insert(attempt.source_attempt_id.as_str())
            || !matches!(
                attempt.status.as_str(),
                "completed" | "failed" | "interrupted" | "unknown"
            )
        {
            return Err(invalid(
                "physical attempts need unique source identities and a non-running observed status",
            ));
        }
        if attempt
            .turn_id
            .as_deref()
            .is_some_and(|id| !turns.contains(id))
            || (attempt.turn_id.is_some() && attempt.started_at.as_deref().unwrap_or("").is_empty())
        {
            return Err(invalid(
                "associated attempts need an exact imported Turn and recorded start time",
            ));
        }
        let usage = &attempt.usage;
        if let (Some(input), Some(output), Some(total)) =
            (usage.input_tokens, usage.output_tokens, usage.total_tokens)
        {
            if input.checked_add(output).is_none_or(|sum| total < sum) {
                return Err(invalid(
                    "imported total usage cannot be less than recorded input plus output",
                ));
            }
        }
    }
    let mut calls = BTreeSet::new();
    for tool in &request.tools {
        commands::validate_id(&tool.call.tool_call_id, "tool_call_id")?;
        if !turns.contains(tool.turn_id.as_str())
            || !calls.insert(tool.call.tool_call_id.as_str())
            || !matches!(
                tool.status.as_str(),
                "completed" | "uncertain" | "human" | "external"
            )
            || ((tool.status == "completed") != tool.result.is_some())
        {
            return Err(invalid("import tools with an exact Turn and either a receipt or an explicit unresolved state"));
        }
        if tool.result.as_ref().is_some_and(|result| {
            result.tool_call_id != tool.call.tool_call_id || result.execution_id.is_some()
        }) {
            return Err(invalid(
                "imported receipts must match their call and cannot adopt execution identities",
            ));
        }
        if request.status.is_terminal() && tool.result.is_none() {
            return Err(invalid(
                "a terminal imported Run cannot hide unresolved tools",
            ));
        }
    }
    let mut messages = BTreeSet::new();
    if request
        .messages
        .iter()
        .any(|m| m.message_id.is_empty() || !messages.insert(m.message_id.as_str()))
    {
        return Err(invalid("imported messages need unique original identities"));
    }
    let mut inputs = BTreeSet::new();
    if request
        .inputs
        .iter()
        .any(|i| i.message.message_id.is_empty() || !inputs.insert(i.message.message_id.as_str()))
    {
        return Err(invalid("imported input identities must be unique"));
    }
    Ok(())
}

fn encoded(value: &Option<Value>) -> Result<Option<String>> {
    value
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(Into::into)
}

impl Harness {
    pub fn import_run(&self, request: RunImportRequest) -> Result<RunSnapshot> {
        validate(&request)?;
        crate::scope_paths::directory(&request.spec.working_directory)?;
        if std::fs::canonicalize(&request.spec.workspace_root)?
            != self.inner.executor.workspace().root()
        {
            return Err(invalid(
                "import workspace_root does not match the bound executor",
            ));
        }
        let command = json!({"op":"import_run", "request":request});
        let mut payload = serde_json::to_value(&request)?;
        payload.as_object_mut().unwrap().remove("command_id");
        let payload = serde_json::to_string(&payload)?;
        let mut connection = self
            .inner
            .store
            .connection
            .lock()
            .map_err(|_| HarnessError::LockPoisoned)?;
        let tx = connection.transaction()?;
        crate::purge::check_admission(&tx, &request.spec)?;
        if let Some(saved) = commands::existing_command(&tx, &request.command_id, &command)? {
            return Ok(saved);
        }
        let previous: Option<(String, String)> = tx
            .query_row(queries::SOURCE, [&request.source.identity], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()?;
        if let Some((previous, saved)) = previous {
            if previous != payload {
                return Err(HarnessError::Conflict(
                    "source identity already imported with different state or destination".into(),
                ));
            }
            let snapshot = serde_json::from_str(&saved)?;
            commands::record_command(&tx, &request.command_id, &command, &snapshot)?;
            tx.commit()?;
            return Ok(snapshot);
        }
        if tx.query_row(store::queries::RUN_EXISTS, [&request.spec.run_id], |r| {
            r.get::<_, bool>(0)
        })? {
            return Err(HarnessError::Conflict(
                "import cannot replace an existing Run".into(),
            ));
        }
        let mut snapshot = RunSnapshot {
            spec: request.spec.clone(),
            status: request.status,
            waiting_reason: request.waiting_reason.clone(),
            turn_count: request.turn_count,
            messages: request.messages.clone(),
            result: request.result.clone(),
            created_at: request.created_at.clone(),
            updated_at: store::now(),
            ..Default::default()
        };
        store::insert_snapshot(&tx,&snapshot)?;
        if request.session_pause && !request.status.is_terminal() {
            let session = request
                .spec
                .domain
                .session_id
                .as_ref()
                .ok_or_else(|| invalid("session_pause needs a Session identity"))?;
            let domain = json!([
                request.spec.scope.user_id,
                request.spec.scope.workspace_id,
                session
            ])
            .to_string();
            let state: Option<String> = tx
                .query_row(store::queries::DOMAIN_STATE, [&domain], |r| r.get(0))
                .optional()?;
            if request.status != RunStatus::Paused || state.as_deref() != Some("paused") {
                return Err(invalid(
                    "session_pause import requires the original domain pause receipt",
                ));
            }
            tx.execute(
                store::queries::UPSERT_PRIOR_PAUSE,
                params![
                    request.spec.run_id,
                    json!({"status":"ready","waiting_reason":null}).to_string()
                ],
            )?;
            snapshot.waiting_reason = Some("domain_pause".into());
        }
        if let Some(group) = &request.spec.budget_group_id {
            crate::budgets::bind(&tx, &request.spec.run_id, group, &request.spec.scope, request.spec.domain.session_id.as_deref())?;
        }
        for turn in &request.turns {
            tx.execute(
                queries::INSERT_TURN,
                params![
                    turn.turn_id,
                    request.spec.run_id,
                    turn.ordinal,
                    serde_json::to_string(&turn.request)?,
                    encoded(&turn.response)?
                ],
            )?;
        }
        for attempt in &request.attempts {
            if let Some(turn) = &attempt.turn_id {
                tx.execute(
                    queries::INSERT_ATTEMPT,
                    params![
                        attempt.attempt_id,
                        turn,
                        attempt.status,
                        attempt.started_at,
                        attempt.finished_at,
                        encoded(&attempt.request)?,
                        encoded(&attempt.response)?,
                        encoded(&attempt.error)?
                    ],
                )?;
                if let Some(model) = &attempt.model {
                    tx.execute(
                        store::queries::INSERT_ATTEMPT_MODEL,
                        params![attempt.attempt_id, serde_json::to_string(model)?],
                    )?;
                }
                tx.execute(
                    queries::INSERT_USAGE,
                    params![
                        attempt.attempt_id,
                        request.spec.run_id,
                        attempt.usage.input_tokens,
                        attempt.usage.output_tokens,
                        attempt.usage.total_tokens
                    ],
                )?;
                costs::record(&tx, &attempt.attempt_id)?;
            } else {
                // The source did not retain a Turn association. Keep the actual
                // physical call without inventing a model request or pricing it.
                let cost = AttemptCost {
                    attempt_id: attempt.attempt_id.clone(),
                    provider: attempt.model.as_ref().map_or("", |m| &m.provider).into(),
                    model: attempt.model.as_ref().map_or("", |m| &m.model).into(),
                    reason: Some("imported_price_not_mapped".into()),
                    cache: Some(costs::cache::reported(
                        attempt.model.as_ref().map_or("", |m| m.provider.as_str()),
                        attempt.response.as_ref().unwrap_or(&serde_json::Value::Null))),
                    ..Default::default()
                };
                tx.execute(
                    queries::INSERT_UNATTRIBUTED,
                    params![
                        attempt.attempt_id,
                        request.spec.run_id,
                        request.source.identity,
                        attempt.source_attempt_id,
                        attempt.status,
                        attempt.usage.input_tokens,
                        attempt.usage.output_tokens,
                        attempt.usage.total_tokens,
                        serde_json::to_string(attempt)?,
                        serde_json::to_string(&cost)?
                    ],
                )?;
            }
        }
        for tool in &request.tools {
            tx.execute(
                queries::INSERT_TOOL,
                params![
                    tool.call.tool_call_id,
                    request.spec.run_id,
                    tool.turn_id,
                    tool.position,
                    serde_json::to_string(&tool.call)?,
                    tool.status,
                    tool.result
                        .as_ref()
                        .map(serde_json::to_string)
                        .transpose()?,
                    crate::store::content_index::tool(&tool.call, tool.result.as_ref())?
                ],
            )?;
        }
        for input in &request.inputs {
            tx.execute(
                queries::INSERT_INPUT,
                params![
                    input.message.message_id,
                    request.spec.run_id,
                    serde_json::to_string(&input.message)?,
                    i64::from(input.applied),
                    input.ordinal
                ],
            )?;
        }
        store::emit(
            &tx,
            &mut snapshot,
            RunEventKind::Created,
            json!({"command_id":request.command_id,"import_source":request.source,"execution_adopted":false}),
        )?;
        store::save_snapshot(&tx, &snapshot)?;
        tx.execute(
            queries::INSERT_SOURCE,
            params![
                request.source.identity,
                request.source.sha256,
                request.spec.run_id,
                payload,
                serde_json::to_string(&snapshot)?
            ],
        )?;
        commands::record_command(&tx, &request.command_id, &command, &snapshot)?;
        tx.commit()?;
        self.inner.store.notify_state_change()?;
        Ok(snapshot)
    }
}
