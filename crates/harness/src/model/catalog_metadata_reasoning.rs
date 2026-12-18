use aros_protocol::{ModelConfig, ModelReasoningBasis, ModelReasoningControl};
use serde_json::Value;

pub(super) fn declared_levels(item: &Value, host: Option<&str>) -> Option<Vec<String>> {
    let options = item.get("reasoning")?.as_object()?;
    let mut levels = match options.get("supported_efforts") {
        Some(Value::Null) if host == Some("openrouter.ai") => {
            ["max", "xhigh", "high", "medium", "low", "minimal", "none"]
                .map(String::from)
                .to_vec()
        }
        Some(value) => value
            .as_array()?
            .iter()
            .map(|value| text(Some(value)))
            .collect::<Option<Vec<_>>>()?,
        None if host == Some("openrouter.ai") => Vec::new(),
        None => return None,
    };
    if options.get("mandatory").and_then(Value::as_bool) == Some(true) {
        levels.retain(|level| level != "none");
    }
    Some(levels)
}

fn text(value: Option<&Value>) -> Option<String> {
    value?
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .map(String::from)
}

fn path(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|part| (*part).into()).collect()
}

pub(super) fn control(
    model: &ModelConfig,
    item: &Value,
    capabilities: &Value,
    source: &str,
    host: Option<&str>,
) -> Option<Value> {
    if capabilities.get("reasoning").and_then(Value::as_bool) == Some(false) {
        return None;
    }
    let mut control = item
        .get("reasoning_control")
        .and_then(|value| serde_json::from_value::<ModelReasoningControl>(value.clone()).ok())
        .unwrap_or_default();
    let native_efforts = capabilities
        .get("reasoning_efforts")
        .and_then(Value::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(|value| text(Some(value)))
                .collect()
        });
    if control.efforts.is_none() {
        control.efforts = native_efforts;
    }
    if control.effort_path.is_none()
        && control
            .efforts
            .as_ref()
            .is_some_and(|levels| !levels.is_empty())
    {
        let endpoint = reqwest::Url::parse(&model.base_url).ok();
        control.effort_path = super::profiles::effort_path(
            &model.provider.to_ascii_lowercase(),
            endpoint.as_ref().and_then(|url| url.host_str()),
        );
    }
    if let Some(options) = item.get("reasoning").and_then(Value::as_object) {
        if host == Some("openrouter.ai") {
            control
                .enabled_path
                .get_or_insert_with(|| path(&["reasoning", "enabled"]));
            if options.get("supports_max_tokens").and_then(Value::as_bool) == Some(true) {
                control
                    .budget_path
                    .get_or_insert_with(|| path(&["reasoning", "max_tokens"]));
            }
        }
        if control.default_effort.is_none() {
            control.default_effort = text(options.get("default_effort"));
        }
        if control.default_enabled.is_none() {
            control.default_enabled = options.get("default_enabled").and_then(Value::as_bool);
        }
    } else if control.default_effort.is_none() {
        control.default_effort = text(item.pointer("/effort/default_level"));
    }
    if control == ModelReasoningControl::default() {
        return None;
    }
    control.source.get_or_insert_with(|| source.into());
    control.basis.get_or_insert(ModelReasoningBasis::Declared);
    serde_json::to_value(control).ok()
}
