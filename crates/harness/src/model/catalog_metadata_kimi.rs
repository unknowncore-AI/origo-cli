//! Kimi's public DocTable data lives in its HTML manifest, not the Markdown export.
use super::{token_pricing, version};
use serde_json::{json, Map, Value};

pub(super) const SOURCE: &str = "https://platform.kimi.ai/docs/pricing/chat";

fn quoted_end(input: &str, start: usize) -> Option<usize> {
    let bytes = input.as_bytes();
    let quote = bytes[start];
    let mut offset = start + 1;
    while offset < bytes.len() {
        match bytes[offset] {
            b'\\' => offset += 2,
            value if value == quote => return Some(offset + 1),
            _ => offset += 1,
        }
    }
    None
}

fn literals(input: &str) -> Option<Vec<&str>> {
    let bytes = input.as_bytes();
    let mut result = Vec::new();
    let mut offset = 0;
    while offset < bytes.len() {
        if matches!(bytes[offset], b'\'' | b'"' | b'`') {
            let end = quoted_end(input, offset)?;
            let value = &input[offset + 1..end - 1];
            if !value.contains('\\') && !value.contains("${") {
                result.push(value);
            }
            offset = end;
        } else {
            offset += 1;
        }
    }
    Some(result)
}

// Read literal array boundaries, respecting strings and JSX call arguments.
// The compiled document is data here; no JavaScript is evaluated.
fn array_items(input: &str) -> Option<(Vec<&str>, &str)> {
    let input = input.trim_start().strip_prefix('[')?;
    let bytes = input.as_bytes();
    let mut result = Vec::new();
    let mut nested = Vec::new();
    let (mut offset, mut start) = (0, 0);
    while offset < bytes.len() {
        match bytes[offset] {
            b'\'' | b'"' | b'`' => {
                offset = quoted_end(input, offset)?;
                continue;
            }
            b'[' => nested.push(b']'),
            b'{' => nested.push(b'}'),
            b'(' => nested.push(b')'),
            b']' if nested.is_empty() => {
                let last = input[start..offset].trim();
                if !last.is_empty() {
                    result.push(last);
                }
                return Some((result, &input[offset + 1..]));
            }
            b']' | b'}' | b')' => {
                if nested.pop() != Some(bytes[offset]) {
                    return None;
                }
            }
            b',' if nested.is_empty() => {
                result.push(input[start..offset].trim());
                start = offset + 1;
            }
            _ => {}
        }
        offset += 1;
    }
    None
}

fn column(cell: &str) -> Option<&'static str> {
    literals(cell)?.into_iter().find_map(|label| match label {
        "Model" => Some("model"),
        "Input" => Some("prompt"),
        "Output" => Some("completion"),
        "Cached Input" => Some("input_cache_read"),
        "5m writes" => Some("input_cache_write"),
        "1h writes" => Some("cache_write_1h_per_million"),
        _ => None,
    })
}

fn dollars(cell: &str) -> Option<f64> {
    literals(cell)?.into_iter().find_map(|literal| {
        literal
            .strip_prefix('$')?
            .strip_suffix(" / MTok")?
            .parse::<f64>()
            .ok()
            .filter(|amount| amount.is_finite() && *amount >= 0.0)
    })
}

pub(super) fn kimi_metadata(body: &str) -> Map<String, Value> {
    let mut result = Map::new();
    let Some(document) = body
        .split_once("<template data-mint=\"manifest\">")
        .and_then(|(_, tail)| tail.split_once("</template>"))
        .and_then(|(data, _)| serde_json::from_str::<Value>(data).ok())
    else {
        return result;
    };
    let Some(compiled) = document
        .pointer("/page/mdx/mdxSource/compiledSource")
        .and_then(Value::as_str)
    else {
        return result;
    };
    let rev = version(body.as_bytes());
    for table in compiled.split("DocTable,{").skip(1) {
        let Some((columns, tail)) = table
            .split_once("columns:")
            .and_then(|(_, data)| array_items(data))
        else {
            continue;
        };
        let Some((rows, _)) = tail
            .split_once("rows:")
            .and_then(|(_, data)| array_items(data))
        else {
            continue;
        };
        let fields: Vec<_> = columns.iter().map(|cell| column(cell)).collect();
        for row in rows {
            let Some((cells, _)) =
                array_items(row).filter(|(cells, _)| cells.len() == fields.len())
            else {
                continue;
            };
            let mut id = None;
            let mut rates = Map::new();
            for (field, cell) in fields.iter().zip(cells) {
                match field {
                    Some("model") => {
                        id = literals(cell).and_then(|values| {
                            values.into_iter().find(|value| {
                                value.starts_with("kimi-")
                                    && value.bytes().all(|byte| {
                                        byte.is_ascii_alphanumeric() || b"-._".contains(&byte)
                                    })
                            })
                        });
                    }
                    Some(field) => {
                        if let Some(amount) = dollars(cell) {
                            rates.insert((*field).into(), json!(amount));
                        }
                    }
                    None => {}
                }
            }
            let Some(id) = id else { continue };
            let Some(mut pricing) =
                token_pricing(&Value::Object(rates.clone()), "USD", SOURCE, &rev, 1.0)
            else {
                continue;
            };
            if let Some(rate) = rates.get("cache_write_1h_per_million") {
                pricing["cache_write_1h_per_million"] = rate.clone();
            }
            result.insert(
                id.into(),
                json!({"source":SOURCE,"version":rev,
                    "pricing_options":[{"label":"Standard","pricing":pricing,
                        "conditions":{"service_tier":"standard"}}]}),
            );
        }
    }
    result
}
