//! Recover provider-reported terminal usage independently of content parsing.
//! A malformed tool argument can fail an attempt after the provider has already
//! reported its billable usage. This projection does not change that failure.

use std::collections::BTreeMap;

use aros_protocol::Usage;
use serde_json::{Map, Value};

use super::{ModelClient, Provider};

/// `deltas` contains this one attempt's ordered `model_delta.data` envelopes:
/// `{ "event_type": ..., "data": <native provider event>, ... }`. The caller
/// owns attempt selection; complete Event records and bare native chunks are
/// deliberately not interpreted as this envelope.
///
/// Only explicit final responses/counters are eligible. Earlier stream usage
/// snapshots are never promoted merely because the connection ended. Missing
/// counters remain None unless already reported at a terminal boundary. All
/// arithmetic/cache semantics remain owned by ModelClient::usage. Repeated
/// snapshots update known fields, never add; changing a known component without
/// a new total invalidates the previous total instead of retaining a stale sum.
pub(crate) fn reported_usage<'a>(
    provider: &str,
    deltas: impl IntoIterator<Item = &'a Value>,
) -> Option<Usage> {
    let kind = Provider::resolve(provider).ok()?;
    let mut reported = None;
    let mut finished_candidates = BTreeMap::new();
    let mut anthropic_usage: Option<Map<String, Value>> = None;
    let mut anthropic_delta = false;
    let mut bedrock_stopped = false;
    for envelope in deltas {
        let Some(raw) = envelope.get("data") else {
            continue;
        };
        let event_type = envelope["event_type"].as_str().unwrap_or("");
        if event_type == "response" {
            // This envelope is emitted only after the entire non-streaming
            // JSON body is read. Native async/done states still take precedence.
            let terminal = match kind {
                Provider::Responses => {
                    matches!(raw["status"].as_str(), Some("completed" | "incomplete"))
                }
                Provider::Ollama => raw["done"] == true,
                _ => true,
            };
            if terminal {
                retain_usage(&mut reported, provider, raw);
            }
            continue;
        }
        match kind {
            Provider::Bedrock => {
                if event_type == "messageStop"
                    && raw["stopReason"].as_str().is_some_and(|v| !v.is_empty())
                {
                    bedrock_stopped = true;
                }
                if bedrock_stopped && event_type == "metadata" && raw["usage"].is_object() {
                    retain_usage(&mut reported, provider, raw);
                }
            }
            Provider::OpenAi => {
                let finished = update_finished(
                    raw.get("choices"),
                    "finish_reason",
                    &mut finished_candidates,
                );
                // include_usage's final chunk has an empty choices array. It
                // is itself an explicit final usage report, before [DONE].
                let final_usage_chunk = raw["choices"].as_array().is_some_and(Vec::is_empty);
                if (finished || final_usage_chunk) && raw["usage"].is_object() {
                    retain_usage(&mut reported, provider, raw);
                }
            }
            Provider::Anthropic => {
                let event_type = raw["type"].as_str().unwrap_or(event_type);
                match event_type {
                    "message_start" => {
                        // Never join counters from two message identities.
                        if anthropic_usage.is_some() || !raw["message"].is_object() {
                            return None;
                        }
                        let mut usage = raw["message"]["usage"]
                            .as_object()
                            .cloned()
                            .unwrap_or_default();
                        // message_start's output count is only an initial
                        // snapshot. Only message_delta can supply final output.
                        usage.remove("output_tokens");
                        anthropic_usage = Some(usage);
                    }
                    "message_delta" => {
                        if let Some(usage) = anthropic_usage.as_mut() {
                            anthropic_delta = true;
                            if let Some(delta) = raw["usage"].as_object() {
                                usage.extend(delta.clone());
                            }
                        }
                    }
                    "message_stop" if anthropic_delta => {
                        if let Some(usage) = anthropic_usage.as_ref() {
                            retain_usage(
                                &mut reported,
                                provider,
                                &serde_json::json!({"usage": usage}),
                            );
                        }
                    }
                    _ => (),
                }
            }
            Provider::Gemini => {
                let finished = update_finished(
                    raw.get("candidates"),
                    "finishReason",
                    &mut finished_candidates,
                );
                if finished && raw["usageMetadata"].is_object() {
                    retain_usage(&mut reported, provider, raw);
                }
            }
            Provider::Responses => {
                let event_type = raw["type"].as_str().unwrap_or(event_type);
                let expected = match event_type {
                    "response.completed" => "completed",
                    "response.incomplete" => "incomplete",
                    _ => continue,
                };
                if raw["response"]["status"] == expected {
                    retain_usage(&mut reported, provider, &raw["response"]);
                }
            }
            Provider::Ollama => {
                if raw["done"] == true {
                    retain_usage(&mut reported, provider, raw);
                }
            }
            Provider::Cohere => {
                if raw["type"] == "message-end" {
                    retain_usage(&mut reported, provider, &raw["delta"]);
                }
            }
        }
    }
    reported
}

fn retain_usage(reported: &mut Option<Usage>, provider: &str, raw: &Value) {
    let next = ModelClient::usage(provider, raw);
    if next.input_tokens.is_none() && next.output_tokens.is_none() && next.total_tokens.is_none() {
        return;
    }
    if let Some(previous) = reported.as_mut() {
        let changed = [
            (previous.input_tokens, next.input_tokens),
            (previous.output_tokens, next.output_tokens),
        ]
        .into_iter()
        .any(|(before, after)| before.zip(after).is_some_and(|(a, b)| a != b));
        previous.input_tokens = next.input_tokens.or(previous.input_tokens);
        previous.output_tokens = next.output_tokens.or(previous.output_tokens);
        previous.total_tokens = match next.total_tokens {
            Some(total) => Some(total),
            None if changed => None,
            None => previous.total_tokens,
        };
    } else {
        *reported = Some(next);
    }
}

fn update_finished(
    candidates: Option<&Value>,
    finish_field: &str,
    finished: &mut BTreeMap<u64, bool>,
) -> bool {
    if let Some(candidates) = candidates.and_then(Value::as_array) {
        for (position, candidate) in candidates.iter().enumerate() {
            let index = candidate["index"].as_u64().unwrap_or(position as u64);
            let terminal = candidate[finish_field]
                .as_str()
                .is_some_and(|reason| !reason.is_empty() && reason != "FINISH_REASON_UNSPECIFIED");
            *finished.entry(index).or_default() |= terminal;
        }
    }
    !finished.is_empty() && finished.values().all(|finished| *finished)
}

#[cfg(test)]
mod tests;
