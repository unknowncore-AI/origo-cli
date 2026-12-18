//! A successful truncated response is durable progress, not a failed request.
//! Continue its native context and account for every subsequent Turn normally.
use crate::{model::ModelClient, recovery, store, tools, Harness, Result};
use aros_protocol::*;
use aros_storage::{Connection, OptionalExtension, Sql, Transaction};
use serde_json::{json, Value};

pub(crate) const EXTENSION: &str = "_aros_output_continuation";

fn payload(message: &Message) -> Value {
    let reasoning = [
        "reasoning_content",
        "reasoning",
        "thinking",
        "response_output",
        "audio",
    ]
    .into_iter()
    .filter_map(|key| message.provider_extensions.get(key).map(|v| (key, v)))
    .collect::<std::collections::BTreeMap<_, _>>();
    let mut value = json!({
        "content": message.content,
        "reasoning": reasoning,
    });
    strip_identity(&mut value);
    // A tool's argument named `id` is semantic data, not a provider identity.
    value["tools"] = json!(message
        .tool_calls
        .iter()
        .map(|call| (&call.name, &call.arguments))
        .collect::<Vec<_>>());
    value
}

fn strip_identity(value: &mut Value) {
    match value {
        Value::Object(fields) => {
            match fields.get("type").and_then(Value::as_str) {
                Some("message" | "reasoning" | "function_call") => {
                    fields.remove("id");
                    fields.remove("call_id");
                }
                Some("thinking") => {
                    fields.remove("signature");
                }
                _ => {}
            }
            for value in fields.values_mut() {
                strip_identity(value);
            }
        }
        Value::Array(values) => values.iter_mut().for_each(strip_identity),
        _ => {}
    }
}

fn contains_output(value: &Value) -> bool {
    match value {
        Value::String(text) => !text.trim().is_empty(),
        Value::Array(items) => items.iter().any(contains_output),
        Value::Object(fields) => fields.iter().any(|(key, value)| {
            !matches!(
                key.as_str(),
                "id" | "type" | "status" | "role" | "signature" | "provider"
            ) && contains_output(value)
        }),
        _ => false,
    }
}

pub(crate) fn partial(message: &Message) -> bool {
    message.provider_extensions.contains_key(EXTENSION)
}

/// Inspect the durable response boundary without loading its full native body.
/// Tool results do not end an unfinished answer; a later human message does.
pub(crate) fn pending(db: &Connection, id: &str) -> Result<bool> {
    Ok(db.query_row(Sql::new("unfinished output boundary",
        "SELECT COALESCE(json_extract(body,'$.role')='assistant' AND json_type(body,'$.provider_extensions._aros_output_continuation') IS NOT NULL,0) FROM run_messages WHERE run_id=?1 AND json_extract(body,'$.role')<>'tool' ORDER BY ordinal DESC LIMIT 1",
        "SELECT COALESCE(index_data::jsonb->>'role'='assistant' AND index_data::jsonb#>'{provider_extensions,_aros_output_continuation}' IS NOT NULL,false) FROM run_messages WHERE run_id=$1 AND index_data::jsonb->>'role'<>'tool' ORDER BY ordinal DESC LIMIT 1"),
        [id], |row| row.get(0)).optional()?.unwrap_or(false))
}

pub(crate) fn runtime_instruction(message: &Message) -> bool {
    message.role == MessageRole::User && matches!(
        message.provider_extensions.get("aros").and_then(|v| v["observation"].as_str()),
        Some("output_continuation" | "run_finalization")
    )
}

/// Identity, server response IDs and timestamps do not constitute progress.
/// Compare the native payload with prior segments of this unfinished answer.
pub(crate) fn mark(message: &mut Message, history: &[Message]) -> bool {
    let current = payload(message);
    let progressed = contains_output(&current)
        && !history
            .iter()
            .rev()
            .filter(|m| !runtime_instruction(m))
            .skip_while(|m| m.role == MessageRole::Tool)
            .take_while(|m| m.role == MessageRole::Assistant && partial(m))
            .any(|m| payload(m) == current);
    message
        .provider_extensions
        .insert(EXTENSION.into(), json!({"progressed": progressed}));
    progressed
}

/// A runtime instruction is retained in native context once admitted. Its
/// explicit source distinguishes it from human input; signatures stay intact.
pub(crate) fn unfinished_response(messages: &[Message]) -> Option<&Message> {
    let previous = messages
        .iter()
        .rev()
        .find(|m| m.role != MessageRole::Tool)?;
    (previous.role == MessageRole::Assistant && partial(previous)).then_some(previous)
}

pub(crate) fn instruction(messages: &[Message]) -> Option<Message> {
    unfinished_response(messages).map(|previous| {
        let mut message = Message::text(
            format!("output-continuation-{}", previous.message_id), MessageRole::User,
            "Runtime continuation: the previous response reached its single-response output limit. Continue the unfinished response from the preserved context without repeating emitted text. Keep the original goal and output format. Use the recorded tool results; do not repeat successful calls. Calls with a truncated_tool_call error were not executed; complete the needed work in smaller calls that fit a single response.",
        );
        message.provider_extensions.insert("aros".into(), json!({"observation":"output_continuation"}));
        message
    })
}

fn incomplete_call(message: &Message, call: &ToolCall) -> bool {
    if !call.arguments.is_object() || call.arguments.get("_invalid_json_arguments").is_some() {
        return true;
    }
    // Chat arguments are an independently decoded JSON object. Responses also
    // supplies per-item completion, which takes precedence over valid JSON.
    message.content.iter().any(|block| match block {
        ContentBlock::Native { provider, data }
            if provider == "openai_responses"
                && data["type"] == "function_call"
                && data["call_id"].as_str() == call.provider_call_id.as_deref() =>
        {
            data["status"]
                .as_str()
                .is_some_and(|status| status != "completed")
        }
        _ => false,
    })
}

