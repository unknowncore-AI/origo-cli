//! Ask the research owner to select a fresh context before the next model call.
//! Capacity is configured explicitly; usage comes from this route's last reply.
use crate::{store::emit, Harness, Result};
use aros_protocol::{ModelConfig, RunEventKind, RunSnapshot, RunStatus};
use aros_storage::{params, OptionalExtension, Transaction};
use serde_json::{json, Value};

pub(crate) struct ContextEstimate {
    pub observed_input: u64,
    pub observed_output: Option<u64>,
    pub estimated_input: u64,
    previous_bytes: u64,
}

impl ContextEstimate {
    /// Reuse the same usage calibration if preparation appends closing input.
    /// The changed body still needs measuring before capacity admission.
    pub(crate) fn update_request(&mut self, request: &Value) -> Result<()> {
        let request_bytes = request_text_bytes(request)?;
        let growth = if self.previous_bytes > 0 {
            (self.observed_input as u128 * request_bytes as u128)
                .div_ceil(self.previous_bytes as u128)
                .min(u64::MAX as u128) as u64
        } else {
            self.observed_input
        };
        self.estimated_input = growth.max(
            self.observed_input.saturating_add(self.observed_output.unwrap_or(0)),
        );
        Ok(())
    }
}

pub(crate) fn output_reserve(model: &ModelConfig, observed_output: Option<u64>) -> Option<(u64, &'static str)> {
    crate::model::capabilities::output_limit(model)
        .map(|tokens| (tokens, "request_output_limit"))
        .or_else(|| observed_output.map(|tokens| (tokens, "previous_output_observation")))
}

fn input_target(snapshot: &RunSnapshot, model: &ModelConfig, reserve: Option<u64>) -> Option<(u64, &'static str)> {
    let capacity = model.context_window.filter(|n| *n > 0)
        .map(|window| window.saturating_sub(reserve.unwrap_or(0)));
    // Only an owner-designated closing Run may spend its reserved tail past
    // the soft working target. The provider capacity still applies throughout.
    let closing = snapshot.finalization.is_some()
        && snapshot.spec.finalization.as_ref().is_some_and(|policy| policy.close_at_working_target);
    let working = snapshot.spec.context_policy.as_ref()
        .filter(|_| !closing).map(|policy| policy.target_input_tokens);
    match (capacity, working) {
        (Some(capacity), Some(working)) if working < capacity => Some((working, "working_context")),
        (Some(capacity), _) => Some((capacity, "model_capacity")),
        (None, Some(working)) => Some((working, "working_context")),
        (None, None) => None,
    }
}

impl Harness {
    pub(crate) fn initial_context_needs_refresh(&self, snapshot: &RunSnapshot) -> Result<bool> {
        if snapshot.turn_count != 0 {
            return Ok(false);
        }
        let requested: Option<i64> = self.inner.store.reader()?.query_row(
            crate::store::queries::INITIAL_CONTEXT_REFRESH,
            [&snapshot.spec.run_id], |row| row.get(0),
        ).optional()?;
        if requested != Some(1) {
            return Ok(false);
        }
        self.inner.store.mutate_state(&snapshot.spec.run_id, |transaction, current| {
            if current.status != RunStatus::Running || current.revision != snapshot.revision {
                return Ok(false);
            }
            wait_for_initial_context(transaction, current)?;
            Ok(true)
        })
    }

    pub(crate) fn has_limited_group(&self, snapshot: &RunSnapshot) -> Result<bool> {
        let Some(group) = snapshot.spec.budget_group_id.as_deref() else { return Ok(false) };
        let db = self.inner.store.reader()?;
        Ok(crate::budgets::group_configuration(&db, group)?.max_total_tokens.is_some())
    }

    pub(crate) fn admission_context_estimate(
        &self,
        snapshot: &RunSnapshot,
        model: &ModelConfig,
        request: &Value,
    ) -> Result<Option<ContextEstimate>> {
        if input_target(snapshot, model, None).is_none()
            && (snapshot.spec.finalization.is_none() || snapshot.finalization.is_some())
            && snapshot.spec.budget.max_total_tokens.is_none()
            && !self.has_limited_group(snapshot)?
        {
            return Ok(None);
        }
        self.context_estimate(snapshot, model, request)
    }

