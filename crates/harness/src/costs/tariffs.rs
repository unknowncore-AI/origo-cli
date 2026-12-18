//! Select one tariff using the recorded request and provider usage.
use aros_protocol::{ModelConfig, ModelPricing, ModelPricingOption, Usage};
use chrono::{DateTime, Datelike, Timelike, Utc};
use serde_json::Value;

pub(super) fn select(
    options: &[ModelPricingOption],
    model: &ModelConfig,
    raw: &Value,
    usage: &Usage,
    started_at: Option<&str>,
) -> Option<ModelPricing> {
    let at = started_at
        .and_then(|v| DateTime::parse_from_rfc3339(v).ok())
        .map(|v| v.with_timezone(&Utc));
    let mut selected: Option<&ModelPricing> = None;
    let mut base = None;
    let mut uncertain = false;
    for option in options {
        if option.conditions.get("kind").and_then(Value::as_str) == Some("base") {
            base = Some(&option.pricing);
            continue;
        }
        match matches(&option.conditions, model, raw, usage, at.as_ref()) {
            Some(false) => (),
            None => uncertain = true,
            Some(true) => {
                if selected.is_some_and(|previous| previous != &option.pricing) {
                    return None;
                }
                selected = Some(&option.pricing);
            }
        }
    }
    if uncertain {
        return None;
    }
    selected
        .or(base)
        .filter(|p| super::validate(Some(p)).is_ok())
        .cloned()
}

