//! Natural response completion preserves late human input and native partials.
//! Research completion remains the responsibility of the domain caller.
use crate::{
    commands::usage_for, model::ModelClient, recovery, store::emit, Harness, Result,
};
use aros_protocol::*;
use aros_storage::params;
use serde_json::{json, Value};

impl Harness {
    pub(super) fn has_final_answer(&self, snapshot: &RunSnapshot) -> Result<bool> {
        let id = &snapshot.spec.run_id;
        if !self.context_allows_completion(snapshot)? {
            return Ok(false);
        }
        // A user message applied after a final answer still receives a response
        // in this live Run. New input after terminal completion needs a successor.
        if snapshot.turn_count == 0 {
            return Ok(false);
        }
        let connection = self.inner.store.reader()?;
        let (assistant, raw, provider): (bool, Option<String>, Option<String>) =
            connection.query_row(crate::store::queries::ANSWER_BOUNDARY, [id], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })?;
        drop(connection);
        if !assistant {
            return Ok(false);
        }
        Ok(raw
            .map(|raw| serde_json::from_str::<Value>(&raw))
            .transpose()?
            .is_some_and(|raw| {
                ModelClient::is_final_response(
                    provider.as_deref().unwrap_or(&recovery::selected_model(&snapshot)
                        .unwrap_or(&snapshot.spec.model).provider),
                    &raw,
                )
            }))
    }

    pub(super) fn finish_completed(&self, id: &str) -> Result<()> {
        // Assemble native partial-response content outside the shared database
        // lock. Control/input changes are rechecked against this exact revision
        // before the result, terminal state and event commit together.
        let (revision, messages) = self.inner.store.completion_input(id)?;
        let content = crate::output_continuation::result_content(&messages);
        self.inner.store.mutate_state(id, |transaction, snapshot| {
            if snapshot.status != RunStatus::Running || snapshot.revision != revision {
                return Ok(());
            }
            let pending_input: bool =
                transaction.query_row(crate::store::queries::HAS_INPUTS, [id], |row| row.get(0))?;
            if pending_input {
                return Ok(());
            }
            let mut statement = transaction.prepare(crate::store::queries::TOOL_ASSETS)?;
            let values = statement
                .query_map([id], |row| row.get::<_, String>(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let mut assets = Vec::new();
            for value in values {
                assets.extend(serde_json::from_str::<Vec<AssetRef>>(&value)?);
            }
            snapshot.result = Some(RunResult {
                content,
                assets,
                usage: usage_for(transaction, id)?,
            });
            transaction.execute(
                crate::store::queries::UPSERT_RUN_CONTEXT,
                params![id, "result", serde_json::to_string(&snapshot.result)?],
            )?;
            snapshot.status = RunStatus::Completed;
            snapshot.pending_model_update = None;
            snapshot.waiting_reason = None;
            snapshot.error = None;
            emit(
                transaction,
                snapshot,
                RunEventKind::Completed,
                json!({"result":snapshot.result}),
            )?;
            Ok(())
        })
    }
}
