//! Explicit research-owned context selection. No summarizer or implicit pruning.
use std::collections::{BTreeMap, BTreeSet};

use aros_protocol::*;
use aros_storage::{params, OptionalExtension};
use serde_json::json;

use crate::{
    check_revision, existing_command,
    model::ModelClient,
    record_command, recovery,
    store::{emit, now},
    validate_id, Harness, HarnessError, Result,
};

impl Harness {
    /// Replace the next model context at a fully stopped, closed-tool boundary.
    /// The research owner supplies every selected block and an opaque checkpoint
    /// reference. No content is summarized, translated, or silently removed here.
    ///
    /// Old retryable Turns keep their original requests and physical attempts;
    /// they become superseded_context so resume creates a new logical Turn.
    /// Counters, usage, completed tools, and unapplied human inputs are retained.
    /// Both paused and waiting Runs require a later explicit resume command.
    pub fn update_context_command(
        &self,
        id: &str,
        request: ContextUpdateRequest,
    ) -> Result<RunSnapshot> {
        validate_id(&request.command_id, "command_id")?;
        validate_id(&request.source_ref, "source_ref")?;
        validate_messages(&request.messages)?;
        let value = json!({"op":"update_context","run_id":id,"request":request});
        // A paused state can coexist briefly with a driver holding an admitted
        // or cached request. Hold this gate through the transaction, preventing
        // a new driver from claiming the Run until the new context is committed.
        let driving = self
            .inner
            .driving
            .lock()
            .map_err(|_| HarnessError::LockPoisoned)?;
        self.inner.store.mutate(id, |transaction, snapshot| {
            if let Some(receipt) = existing_command(transaction, &request.command_id, &value)? {
                return Ok(receipt);
            }
            check_revision(snapshot, request.expected_revision)?;
            if request.initial_context_refresh.unwrap_or(false) && snapshot.turn_count != 0 {
                return Err(HarnessError::InvalidRequest("initial context preparation precedes the first model turn".into()));
            }
            if !matches!(snapshot.status, RunStatus::Paused | RunStatus::Waiting) {
                return Err(HarnessError::Conflict("replace context at a paused or waiting boundary".into()));
            }
            if driving.contains(id) {
                return Err(HarnessError::Conflict("wait for the active Run driver to reach its stopped boundary".into()));
            }
            let requesting: bool = transaction.query_row(
                crate::store::queries::HAS_REQUESTING_ATTEMPT,
                [id], |row| row.get(0),
            )?;
            if requesting {
                return Err(HarnessError::Conflict("an admitted model attempt has not settled".into()));
            }
            let open_tools: bool = transaction.query_row(
                crate::store::queries::HAS_PENDING_TOOLS,
                [id], |row| row.get(0),
            )?;
            if open_tools {
                return Err(HarnessError::Conflict("context replacement requires all tool calls to have committed results".into()));
            }
            let selected: BTreeMap<_, _> = request.messages.iter().map(|message| (message.message_id.as_str(), message)).collect();
            for original in &snapshot.messages {
                if selected.get(original.message_id.as_str()).is_some_and(|message| **message != *original) {
                    return Err(HarnessError::InvalidRequest("changed context messages require new message IDs".into()));
                }
            }
            // Validate the actual selected route without resolving credentials
            // or making a model call. Opaque native blocks stay in their dialect.
            let mut routed_spec = snapshot.spec.clone();
            routed_spec.model = recovery::selected_model(snapshot)?.clone();
            ModelClient::request_body(&routed_spec, &request.messages)?;

            let mut inputs = transaction.prepare(crate::store::queries::PENDING_INPUT_IDS)?;
            let pending = inputs.query_map([id], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            for (message_id, body) in pending {
                if let Some(message) = selected.get(message_id.as_str()) {
                    if serde_json::from_str::<Message>(&body)? != **message {
                        return Err(HarnessError::Conflict("a queued human message cannot be replaced with different content".into()));
                    }
                    transaction.execute(crate::store::queries::APPLY_RUN_INPUT, params![id, message_id])?;
                }
            }
            let mut turns = transaction.prepare(crate::store::queries::RETRYABLE_TURNS)?;
            let superseded_turn_ids = turns.query_map([id], |row| row.get::<_, String>(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let next_version = snapshot.context_version.checked_add(1)
                .ok_or_else(|| HarnessError::Conflict("context version is exhausted".into()))?;
            let archive = ContextArchive {
                run_id: id.into(), context_version: snapshot.context_version,
                source_ref: snapshot.context_source_ref.clone(), archived_at: now(),
                messages: std::mem::replace(&mut snapshot.messages, request.messages.clone()),
                superseded_turn_ids,
            };
            // Additive storage belongs to this command and shares the existing
            // Harness transaction/owner. Older databases need no second writer.
            transaction.execute_batch(crate::store::queries::CONTEXT_SCHEMA)?;
            transaction.execute(crate::store::queries::INSERT_CONTEXT,
                params![id, archive.context_version, snapshot.turn_count, serde_json::to_string(&archive)?])?;
            transaction.execute(crate::store::queries::SUPERSEDE_CONTEXT, [id])?;
            snapshot.context_version = next_version;
            snapshot.context_source_ref = Some(request.source_ref.clone());
            let mut changed = json!({
                "command_id":request.command_id, "context_version":next_version,
                "source_ref":request.source_ref, "archived_context_version":archive.context_version,
                "previous_message_count":archive.messages.len(), "message_count":snapshot.messages.len(),
                "superseded_turn_ids":archive.superseded_turn_ids,
            });
            if request.initial_context_refresh.unwrap_or(false) {
                changed["initial_context_refresh"] = json!(true);
            }
            emit(transaction, snapshot, RunEventKind::ContextChanged, changed)?;
            record_command(transaction, &request.command_id, &value, snapshot)?;
            Ok(snapshot.clone())
        })
    }

    /// Retrieve one immutable former active context. Versions 0..current-1 are
    /// archived; the current context is always available in get_run().messages.
    pub fn context_archive(&self, id: &str, version: u64) -> Result<ContextArchive> {
        let body: Option<String> = {
            let connection = self.inner.store.reader()?;
            let exists: bool = connection.query_row(
                crate::store::queries::HAS_CONTEXT_SCHEMA, [], |row| row.get(0),
            )?;
            if exists {
                connection.query_row(
                    crate::store::queries::CONTEXT_ARCHIVE,
                    params![id, version],
                    |row| row.get(0),
                ).optional()?
            } else {
                None
            }
        };
        // Old native context can be large. Decode outside both the write
        // connection and the reader lease while other Runs continue advancing.
        body.map(|body| serde_json::from_str::<ContextArchive>(&body))
            .transpose()?
            .ok_or_else(|| {
                HarnessError::NotFound(format!(
                    "context version {version} is not archived for this Run"
                ))
            })
    }

    /// An old assistant reply cannot complete a newly selected context even if
    /// its last message is an assistant summary. Completion follows a Turn
    /// actually started after this context boundary, not a role-name heuristic.
    pub(crate) fn context_allows_completion(&self, snapshot: &RunSnapshot) -> Result<bool> {
        if snapshot.context_version == 0 {
            return Ok(true);
        }
        let connection = self.inner.store.reader()?;
        let boundary: u32 = connection.query_row(
            crate::store::queries::CONTEXT_BOUNDARY,
            params![snapshot.spec.run_id, snapshot.context_version - 1],
            |row| row.get(0),
        )?;
        Ok(snapshot.turn_count > boundary)
    }
}

fn validate_messages(messages: &[Message]) -> Result<()> {
    if messages.is_empty() {
        return Err(HarnessError::InvalidRequest(
            "replacement context must contain messages".into(),
        ));
    }
    let mut ids = BTreeSet::new();
    let mut call_ids = BTreeSet::new();
    let mut pending = BTreeSet::new();
    for message in messages {
        validate_id(&message.message_id, "message_id")?;
        if !ids.insert(message.message_id.as_str()) {
            return Err(HarnessError::InvalidRequest(
                "context message IDs must be unique".into(),
            ));
        }
        if message.role == MessageRole::Tool {
            if !message.tool_calls.is_empty()
                || !message
                    .tool_call_id
                    .as_deref()
                    .is_some_and(|id| pending.remove(id))
            {
                return Err(HarnessError::InvalidRequest(
                    "tool result must close one preceding unanswered tool call".into(),
                ));
            }
        } else {
            if !pending.is_empty() {
                return Err(HarnessError::InvalidRequest(
                    "all tool results must precede the next non-tool message".into(),
                ));
            }
            if message.tool_call_id.is_some()
                || (!message.tool_calls.is_empty() && message.role != MessageRole::Assistant)
            {
                return Err(HarnessError::InvalidRequest(
                    "tool associations require assistant calls followed by tool results".into(),
                ));
            }
            for call in &message.tool_calls {
                validate_id(&call.tool_call_id, "tool_call_id")?;
                if !call_ids.insert(call.tool_call_id.as_str()) {
                    return Err(HarnessError::InvalidRequest(
                        "context tool call IDs must be unique".into(),
                    ));
                }
                pending.insert(call.tool_call_id.as_str());
            }
        }
    }
    if !pending.is_empty() {
        return Err(HarnessError::InvalidRequest(
            "replacement context ends with unanswered tool calls".into(),
        ));
    }
    Ok(())
}