fn matches(
    conditions: &Value,
    model: &ModelConfig,
    raw: &Value,
    usage: &Usage,
    at: Option<&DateTime<Utc>>,
) -> Option<bool> {
    let fields = conditions.as_object()?;
    if fields.len() == 1 && fields.contains_key("source_text") {
        return None;
    }
    let mut unknown = false;
    for (key, value) in fields {
        let result = match key.as_str() {
            "source_text" => Some(true),
            "min_prompt_tokens" => usage
                .input_tokens
                .zip(value.as_u64())
                .map(|(n, limit)| n >= limit),
            "max_prompt_tokens" => usage
                .input_tokens
                .zip(value.as_u64())
                .map(|(n, limit)| n <= limit),
            "valid_from" | "valid_until" => at.zip(value.as_str()).and_then(|(at, limit)| {
                let limit = DateTime::parse_from_rfc3339(limit).ok()?;
                Some(if key == "valid_from" {
                    at >= &limit
                } else {
                    at < &limit
                })
            }),
            "service_tier" => {
                let tier = raw
                    .get("service_tier")
                    .and_then(Value::as_str)
                    .or_else(|| raw.pointer("/usage/speed").and_then(Value::as_str))
                    .or_else(|| model.extra_body.get("service_tier").and_then(Value::as_str))
                    .or_else(|| model.extra_body.get("speed").and_then(Value::as_str))
                    .unwrap_or("standard");
                let tier = match tier {
                    "auto" | "default" => "standard",
                    "priority"
                        if matches!(
                            model.provider.as_str(),
                            "openai" | "openai_responses" | "azure_openai" | "azure_responses"
                        ) =>
                    {
                        "fast"
                    }
                    tier => tier,
                };
                value.as_str().map(|expected| expected == tier)
            }
            "cache_mode" => raw
                .get("_request_cache_mode")
                .and_then(Value::as_str)
                .zip(value.as_str())
                .map(|(actual, expected)| actual == expected),
            "inference_geo" => value.as_str().map(|expected| {
                expected
                    == model
                        .extra_body
                        .get("inference_geo")
                        .and_then(Value::as_str)
                        .unwrap_or("global")
            }),
            "period" => {
                // Schedules are normalized from the referenced provider document.
                // Public-holiday exclusions require an explicit calendar for the year.
                let windows = fields.get("utc_peak_windows").and_then(Value::as_array);
                at.zip(windows).and_then(|(at, windows)| {
                    let weekday = at.weekday().number_from_monday();
                    let minute = at.hour() * 60 + at.minute();
                    let peak = windows.iter().any(|window| {
                        window["weekdays"].as_array().is_some_and(|days| {
                            days.iter().any(|d| d.as_u64() == Some(weekday as u64))
                        }) && window["start_minute"]
                            .as_u64()
                            .is_some_and(|v| minute as u64 >= v)
                            && window["end_minute"]
                                .as_u64()
                                .is_some_and(|v| (minute as u64) < v)
                    });
                    if peak && fields.get("excludes_public_holidays").is_some() {
                        return None;
                    }
                    value.as_str().map(|period| match period {
                        "peak" => peak,
                        "off_peak" => !peak,
                        _ => false,
                    })
                })
            }
            "utc_peak_windows" | "excludes_public_holidays" if fields.contains_key("period") => {
                Some(true)
            }
            _ => None,
        };
        match result {
            Some(false) => return Some(false),
            None => unknown = true,
            Some(true) => (),
        }
    }
    (!unknown).then_some(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn option(rate: f64, conditions: Value) -> ModelPricingOption {
        ModelPricingOption {
            label: "fixture tariff".into(),
            conditions,
            pricing: ModelPricing {
                currency: "USD".into(),
                version: "fixture".into(),
                source: "https://official.test/pricing".into(),
                input_per_million: rate,
                output_per_million: rate,
                ..Default::default()
            },
        }
    }
    #[test]
    fn tariffs_use_actual_length_time_and_service_without_a_range() {
        let options = vec![
            option(
                1.0,
                json!({"max_prompt_tokens":272000,"service_tier":"standard","valid_until":"2026-12-01T00:00:00Z"}),
            ),
            option(
                2.0,
                json!({"min_prompt_tokens":272001,"service_tier":"standard","valid_until":"2026-12-01T00:00:00Z"}),
            ),
            option(
                4.0,
                json!({"service_tier":"standard","valid_from":"2026-12-01T00:00:00Z"}),
            ),
        ];
        let model = ModelConfig::default();
        let usage = Usage {
            input_tokens: Some(300000),
            ..Default::default()
        };
        assert_eq!(
            select(
                &options,
                &model,
                &Value::Null,
                &usage,
                Some("2026-11-04T10:00:00Z")
            )
            .unwrap()
            .input_per_million,
            2.0
        );
        assert_eq!(
            select(
                &options,
                &model,
                &Value::Null,
                &usage,
                Some("2026-12-01T00:00:00Z")
            )
            .unwrap()
            .input_per_million,
            4.0
        );
        assert!(select(
            &options,
            &model,
            &json!({"service_tier":"priority"}),
            &usage,
            Some("2026-11-04T10:00:00Z")
        )
        .is_none());
        assert!(select(&options, &model, &Value::Null, &usage, None).is_none());
        assert!(select(
            &[option(
                1.0,
                json!({"source_text":"requires negotiated contract"})
            )],
            &model,
            &Value::Null,
            &usage,
            None
        )
        .is_none());
    }
    #[test]
    fn base_tariff_applies_only_after_known_overrides_are_excluded() {
        let model = ModelConfig::default();
        let options = vec![
            option(1.0, json!({"kind":"base"})),
            option(2.0, json!({"min_prompt_tokens":1000})),
        ];
        assert_eq!(
            select(
                &options,
                &model,
                &Value::Null,
                &Usage {
                    input_tokens: Some(10),
                    ..Default::default()
                },
                None
            )
            .unwrap()
            .input_per_million,
            1.0
        );
        assert!(select(&options, &model, &Value::Null, &Usage::default(), None).is_none());
    }
    #[test]
    fn implicit_cache_requires_the_actual_request_mode() {
        let model = ModelConfig::default();
        let options = vec![option(1.0, json!({"cache_mode":"implicit"}))];
        let usage = Usage::default();
        assert!(select(&options, &model, &Value::Null, &usage, None).is_none());
        assert!(select(
            &options,
            &model,
            &json!({"_request_cache_mode":"explicit"}),
            &usage,
            None
        )
        .is_none());
        assert!(select(
            &options,
            &model,
            &json!({"_request_cache_mode":"implicit"}),
            &usage,
            None
        )
        .is_some());
    }
}
