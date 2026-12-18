//! Older versions saved prepared requests but omitted their runtime additions
//! from native history. Recover only additions witnessed by those requests.
use super::USAGE_EXTENSION;
use crate::{model::ModelClient, recovery, store, Harness, Result};
use aros_protocol::{ContentBlock, Message, MessageRole, RunEventKind, RunSnapshot, RunSpec};
use aros_storage::{params, OptionalExtension, Sql};
use serde_json::{json, Value};

fn same_prefix(left: &Value, right: &Value) -> bool {
    ["system", "tools", "messages"]
        .iter()
        .all(|key| left[*key] == right[*key])
}

fn saved_usage(value: &Value, run: &str) -> Option<(String, Value)> {
    if value["type"] == "text" {
        let text = value["text"].as_str()?;
        let facts: Value =
            serde_json::from_str(text.strip_prefix("\nRuntime usage observation\n")?).ok()?;
        if facts["kind"] == "runtime_usage"
            && facts["source"] == "harness"
            && facts["run_id"] == run
        {
            return Some((text.into(), facts));
        }
    }
    value
        .get("content")
        .and_then(Value::as_array)?
        .iter()
        .rev()
        .find_map(|block| saved_usage(block, run))
}

fn restore_tail(
    spec: &RunSpec,
    mut messages: Vec<Message>,
    saved: &Value,
    turn: u32,
) -> Result<Option<Vec<Message>>> {
    let original = ModelClient::request_body(spec, &messages)?;
    if same_prefix(&original, saved) {
        return Ok(Some(messages));
    }
    messages.extend(crate::output_continuation::instruction(&messages));
    if let Some(message) = messages
        .last_mut()
        .filter(|m| matches!(m.role, MessageRole::User | MessageRole::Tool))
    {
        if !message.provider_extensions.contains_key(USAGE_EXTENSION) {
            if let Some((text, facts)) = saved["messages"]
                .as_array()
                .and_then(|m| m.last())
                .and_then(|m| saved_usage(m, &spec.run_id))
            {
                message.provider_extensions.insert(
                    USAGE_EXTENSION.into(),
                    json!({"content_index":message.content.len(),"facts":facts}),
                );
                message.content.push(ContentBlock::Text { text });
            }
        }
    }
    let current = ModelClient::request_body(spec, &messages)?;
    if same_prefix(&current, saved) {
        return Ok(Some(messages));
    }
    // Finalization was another request-only suffix. Retain its exact recorded
    // text and source, never re-create it from today's policy or budget.
    if current["system"] != saved["system"] || current["tools"] != saved["tools"] {
        return Ok(None);
    }
    let (Some(actual), Some(expected)) =
        (current["messages"].as_array(), saved["messages"].as_array())
    else {
        return Ok(None);
    };
    let Some(last) = actual.len().checked_sub(1) else {
        return Ok(None);
    };
    if actual.len() != expected.len()
        || actual[..last] != expected[..last]
        || actual[last]["role"] != "user"
        || expected[last]["role"] != "user"
    {
        return Ok(None);
    }
    let (Some(actual), Some(expected)) = (
        actual[last]["content"].as_array(),
        expected[last]["content"].as_array(),
    ) else {
        return Ok(None);
    };
    if !expected.starts_with(actual) || expected.len() != actual.len() + 1 {
        return Ok(None);
    }
    let block = &expected[actual.len()];
    let Some(text) = block["text"].as_str().filter(|_| block["type"] == "text") else {
        return Ok(None);
    };
    let stage = if text.starts_with("Run finalization (last_work)\n") {
        "last_work"
    } else if text.starts_with("Run finalization (finalizing)\n") {
        "finalizing"
    } else {
        return Ok(None);
    };
    let mut message = Message::text(
        format!("restored-finalization:{}:{turn}", spec.run_id),
        MessageRole::User,
        text,
    );
    message.provider_extensions.insert(
        "aros".into(),
        json!({"observation":"run_finalization","stage":stage}),
    );
    messages.push(message);
    Ok(same_prefix(&ModelClient::request_body(spec, &messages)?, saved).then_some(messages))
}