    pub(crate) fn context_needs_refresh(
        &self,
        snapshot: &RunSnapshot,
        model: &ModelConfig,
        observation: Option<&ContextEstimate>,
    ) -> Result<bool> {
        if input_target(snapshot, model, None).is_none() { return Ok(false); }
        let Some(observation) = observation else { return Ok(false); };
        let (input, estimate) = (observation.observed_input, observation.estimated_input);
        let reserve = output_reserve(model, observation.observed_output);
        let Some((target, _)) = input_target(snapshot, model, reserve.map(|(tokens, _)| tokens)) else { return Ok(false); };
        if estimate < target {
            return Ok(false);
        }
        let id = &snapshot.spec.run_id;
        self.inner.store.mutate_state(id, |transaction, current| {
            if current.status != RunStatus::Running
                || current.revision != snapshot.revision
                || current.context_version != snapshot.context_version
            {
                return Ok(false);
            }
            // A policy changed during request preparation applies here without
            // overwriting the owner's new choice with this older snapshot.
            let Some((target, trigger)) = input_target(current, model, reserve.map(|(tokens, _)| tokens)) else { return Ok(false); };
            if estimate < target { return Ok(false); }
            let window = model.context_window;
            let reserve = window.and(reserve);
            current.status = RunStatus::Waiting;
            current.waiting_reason = Some("context_refresh".into());
            current.error = None;
            emit(
                transaction,
                current,
                RunEventKind::StatusChanged,
                json!({
                    "status":"waiting", "waiting_reason":"context_refresh",
                    "context_window":window, "observed_input_tokens":input,
                    "estimated_input_tokens":estimate, "reserved_output_tokens":reserve.map(|(tokens, _)| tokens),
                    "reserved_output_basis":reserve.map(|(_, basis)| basis),
                    "target_input_tokens":current.spec.context_policy.as_ref().map(|policy| policy.target_input_tokens),
                    "input_threshold_tokens":target, "trigger":trigger,
                    "basis":"observed_usage_and_request_growth",
                }),
            )?;
            Ok(true)
        })
    }

    /// Reuse the capacity estimate for fallback admission. It is an estimate
    /// calibrated to this source route, never an exact count for another model.
    pub(crate) fn context_input_estimate(
        &self,
        snapshot: &RunSnapshot,
        model: &ModelConfig,
        request: &Value,
    ) -> Result<Option<(u64, u64)>> {
        Ok(self
            .context_estimate(snapshot, model, request)?
            .map(|estimate| (estimate.observed_input, estimate.estimated_input)))
    }

    pub(crate) fn context_estimate(
        &self,
        snapshot: &RunSnapshot,
        model: &ModelConfig,
        request: &Value,
    ) -> Result<Option<ContextEstimate>> {
        let id = &snapshot.spec.run_id;
        let observation = {
            let mut reader = self.inner.store.reader()?;
            let connection = reader.snapshot_transaction()?;
            let boundary: u32 = if snapshot.context_version == 0 {
                0
            } else {
                connection.query_row(
                    crate::store::queries::CONTEXT_BOUNDARY,
                    params![id, snapshot.context_version - 1],
                    |row| row.get(0),
                )?
            };
            // An earlier context or another provider's tokenizer is not a valid
            // basis for the newly selected context or route.
            let usage = connection
                .query_row(
                    crate::store::queries::CONTEXT_OBSERVED_USAGE,
                    params![id, boundary, serde_json::to_string(model)?],
                    |row| {
                        Ok((
                            row.get::<_, u64>(0)?,
                            row.get::<_, Option<u64>>(1)?,
                            row.get::<_, Option<String>>(2)?,
                        ))
                    },
                )
                .optional()?;
            connection.commit()?;
            usage
        };
        let Some((input, output, prior)) = observation else {
            return Ok(None);
        };
        if input == 0 {
            return Ok(None);
        }
        let previous_bytes = prior.map(|body| -> Result<u64> {
            request_text_bytes(&serde_json::from_str(&body)?)
        }).transpose()?.unwrap_or(0);
        // Growth calibrated to reported input usage is an estimate, not billing
        // or an exact tokenizer count. Preserve that distinction in the event.
        let mut estimate = ContextEstimate {
            observed_input: input,
            observed_output: output,
            estimated_input: input,
            previous_bytes,
        };
        estimate.update_request(request)?;
        Ok(Some(estimate))
    }
}

pub(crate) fn wait_for_initial_context(transaction: &Transaction<'_>, snapshot: &mut RunSnapshot) -> Result<()> {
    snapshot.status = RunStatus::Waiting;
    snapshot.waiting_reason = Some("context_refresh".into());
    snapshot.error = None;
    emit(transaction, snapshot, RunEventKind::StatusChanged, json!({
        "status":"waiting", "waiting_reason":"context_refresh",
        "basis":"initial_context_selection",
        "target_input_tokens":snapshot.spec.context_policy.as_ref().map(|policy| policy.target_input_tokens),
    }))
}

// Encoded image/audio/document bytes are transport, not text tokens. Keep the
// provider's observed usage as the baseline and estimate only textual growth.
// Newly added media has no universal token cost; the next provider observation
// updates the baseline, and an actual capacity rejection uses normal recovery.
fn request_text_bytes(request: &Value) -> Result<u64> {
    let mut size = ByteCount(0);
    serde_json::to_writer(&mut size, request)?;
    Ok(size.0.saturating_sub(encoded_media_bytes(request)))
}