/// A response-wide limit does not truncate every call in its batch. Keep fully
/// parsed calls pending for ordinary dispatch; only incomplete calls receive a
/// durable error. Never replay a successful call while continuing this answer.
pub(crate) fn close_truncated_tools(
    tx: &Transaction<'_>,
    state: &mut RunSnapshot,
    message: &Message,
) -> Result<()> {
    for call in message
        .tool_calls
        .iter()
        .filter(|call| incomplete_call(message, call))
    {
        let mut result = tools::tool_value(
            call,
            json!({"error": {
                "code": "truncated_tool_call",
                "message": "The model response reached its output limit before completing this tool request. No action was executed. Issue a complete tool call to proceed."
            }}),
        );
        result.is_error = true;
        tools::commit_result(tx, state, call, &result)?;
    }
    Ok(())
}

impl Harness {
    /// Old installed versions persisted the same native partial but did not mark
    /// it for continuation. An explicit resume adopts it in place, without a new
    /// Run, replacement context, or changed model/budget.
    pub(crate) fn restore_output_marker(&self, snapshot: &store::RunState) -> Result<()> {
        if !self.context_allows_completion(snapshot)? {
            return Ok(());
        }
        let (raw, provider): (Option<String>, Option<String>) = self.inner.store.reader()?
            .query_row(store::queries::LATEST_RESPONSE, [&snapshot.spec.run_id],
                |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()?.unwrap_or_default();
        let limited = raw
            .map(|raw| -> Result<bool> {
                Ok(ModelClient::finish_reason(
                    provider.as_deref().unwrap_or(&recovery::selected_model(snapshot)?.provider),
                    &serde_json::from_str(&raw)?,
                )
                .as_deref()
                    == Some("output_limit"))
            })
            .transpose()?
            .unwrap_or(false);
        if !limited {
            return Ok(());
        }
        // Ordinary starts and retries need only the small state/response query.
        // Materialize context only for an actual legacy truncated response.
        let snapshot = self.get_run(&snapshot.spec.run_id)?;
        let Some(last) = snapshot.messages.iter().rev().find(|m| m.role != MessageRole::Tool)
        else { return Ok(()); };
        if last.role != MessageRole::Assistant || partial(last) { return Ok(()); }
        let message_id = last.message_id.clone();
        self.inner.store.mutate(&snapshot.spec.run_id, |tx, state| {
            let Some(index) = state
                .messages
                .iter()
                .position(|m| m.message_id == message_id)
            else {
                return Ok(());
            };
            let mut message = state.messages[index].clone();
            mark(&mut message, &state.messages[..index]);
            state.messages[index] = message.clone();
            close_truncated_tools(tx, state, &message)
        })
    }
}

fn text(content: &[ContentBlock]) -> Option<String> {
    content
        .iter()
        .map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()
        .map(|parts| parts.concat())
}

fn append_segment(whole: &mut String, segment: &str) {
    if segment.starts_with(whole.as_str()) {
        *whole = segment.into();
        return;
    }
    // Some models regenerate a full structured answer after a truncated prefix.
    // A complete standalone JSON value takes precedence over concatenating two
    // objects; genuine JSON fragments still join byte-for-byte below.
    if whole.trim_start().starts_with(['{', '[']) && serde_json::from_str::<Value>(segment).is_ok()
    {
        *whole = segment.into();
        return;
    }
    // Preserve actual fragment boundaries. Guessing a suffix overlap can alter
    // valid code, repeated words, digits or a JSON string split between calls.
    whole.push_str(segment);
}

pub(crate) fn result_content(messages: &[Message]) -> Vec<ContentBlock> {
    let Some(last) = messages.last() else {
        return vec![];
    };
    let mut segments = vec![last];
    for message in messages[..messages.len() - 1].iter().rev() {
        if message.role != MessageRole::Assistant || !partial(message) {
            break;
        }
        segments.push(message);
    }
    segments.reverse();
    if segments.len() == 1 {
        return last.content.clone();
    }
    let mut result = Vec::new();
    for message in segments {
        if let Some(segment) = text(&message.content) {
            if segment.is_empty() {
                continue;
            }
            if let Some(ContentBlock::Text { text: whole }) = result.last_mut() {
                append_segment(whole, &segment);
            } else {
                result.push(ContentBlock::Text { text: segment });
            }
        } else {
            result.extend(message.content.clone());
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completed_results_join_fragments_and_preserve_regenerated_json() {
        for (prefix, suffix, expected) in [
            ("{\"answer\":", "\"done\"}", "{\"answer\":\"done\"}"),
            (
                "{\"answer\":",
                "{\"answer\":\"done\"}",
                "{\"answer\":\"done\"}",
            ),
            ("研究 αβ", "γ 已完成", "研究 αβγ 已完成"),
            ("{\"number\":12", "23}", "{\"number\":1223}"),
        ] {
            let mut partial = Message::text("partial", MessageRole::Assistant, prefix);
            mark(&mut partial, &[]);
            let final_message = Message::text("final", MessageRole::Assistant, suffix);
            assert_eq!(
                result_content(&[partial.clone(), final_message.clone()]),
                vec![ContentBlock::Text {
                    text: expected.into()
                }]
            );
            // A later human question is a new answer boundary, not a fragment
            // of the interrupted answer to the previous question.
            assert_eq!(
                result_content(&[
                    partial,
                    Message::text("human", MessageRole::User, "Change direction"),
                    final_message.clone()
                ]),
                final_message.content
            );
        }
    }
}
