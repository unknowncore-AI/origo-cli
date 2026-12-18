use super::{ModelConfig, Result, Value};
use aros_protocol::{ModelReasoningBasis, ModelReasoningControl};
use std::collections::HashSet;

/// Native directories preserve their provider IDs; metadata comes from Host.
pub(super) fn choices(catalog: &Value) -> Vec<(String, Option<String>)> {
    let items = [
        catalog.get("data"),
        catalog.get("models"),
        catalog.get("modelSummaries"),
        catalog.pointer("/output/models"),
    ]
    .into_iter()
    .flatten()
    .find_map(Value::as_array);
    let mut seen = HashSet::new();
    items
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let id = ["id", "model", "modelId", "name"]
                .into_iter()
                .find_map(|key| item[key].as_str().filter(|s| !s.is_empty()))?;
            if !seen.insert(id.to_owned()) {
                return None;
            }
            let label = ["display_name", "displayName", "modelName", "name"]
                .into_iter()
                .find_map(|key| item[key].as_str().filter(|s| !s.is_empty() && *s != id))
                .map(str::to_owned);
            Some((id.to_owned(), label))
        })
        .collect()
}

pub(super) fn apply_metadata(model: &mut ModelConfig, metadata: &Value) -> Result<()> {
    let detail = &metadata["models"][&model.model];
    if let Some(value) = detail.get("context_window").and_then(Value::as_u64) {
        model.context_window = Some(value);
    }
    if let Some(value) = detail
        .get("max_output_tokens")
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
    {
        model.max_output_tokens = Some(value);
    }
    if let Some(value) = detail.get("capabilities") {
        model.capabilities = Some(serde_json::from_value(value.clone())?);
    }
    if let Some(value) = detail.get("reasoning_control").filter(|v| !v.is_null()) {
        let control: ModelReasoningControl = serde_json::from_value(value.clone())?;
        if model.reasoning_control.as_ref().is_none_or(|saved| {
            saved.basis == Some(ModelReasoningBasis::Reference)
                && control.basis == Some(ModelReasoningBasis::Declared)
        }) {
            model.reasoning_control = Some(control);
        }
    }
    if let Some(options) = detail.get("pricing_options") {
        model.pricing_options = Some(serde_json::from_value(options.clone())?);
        model.pricing = None;
    } else if let Some(value) = detail.get("pricing") {
        model.pricing = Some(serde_json::from_value(value.clone())?);
    }
    Ok(())
}