// A provider may bill media separately. Keep the surrounding text and media
// descriptors, but do not treat the transport's base64 as language tokens.
fn media_fields(value: &Value) -> impl Iterator<Item = (&'static str, usize)> + '_ {
    let direct = match value.get("type").and_then(Value::as_str) {
        Some("image_url") => Some(("/image_url/url", true)),
        Some("input_image") => Some(("/image_url", true)),
        Some("input_audio") => Some(("/input_audio/data", false)),
        Some("input_file") => Some(("/file_data", true)),
        Some("file") => Some(("/file/file_data", true)),
        Some("base64") if value.get("media_type").is_some() => Some(("/data", false)),
        _ if value.get("mimeType").is_some() => Some(("/data", false)),
        _ => None,
    };
    direct.into_iter().chain([
        ("/image/source/bytes", false), ("/document/source/bytes", false),
        ("/audio/source/bytes", false), ("/video/source/bytes", false),
    ]).filter_map(move |(path, uri)| {
        let text = value.pointer(path)?.as_str()?;
        let payload = if uri {
            let (prefix, data) = text.split_once(',')?;
            if !prefix.starts_with("data:") || !prefix.ends_with(";base64") { return None; }
            data
        } else { text };
        Some((path, payload.len()))
    })
}

fn encoded_media_bytes(value: &Value) -> u64 {
    match value {
        Value::Object(fields) => {
            let local = media_fields(value).map(|(_, size)| size as u64).sum::<u64>();
            let images = fields.get("images").and_then(Value::as_array).into_iter()
                .flatten().filter_map(Value::as_str).map(|text| text.len() as u64).sum::<u64>();
            local + images + fields.values().map(encoded_media_bytes).sum::<u64>()
        }
        Value::Array(items) => items.iter().map(encoded_media_bytes).sum(),
        _ => 0,
    }
}

fn strip_media(value: &mut Value) {
    if value.is_object() {
        for (path, size) in media_fields(value).collect::<Vec<_>>() {
            if let Some(Value::String(text)) = value.pointer_mut(path) {
                text.truncate(text.len() - size);
            }
        }
        if let Some(images) = value.get_mut("images").and_then(Value::as_array_mut) {
            for item in images {
                if let Value::String(text) = item { text.clear(); }
            }
        }
    }
    match value {
        Value::Object(fields) => fields.values_mut().for_each(strip_media),
        Value::Array(items) => items.iter_mut().for_each(strip_media),
        _ => {}
    }
}

/// Estimate the first input before entering the writer transaction. Once
/// usage is available, the route's own calibration takes precedence.
pub(crate) fn prepared_input_tokens(request: &Value) -> Result<u64> {
    use std::{borrow::Cow, collections::BTreeMap};
    let mut input = BTreeMap::new();
    for key in ["messages", "input", "tools", "toolConfig", "instructions", "system", "contents",
                "systemInstruction", "system_instruction", "prompt", "documents", "chat_history", "message", "preamble"] {
        if let Some(field) = request.get(key) {
            let mut text = Cow::Borrowed(field);
            if encoded_media_bytes(field) > 0 {
                strip_media(text.to_mut());
            }
            input.insert(key, text);
        }
    }
    let text = serde_json::to_string(&input)?;
    Ok(tiktoken_rs::o200k_base_singleton().count_ordinary(&text) as u64)
}

// Count the exact compact UTF-8 representation without allocating another
// complete model request merely to measure it.
struct ByteCount(u64);
impl std::io::Write for ByteCount {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 += bytes.len() as u64;
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
}

#[cfg(test)]
mod first_input_tests {
    use super::*;

    #[test]
    fn counts_the_prepared_text_and_tools_without_transport_controls() {
        // Independent ordinary o200k counts of the compact input JSON.
        assert_eq!(prepared_input_tokens(&json!({
            "messages":[{"role":"user","content":"阈值 25 μm <|endoftext|>"}],
            "tools":[{"name":"测量"}], "model":"m", "stream":true, "max_tokens":512
        })).unwrap(), 35);
        assert_eq!(prepared_input_tokens(&json!({
            "input":"Compare ΔH", "instructions":"Keep units", "temperature":0.0
        })).unwrap(), 12);
        let bedrock = json!({"messages":[], "toolConfig":{"tools":[
            {"toolSpec":{"name":"simulate","description":" steel".repeat(1000)}}
        ]}});
        assert!(prepared_input_tokens(&bedrock).unwrap() > 1000);
    }

    #[test]
    fn inline_media_does_not_expand_or_erase_the_surrounding_prompt() {
        let body = |bytes: &str, label: &str| json!({"messages":[{"role":"user","content":[
            {"type":"image_url","image_url":{"url":format!("data:image/png;base64,{bytes}")}},
            {"type":"input_audio","input_audio":{"data":bytes}},
            {"type":"image","source":{"type":"base64","media_type":"image/png","data":bytes}},
            {"inlineData":{"mimeType":"image/png","data":bytes}},
            {"image":{"source":{"bytes":bytes}}}, {"images":[bytes]},
            {"type":"text","text":label}
        ]}]});
        let small = body("YQ==", "reference");
        let large = body(&"YmFy".repeat(10_000), "reference");
        assert_eq!(request_text_bytes(&small).unwrap(), request_text_bytes(&large).unwrap());
        assert_eq!(prepared_input_tokens(&small).unwrap(), prepared_input_tokens(&large).unwrap());
        assert!(prepared_input_tokens(&body("", &" steel".repeat(1000))).unwrap()
            > prepared_input_tokens(&large).unwrap() + 900);
    }
}
