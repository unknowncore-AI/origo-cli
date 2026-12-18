//! Learn an explicit image-input rejection on its original route and Turn.
use super::selected_model;
use crate::{domain_control, model::{self, ModelClient}, store::emit, Harness, Result};
use aros_protocol::{ErrorInfo, ModelConfig, RunEventKind, RunSnapshot, RunStatus};
use aros_storage::{params, Transaction};
use serde_json::json;

pub(crate) struct Prepared {
    pub revision: u64,
    source: ModelConfig,
    model: ModelConfig,
    request: String,
}

fn prepare(snapshot: &RunSnapshot, error: &ErrorInfo) -> Result<Option<Prepared>> {
    let source = selected_model(snapshot)?;
    if !model::rejected_image_input(error) || model::input::excludes_images(source)
        || !model::input::contains_images(&snapshot.messages) {
        return Ok(None);
    }
    let mut model = source.clone();
    let caps = model.capabilities.get_or_insert_default();
    let unsupported = caps.unsupported_input_modalities.get_or_insert_default();
    if !unsupported.iter().any(|value| value == "image") {
        unsupported.push("image".into());
    }
    if let Some(known) = &mut caps.input_modalities {
        known.retain(|value| value != "image");
    }
    let mut spec = snapshot.spec.clone();
    spec.model = model.clone();
    let mut messages = snapshot.messages.clone();
    messages.extend(crate::output_continuation::instruction(&messages));
    messages.extend(crate::finalization::instruction(snapshot));
    let request = serde_json::to_string(&ModelClient::request_body(&spec, &messages)?)?;
    Ok(Some(Prepared { revision: snapshot.revision, source: source.clone(), model, request }))
}

pub(crate) fn apply(transaction: &Transaction<'_>, snapshot: &mut RunSnapshot, prepared: &Prepared) -> Result<bool> {
    if snapshot.revision != prepared.revision || selected_model(snapshot)? != &prepared.source {
        return Ok(false);
    }
    transaction.execute(crate::store::queries::UPDATE_RETRY_REQUEST,
        params![snapshot.spec.run_id, prepared.request])?;
    if snapshot.model_index == 0 {
        snapshot.spec.model = prepared.model.clone();
    } else {
        snapshot.spec.fallback_models[(snapshot.model_index - 1) as usize] = prepared.model.clone();
    }
    snapshot.error = None;
    emit(transaction, snapshot, RunEventKind::ModelChanged,
        json!({"model":prepared.model,"model_index":snapshot.model_index,
            "reason":"input_capability_observed","unsupported_input_modalities":["image"]}))?;
    Ok(true)
}

impl Harness {
    pub(crate) fn saved_image_recovery(&self, id: &str) -> Result<Option<Prepared>> {
        let state = self.inner.store.get_state(id)?;
        let Some(error) = &state.error else { return Ok(None) };
        if !model::rejected_image_input(error) { return Ok(None); }
        prepare(&self.get_run(id)?, error)
    }

    pub(super) fn recover_image_input(&self, id: &str, attempted: &ModelConfig, error: &ErrorInfo) -> Result<bool> {
        loop {
            let before = self.get_run(id)?;
            if selected_model(&before)? != attempted { return Ok(true); }
            if !matches!(before.status, RunStatus::Running | RunStatus::Paused) { return Ok(false); }
            let Some(prepared) = prepare(&before, error)? else { return Ok(false) };
            let result = self.inner.store.mutate_state(id, |transaction, snapshot| {
                domain_control::enforce(transaction, snapshot)?;
                if !matches!(snapshot.status, RunStatus::Running | RunStatus::Paused) { return Ok(Some(false)); }
                if snapshot.revision != prepared.revision { return Ok(None); }
                Ok(Some(apply(transaction, snapshot, &prepared)?))
            })?;
            if let Some(applied) = result { return Ok(applied); }
        }
    }
}