impl Harness {
    pub(crate) fn restore_legacy_prepared_context(&self, snapshot: &RunSnapshot) -> Result<bool> {
        let model = recovery::selected_model(snapshot)?;
        if model.provider != "anthropic" {
            return Ok(false);
        }
        let Some(answer) = snapshot
            .messages
            .iter()
            .rposition(|m| m.role == MessageRole::Assistant)
        else {
            return Ok(false);
        };
        if snapshot.messages[..answer]
            .iter()
            .any(|m| m.provider_extensions.contains_key(USAGE_EXTENSION))
        {
            return Ok(false);
        }
        let saved: Option<(String, String, u32, Option<String>)> = self.inner.store.reader()?.query_row(Sql::new("last completed prepared input",
            "SELECT a.attempt_id,a.request,t.ordinal,a.response FROM turns t JOIN model_attempts a ON a.turn_id=t.turn_id JOIN attempt_models m ON m.attempt_id=a.attempt_id WHERE t.run_id=?1 AND a.status='completed' AND a.request IS NOT NULL AND json_extract(m.config,'$.provider')='anthropic' ORDER BY t.ordinal DESC,a.rowid DESC LIMIT 1",
            "SELECT a.attempt_id,a.request,t.ordinal,a.response FROM turns t JOIN model_attempts a ON a.turn_id=t.turn_id JOIN attempt_models m ON m.attempt_id=a.attempt_id WHERE t.run_id=$1 AND a.status='completed' AND a.request IS NOT NULL AND m.config::jsonb->>'provider'='anthropic' ORDER BY t.ordinal DESC,a.row_order DESC LIMIT 1"),
            [&snapshot.spec.run_id], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).optional()?;
        let Some((source_attempt, saved, ordinal, response_id)) = saved else {
            return Ok(false);
        };
        let response_id = response_id.map(|body| serde_json::from_str::<Value>(&body)).transpose()?;
        if response_id.as_ref().and_then(|value| value.get("id")).and_then(Value::as_str)
            != snapshot.messages[answer]
                .provider_extensions
                .get("id")
                .and_then(Value::as_str)
        {
            return Ok(false);
        }
        let saved: Value = serde_json::from_str(&saved)?;
        let mut spec = snapshot.spec.clone();
        spec.model = model.clone();
        let old_prefix = ModelClient::request_body(&spec, &snapshot.messages[..answer])?;
        let Some(mut restored) =
            restore_tail(&spec, snapshot.messages[..answer].to_vec(), &saved, ordinal)?
        else {
            return Ok(false);
        };
        if restored == snapshot.messages[..answer] {
            return Ok(false);
        }
        restored.extend_from_slice(&snapshot.messages[answer..]);
        let pending = self.pending_turn(&spec.run_id)?;
        let repaired_request = if let Some((turn, mut request)) = pending {
            // The failed physical attempt remains immutable. Repair the Turn's
            // next attempt by inserting only the witnessed missing prefix;
            // its current tools, input and usage suffix stay exactly frozen.
            if request["system"] != saved["system"] || request["tools"] != saved["tools"] {
                return Ok(false);
            }
            let (Some(old), Some(prepared), Some(current)) = (
                old_prefix["messages"].as_array(),
                saved["messages"].as_array(),
                request["messages"].as_array_mut(),
            ) else {
                return Ok(false);
            };
            if !current.starts_with(old) {
                return Ok(false);
            }
            current.splice(..old.len(), prepared.iter().cloned());
            let Some(prepared_messages) =
                restore_tail(&spec, restored, &request, snapshot.turn_count)?
            else {
                return Ok(false);
            };
            restored = prepared_messages;
            Some((turn, serde_json::to_string(&request)?))
        } else {
            None
        };
        // Serialize outside the writer. This is a one-time old-layout recovery,
        // not a full-history scan on fresh Turns.
        let bodies = restored
            .iter()
            .enumerate()
            .map(|(ordinal, message)| store::messages::PreparedMessage::new(ordinal, message))
            .collect::<Result<Vec<_>>>()?;
        self.inner.store.mutate_state(&spec.run_id, |tx,current| {
            if current.revision != snapshot.revision { return Ok(false); }
            tx.execute(Sql::new("replace recovered input", "DELETE FROM run_messages WHERE run_id=?1", "DELETE FROM run_messages WHERE run_id=$1"), [&spec.run_id])?;
            store::messages::upsert(tx, &spec.run_id, &bodies)?;
            if let Some((turn, body)) = &repaired_request {
                tx.execute(Sql::new("repair prepared retry", "UPDATE turns SET request=?2 WHERE turn_id=?1 AND status IN ('requesting','retryable')", "UPDATE turns SET request=$2 WHERE turn_id=$1 AND status IN ('requesting','retryable')"), params![turn,body])?;
            }
            store::emit(tx,current,RunEventKind::StatusChanged,json!({"status":current.status,"reason":"prepared_context_restored","source_attempt_id":source_attempt}))?;
            Ok(true)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn restoration_requires_the_recorded_prefix_and_retains_exact_closing_text() {
        let spec = RunSpec {
            run_id: "restore".into(),
            model: aros_protocol::ModelConfig {
                provider: "anthropic".into(),
                model: "fixture".into(),
                base_url: "http://127.0.0.1:9/v1".into(),
                max_output_tokens: Some(128),
                ..Default::default()
            },
            ..Default::default()
        };
        let input = vec![Message::text(
            "input",
            MessageRole::User,
            "Original material",
        )];
        let mut saved = ModelClient::request_body(&spec, &input).unwrap();
        let facts =
            json!({"kind":"runtime_usage","source":"harness","run_id":"restore","turn_count":0});
        saved["messages"][0]["content"].as_array_mut().unwrap().extend([
            json!({"type":"text","text":format!("\nRuntime usage observation\n{facts}")}),
            json!({"type":"text","text":"Run finalization (last_work)\nOriginal closing instructions"}),
        ]);
        let restored = restore_tail(&spec, input.clone(), &saved, 1)
            .unwrap()
            .unwrap();
        assert!(same_prefix(
            &ModelClient::request_body(&spec, &restored).unwrap(),
            &saved
        ));
        assert_eq!(
            restored.last().unwrap().provider_extensions["aros"]["observation"],
            "run_finalization"
        );
        let mut changed = input;
        changed[0].content = vec![ContentBlock::Text {
            text: "Changed material".into(),
        }];
        assert!(restore_tail(&spec, changed, &saved, 1).unwrap().is_none());
        let mut incompatible = saved.clone();
        incompatible["messages"][0]["content"]
            .as_array_mut()
            .unwrap()
            .push(json!({"type":"text","text":"Unrecorded user instruction"}));
        assert!(restore_tail(
            &spec,
            vec![Message::text(
                "input",
                MessageRole::User,
                "Original material"
            )],
            &incompatible,
            1
        )
        .unwrap()
        .is_none());
    }
}
