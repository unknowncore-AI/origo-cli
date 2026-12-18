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

    pub(crate) fn admission_context_estimate(
        &self,
        snapshot: &RunSnapshot,
        model: &ModelConfig,
        request: &Value,
    ) -> Result<Option<ContextEstimate>> {
        if input_target(snapshot, model, None).is_none()
            && (snapshot.spec.finalization.is_none() || snapshot.finalization.is_some())
            && snapshot.spec.budget.max_total_tokens.is_none()
            && snapshot.spec.budget_group_id.as_deref()
                .map(|group| {
                    let db = self.inner.store.reader()?;
                    crate::budgets::group_configuration(&db, group).map(|group| group.max_total_tokens.is_none())
                })
                .transpose()?.unwrap_or(true)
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

fn encoded_media_bytes(value: &Value) -> u64 {
    fn bytes(value: Option<&Value>) -> u64 {
        value.and_then(Value::as_str).map_or(0, |value| value.len() as u64)
    }
    fn data_uri(value: Option<&Value>) -> u64 {
        value.and_then(Value::as_str).filter(|value| value.starts_with("data:")
            && value.split_once(',').is_some_and(|(prefix, _)| prefix.ends_with(";base64")))
            .map_or(0, |value| value.split_once(',').unwrap().1.len() as u64)
    }
    match value {
        Value::Object(fields) => {
            // OpenAI-compatible/Responses and their native media blocks.
            let direct = match fields.get("type").and_then(Value::as_str) {
                Some("image_url") => data_uri(value.pointer("/image_url/url")),
                Some("input_image") => data_uri(fields.get("image_url")),
                Some("input_audio") => bytes(value.pointer("/input_audio/data")),
                Some("input_file") => data_uri(fields.get("file_data")),
                Some("file") => data_uri(value.pointer("/file/file_data")),
                // Anthropic native sources.
                Some("base64") if fields.contains_key("media_type") => bytes(fields.get("data")),
                _ => 0,
            };
            // Gemini inline media, Bedrock content sources and Ollama images.
            let inline = if fields.contains_key("mimeType") { bytes(fields.get("data")) } else { 0 };
            let bedrock = ["image", "document", "audio", "video"].into_iter()
                .map(|kind| bytes(value.get(kind).and_then(|v| v.pointer("/source/bytes"))))
                .sum::<u64>();
            let images = fields.get("images").and_then(Value::as_array)
                .map_or(0, |images| images.iter().map(|v| bytes(Some(v))).sum());
            direct + inline + bedrock + images + fields.values().map(encoded_media_bytes).sum::<u64>()
        }
        Value::Array(items) => items.iter().map(encoded_media_bytes).sum(),
        _ => 0,
    }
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
