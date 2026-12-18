use aros_protocol::{ReportedCacheUsage, Usage};
use serde_json::Value;
fn count(v: &Value) -> Option<u64> {
    v.as_u64().or_else(|| {
        v.as_f64()
            .filter(|v| v.is_finite() && *v >= 0.0 && *v < u64::MAX as f64 && v.fract() == 0.0)
            .map(|v| v as u64)
    })
}
fn optional(v: Option<&Value>) -> Option<u64> {
    v.map(count).unwrap_or(Some(0))
}
// Reporting differs from price calculation: an omitted meter is unknown,
// including for providers whose billing treats an omitted cache meter as zero.
pub(crate) fn reported_cache(provider: &str, raw: &Value) -> ReportedCacheUsage {
    let u = &raw["usage"];
    let (read, write) = match provider {
        "anthropic" => (
            count(&u["cache_read_input_tokens"]),
            count(&u["cache_creation_input_tokens"]),
        ),
        "bedrock_converse" => (
            count(&u["cacheReadInputTokens"]),
            count(&u["cacheWriteInputTokens"]),
        ),
        "gemini" | "vertex_gemini" => (
            count(&raw["usageMetadata"]["cachedContentTokenCount"]),
            None,
        ),
        "openai_responses" | "azure_responses" => (
            count(&u["input_tokens_details"]["cached_tokens"]),
            count(&u["input_tokens_details"]["cache_write_tokens"]),
        ),
        "openai" | "openai_compatible" | "openai-compatible" | "azure_openai" => (
            u.get("prompt_tokens_details")
                .and_then(|v| v.get("cached_tokens"))
                .or_else(|| u.get("prompt_cache_hit_tokens"))
                .and_then(count),
            None,
        ),
        _ => (None, None),
    };
    ReportedCacheUsage {
        read_tokens: read,
        write_tokens: write,
    }
}
pub(super) fn read(provider: &str, raw: &Value, usage: &Usage) -> Vec<(&'static str, Option<u64>)> {
    let input = usage.input_tokens;
    let output = usage.output_tokens;
    let cache = match provider {
        "anthropic" => {
            let u = &raw["usage"];
            let total = optional(u.get("cache_creation_input_tokens"));
            let long = optional(
                u.get("cache_creation")
                    .and_then(|v| v.get("ephemeral_1h_input_tokens")),
            );
            let short = total.zip(long).and_then(|(a, b)| a.checked_sub(b));
            return vec![
                ("input", count(&u["input_tokens"])),
                ("cache_read", optional(u.get("cache_read_input_tokens"))),
                ("cache_write", short),
                ("cache_write_1h", long),
                ("output", output),
            ];
        }
        "bedrock_converse" => {
            let u = &raw["usage"];
            let total = optional(u.get("cacheWriteInputTokens"));
            let long = match u.get("cacheDetails") {
                None => Some(0),
                Some(Value::Array(items)) => items
                    .iter()
                    .filter(|v| v["ttl"] == "1h")
                    .try_fold(0u64, |sum, v| sum.checked_add(count(&v["inputTokens"])?)),
                _ => None,
            };
            return vec![
                ("input", count(&u["inputTokens"])),
                ("cache_read", optional(u.get("cacheReadInputTokens"))),
                (
                    "cache_write",
                    total.zip(long).and_then(|(a, b)| a.checked_sub(b)),
                ),
                ("cache_write_1h", long),
                ("output", output),
            ];
        }
        "cohere" => {
            return vec![
                (
                    "input",
                    count(&raw["usage"]["billed_units"]["input_tokens"]),
                ),
                (
                    "output",
                    count(&raw["usage"]["billed_units"]["output_tokens"]),
                ),
            ]
        }
        "gemini" | "vertex_gemini" => optional(raw["usageMetadata"].get("cachedContentTokenCount")),
        "openai_responses" | "azure_responses" => {
            let details = &raw["usage"]["input_tokens_details"];
            let read = optional(details.get("cached_tokens"));
            let writes = optional(details.get("cache_write_tokens"));
            if details.get("cache_write_tokens").is_some() {
                let split = &details["cache_write_tokens_details"];
                let long = count(&split["ttl_12h_tokens"]);
                let short = count(&split["ttl_30m_tokens"]);
                let split_valid = short
                    .zip(long)
                    .zip(writes)
                    .is_some_and(|((short, long), total)| short.checked_add(long) == Some(total));
                return vec![
                    (
                        "input",
                        input
                            .zip(read)
                            .zip(writes)
                            .and_then(|((n, read), write)| n.checked_sub(read)?.checked_sub(write)),
                    ),
                    ("cache_read", read),
                    (
                        "cache_write",
                        if writes == Some(0) {
                            Some(0)
                        } else {
                            split_valid.then_some(short).flatten()
                        },
                    ),
                    (
                        "cache_write_12h",
                        if writes == Some(0) {
                            Some(0)
                        } else {
                            split_valid.then_some(long).flatten()
                        },
                    ),
                    ("output", output),
                ];
            }
            read
        }
        "openai" | "openai_compatible" | "openai-compatible" | "azure_openai" => optional(
            raw["usage"]
                .get("prompt_tokens_details")
                .and_then(|v| v.get("cached_tokens"))
                .or_else(|| raw["usage"].get("prompt_cache_hit_tokens")),
        ),
        "ollama" => Some(0),
        // Unmapped native protocols retain aggregate counters but do not guess
        // whether their input includes cache creation/read components.
        _ => None,
    };
    vec![
        (
            "input",
            input.zip(cache).and_then(|(a, b)| a.checked_sub(b)),
        ),
        ("cache_read", cache),
        ("output", output),
    ]
}
