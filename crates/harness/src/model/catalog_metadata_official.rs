//! Public vendor tariff documents. Prices are read from the document; model
//! identifiers and tariff conditions must be explicit before automatic use.
use super::{html_text, number, table_rows, token_pricing, version};
use chrono::{Days, NaiveDate};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

const ANTHROPIC: &str = "https://platform.claude.com/docs/en/about-claude/pricing";
const GEMINI: &str = "https://aistudio.google.com/docs/pricing";

fn markdown_rows(section: &str) -> impl Iterator<Item = Vec<&str>> {
    section.lines().filter_map(|line| {
        let line = line.trim();
        line.strip_prefix('|')
            .and_then(|line| line.strip_suffix('|'))
            .map(|line| line.split('|').map(str::trim).collect())
    })
}

fn dollars(text: &str) -> Option<f64> {
    let tail = text.split_once('$')?.1;
    let end = tail
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(tail.len());
    number(&Value::String(tail[..end].into()))
}

fn prompt_conditions(text: &str) -> Map<String, Value> {
    let mut result = Map::new();
    for (marker, key, exclusive) in [
        ("up to ", "max_prompt_tokens", false),
        ("over ", "min_prompt_tokens", true),
        ("<=", "max_prompt_tokens", false),
        ("≤", "max_prompt_tokens", false),
        (">", "min_prompt_tokens", true),
    ] {
        let Some((_, tail)) = text.split_once(marker) else {
            continue;
        };
        let digits: String = tail
            .trim_start()
            .chars()
            .take_while(|c| c.is_ascii_digit() || matches!(c, ',' | '.' | 'k' | 'K' | 'm' | 'M'))
            .filter(|c| *c != ',')
            .collect();
        let (digits, scale) = match digits.chars().last() {
            Some('k' | 'K') => (&digits[..digits.len() - 1], 1_000.0),
            Some('m' | 'M') => (&digits[..digits.len() - 1], 1_000_000.0),
            _ => (digits.as_str(), 1.0),
        };
        if let Some(value) = digits.parse::<f64>().ok().map(|n| n * scale) {
            if value.is_finite() && value >= 0.0 && value < u64::MAX as f64 {
                result.insert(key.into(), json!(value as u64 + u64::from(exclusive)));
            }
        }
    }
    result
}

// Prices use human titles. Resolve them only through the provider's Models
// response or this published API-ID row, never by manufacturing an API slug.
pub(super) fn anthropic_model_ids(overview: &str) -> BTreeMap<String, String> {
    let mut result = BTreeMap::new();
    let mut titles = Vec::new();
    for row in markdown_rows(overview) {
        if row.first() == Some(&"Feature") {
            titles = row.iter().skip(1).map(|s| s.to_string()).collect();
        } else if row.first() == Some(&"Claude API ID") {
            for (title, cell) in titles.iter().zip(row.iter().skip(1)) {
                let id = cell.trim_matches('`');
                if title.starts_with("Claude ")
                    && id.starts_with("claude-")
                    && !id.contains(char::is_whitespace)
                {
                    result.insert(title.clone(), id.to_owned());
                }
            }
        }
    }
    result
}

fn anthropic_title(text: &str) -> Option<&str> {
    let title = text.split(" (").next()?.trim();
    title.starts_with("Claude ").then_some(title)
}

fn model_generation(text: &str) -> Option<(u32, u32)> {
    let value = text
        .split_whitespace()
        .find(|word| word.starts_with(|c: char| c.is_ascii_digit()))?;
    let mut parts = value.split('.');
    Some((
        parts.next()?.parse().ok()?,
        parts.next().unwrap_or("0").parse().ok()?,
    ))
}

fn options_entry<'a>(
    result: &'a mut Map<String, Value>,
    id: &str,
    source: &str,
    rev: &str,
) -> &'a mut Vec<Value> {
    result
        .entry(id.to_owned())
        .or_insert_with(|| json!({"source":source,"version":rev,"pricing_options":[]}))
        ["pricing_options"]
        .as_array_mut()
        .unwrap()
}

pub(super) fn anthropic_metadata(body: &str) -> Map<String, Value> {
    let mut result = Map::new();
    let rev = version(body.as_bytes());
    let Some(section) = body
        .split_once("## Model pricing")
        .map(|v| v.1.split("\n## ").next().unwrap_or(v.1))
    else {
        return result;
    };
    for row in markdown_rows(section) {
        if row.len() != 6 {
            continue;
        }
        let Some(id) = anthropic_title(row[0]) else {
            continue;
        };
        let rates: Option<Vec<_>> = row[1..].iter().map(|cell| dollars(cell)).collect();
        let Some(rates) = rates else { continue };
        let mut conditions = prompt_conditions(row[0]);
        conditions.insert("service_tier".into(), json!("standard"));
        conditions.insert("inference_geo".into(), json!("global"));
        let pricing = json!({"currency":"USD","source":ANTHROPIC,"version":rev,
            "input_per_million":rates[0],"output_per_million":rates[4],
            "cache_write_per_million":rates[1],"cache_write_1h_per_million":rates[2],
            "cached_input_per_million":rates[3]});
        options_entry(&mut result, id, ANTHROPIC, &rev)
            .push(json!({"label":"Standard","pricing":pricing,"conditions":conditions}));
    }
    for (heading, tier, label) in [
        ("### Fast mode pricing", "fast", "Fast"),
        ("### Batch processing", "batch", "Batch"),
    ] {
        if let Some(section) = body
            .split_once(heading)
            .map(|v| v.1.split("\n### ").next().unwrap_or(v.1))
        {
            for row in markdown_rows(section) {
                if row.len() != 3 {
                    continue;
                }
                let Some(id) = anthropic_title(row[0]) else {
                    continue;
                };
                let Some((input, output)) = dollars(row[1]).zip(dollars(row[2])) else {
                    continue;
                };
                let Some(options) = result
                    .get_mut(id)
                    .and_then(|v| v["pricing_options"].as_array_mut())
                else {
                    continue;
                };
                let own_conditions = prompt_conditions(row[0]);
                let Some(mut fast) = options
                    .iter()
                    .find(|option| {
                        option["conditions"]["service_tier"] == "standard"
                            && own_conditions
                                .iter()
                                .all(|(key, value)| option["conditions"].get(key) == Some(value))
                    })
                    .cloned()
                else {
                    continue;
                };
                let Some(base) = fast["pricing"]["input_per_million"]
                    .as_f64()
                    .filter(|n| *n > 0.0)
                else {
                    continue;
                };
                for field in [
                    "cached_input_per_million",
                    "cache_write_per_million",
                    "cache_write_1h_per_million",
                ] {
                    if let Some(rate) = fast["pricing"][field].as_f64() {
                        fast["pricing"][field] = json!(rate * input / base);
                    }
                }
                fast["pricing"]["input_per_million"] = json!(input);
                fast["pricing"]["output_per_million"] = json!(output);
                fast["conditions"]["service_tier"] = json!(tier);
                fast["label"] = json!(label);
                options.push(fast);
            }
        }
    }
    if let Some(section) = body
        .split_once("### Data residency pricing")
        .map(|v| v.1.split("\n### ").next().unwrap_or(v.1))
    {
        if section.contains("US-only") && section.contains("all token pricing categories") {
            let multiplier = section
                .split_whitespace()
                .find_map(|word| word.strip_suffix('x')?.parse::<f64>().ok())
                .filter(|v| v.is_finite() && *v > 0.0);
            if let Some(multiplier) = multiplier {
                for (title, metadata) in &mut result {
                    let minimum = section
                        .split_once("For Claude ")
                        .and_then(|(_, text)| model_generation(text));
                    if !minimum
                        .zip(model_generation(title))
                        .is_some_and(|(minimum, actual)| actual >= minimum)
                    {
                        continue;
                    }
                    let options = metadata["pricing_options"].as_array_mut().unwrap();
                    let us: Vec<_> = options
                        .iter()
                        .cloned()
                        .map(|mut entry| {
                            for field in [
                                "input_per_million",
                                "output_per_million",
                                "cached_input_per_million",
                                "cache_write_per_million",
                                "cache_write_1h_per_million",
                            ] {
                                if let Some(rate) = entry["pricing"][field].as_f64() {
                                    entry["pricing"][field] = json!(rate * multiplier);
                                }
                            }
                            entry["conditions"]["inference_geo"] = json!("us");
                            entry["label"] = json!(format!(
                                "{} · US",
                                entry["label"].as_str().unwrap_or("Standard")
                            ));
                            entry
                        })
                        .collect();
                    options.extend(us);
                }
            }
        }
    }
    result
}

fn decode_entities(text: &str) -> String {
    let mut result = text.to_owned();
    for (entity, value) in [
        ("&quot;", "\""),
        ("&#39;", "'"),
        ("&lt;", "<"),
        ("&gt;", ">"),
        ("&amp;", "&"),
    ] {
        result = result.replace(entity, value);
    }
    result
}

fn document_markdown(body: &str) -> String {
    body.split_once("<noscript><pre")
        .and_then(|(_, body)| body.split_once('>'))
        .and_then(|(_, body)| body.split_once("</pre>"))
        .map_or_else(|| body.to_owned(), |(text, _)| decode_entities(text))
}

fn dated_condition(text: &str, marker: &str, inclusive_end: bool) -> Option<String> {
    let tail = text.split_once(marker)?.1.trim();
    let mut words = tail.split_whitespace();
    let date = format!(
        "{} {} {}",
        words.next()?,
        words.next()?,
        words.next()?.trim_end_matches('.')
    );
    let date = NaiveDate::parse_from_str(&date, "%B %d, %Y").ok()?;
    let date = if inclusive_end {
        date.checked_add_days(Days::new(1))?
    } else {
        date
    };
    Some(format!("{date}T00:00:00Z"))
}

fn price_clauses(cell: &str) -> Vec<(f64, Map<String, Value>)> {
    cell.split('$')
        .skip(1)
        .filter_map(|part| {
            if part.contains("storage price") || part.contains("per image") || part.contains("/min")
            {
                return None;
            }
            let amount = dollars(&format!("${part}"))?;
            let mut conditions = prompt_conditions(part);
            if let Some(date) = dated_condition(part, "through ", true) {
                conditions.insert("valid_until".into(), json!(date));
            }
            if let Some(date) = dated_condition(part, "starting ", false) {
                conditions.insert("valid_from".into(), json!(date));
            }
            // Preserve conditions this reader cannot resolve; a plain number is
            // only accepted for the standard text-token meter in a per-MTok table.
            let all_modalities = part.contains("text / image / video / audio");
            if (!all_modalities
                && (part.contains("audio") || part.contains("image") || part.contains("video")))
                || (part.contains("prompts")
                    && !conditions.contains_key("min_prompt_tokens")
                    && !conditions.contains_key("max_prompt_tokens"))
                || (part.contains("starting") && !conditions.contains_key("valid_from"))
                || (part.contains("through") && !conditions.contains_key("valid_until"))
            {
                conditions.insert("unresolved_condition".into(), json!(part.trim()));
            }
            Some((amount, conditions))
        })
        .collect()
}

fn matching_price<'a>(
    clauses: &'a [(f64, Map<String, Value>)],
    conditions: &Map<String, Value>,
) -> Option<&'a f64> {
    let mut found = clauses.iter().filter(|(_, own)| {
        own.iter()
            .all(|(key, value)| conditions.get(key) == Some(value))
    });
    let value = &found.next()?.0;
    found.next().is_none().then_some(value)
}

pub(super) fn gemini_metadata(body: &str) -> Map<String, Value> {
    let mut result = Map::new();
    let rev = version(body.as_bytes());
    let text = document_markdown(body);
    for section in text.split("\n## ").skip(1) {
        let Some(id) = section
            .split("[`")
            .skip(1)
            .filter_map(|part| part.split_once("`](").map(|v| v.0))
            .find(|id| id.starts_with("gemini-") && !id.contains(char::is_whitespace))
        else {
            continue;
        };
        for tab in section.split("{% tab title=\"").skip(1) {
            let Some((title, tab)) = tab.split_once('"') else {
                continue;
            };
            let tier = match title {
                "Standard" => "standard",
                "Batch" => "batch",
                "Flex" => "flex",
                "Priority" => "priority",
                _ => continue,
            };
            let tab = tab.split("{% /tab %}").next().unwrap_or(tab);
            let Some(table) = tab
                .split_once("{% table %}")
                .map(|v| v.1.split("{% /table %}").next().unwrap_or(v.1))
            else {
                continue;
            };
            if !table.contains("per 1M tokens in USD") {
                continue;
            }
            let mut input = vec![];
            let mut output = vec![];
            let mut cache = vec![];
            for row in table.split("\n  ---") {
                let cells: Vec<_> = row.split("\n  * ").skip(1).collect();
                if cells.len() != 3 {
                    continue;
                }
                let clauses = price_clauses(cells[2]);
                match cells[0].trim() {
                    "Input price" => input = clauses,
                    name if name.starts_with("Output price") => output = clauses,
                    "Context caching price" => cache = clauses,
                    _ => {}
                }
            }
            for (input, mut conditions) in input {
                let Some(output) = matching_price(&output, &conditions).copied() else {
                    continue;
                };
                let cached = matching_price(&cache, &conditions).copied();
                let prices = json!({"prompt":input,"completion":output,"input_cache_read":cached});
                let Some(pricing) = token_pricing(&prices, "USD", GEMINI, &rev, 1.0) else {
                    continue;
                };
                conditions.insert("service_tier".into(), json!(tier));
                let entry = json!({"label":title,"pricing":pricing,"conditions":conditions});
                for key in [id.to_owned(), format!("models/{id}")] {
                    options_entry(&mut result, &key, GEMINI, &rev).push(entry.clone());
                }
            }
        }
    }
    result
}

fn aliyun_page(body: &str) -> Option<Value> {
    let (_, data) = body.split_once("window.__ICE_PAGE_PROPS__=")?;
    serde_json::Deserializer::from_str(data)
        .into_iter::<Value>()
        .next()?
        .ok()
}

fn without_blockquotes(html: &str) -> String {
    let mut result = String::new();
    let mut rest = html;
    while let Some((before, after)) = rest.split_once("<blockquote") {
        result.push_str(before);
        let Some((_, tail)) = after.split_once("</blockquote>") else {
            return result;
        };
        rest = tail;
    }
    result.push_str(rest);
    result.replace("<p>", " ").replace("</p>", " ")
}

fn api_ids(text: &str) -> Vec<&str> {
    text.split(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '-' | '.' | '_' | '/'))
        .filter(|s| s.contains('-') && s.starts_with(|c: char| c.is_ascii_alphabetic()))
        .collect()
}

fn yuan(cell: &str) -> Option<f64> {
    let value = cell.trim().strip_suffix('元')?.trim();
    number(&json!(value))
}

fn yuan_input(cell: &str) -> Option<(f64, Option<f64>)> {
    match cell.split_once("缓存命中输入：") {
        Some((input, cached)) => Some((yuan(input)?, Some(yuan(cached)?))),
        None => Some((yuan(cell)?, None)),
    }
}

fn chinese_prompt_conditions(text: &str) -> Option<Map<String, Value>> {
    let text = text.replace(' ', "");
    let (minimum, maximum) = text.split_once("<Token≤")?;
    let mut conditions = prompt_conditions(&format!("≤{maximum}"));
    conditions.extend(prompt_conditions(&format!(">{minimum}")));
    (conditions.len() == 2).then_some(conditions)
}

fn aliyun_catalog(content: &str, rev: &str) -> Map<String, Value> {
    const SOURCE: &str = "https://help.aliyun.com/zh/model-studio/model-pricing";
    let mut result = Map::new();
    for section in content.split("<h4").skip(1) {
        let Some((heading, tables)) = section.split_once("</h4>") else {
            continue;
        };
        if !html_text(heading.split_once('>').map_or(heading, |v| v.1)).contains("北京") {
            continue;
        }
        let tables = tables
            .split("<h2")
            .next()
            .unwrap_or(tables)
            .split("<h3")
            .next()
            .unwrap_or(tables);
        for table in tables.split("<table").skip(1) {
            let Some((table, _)) = table.split_once("</table>") else {
                continue;
            };
            let table = without_blockquotes(&format!("<table{table}</table>"));
            let rows = table_rows(&table);
            let Some(header) = rows.first() else { continue };
            let Some(id_column) = header.iter().position(|s| s.contains("模型 ID")) else {
                continue;
            };
            let Some(input_column) = header
                .iter()
                .position(|s| s.contains("输入单价") && s.contains("每百万"))
            else {
                continue;
            };
            let output_columns: Vec<_> = header
                .iter()
                .enumerate()
                .filter(|(_, s)| s.contains("输出单价") && s.contains("每百万"))
                .map(|(i, _)| i)
                .collect();
            if output_columns.is_empty() {
                continue;
            }
            let prompt_column = header
                .iter()
                .position(|s| s.contains("单次请求的输入") && s.contains("Token"));
            let mode_column = header.iter().position(|s| s == "模式");
            for row in rows.iter().skip(1) {
                if row.len() != header.len() {
                    continue;
                }
                let Some((input, cached_input)) = yuan_input(&row[input_column]) else {
                    continue;
                };
                let outputs: Option<Vec<_>> =
                    output_columns.iter().map(|&i| yuan(&row[i])).collect();
                let Some(outputs) = outputs else { continue };
                // Separate thinking/output tariffs need the actual mode; they
                // must not silently use the first column.
                if !outputs.iter().all(|rate| *rate == outputs[0]) {
                    continue;
                }
                let mut conditions = Map::new();
                conditions.insert("service_tier".into(), json!("standard"));
                if let Some(column) = prompt_column {
                    if !["无阶梯计价", "不区分阶梯"].contains(&row[column].as_str()) {
                        let Some(bounds) = chinese_prompt_conditions(&row[column]) else {
                            continue;
                        };
                        conditions.extend(bounds);
                    }
                }
                if let Some(column) = mode_column {
                    let mode = row[column].split(['（', '(']).next().unwrap_or("").trim();
                    if ![
                        "非思考和思考模式",
                        "思考和非思考模式",
                        "仅非思考模式",
                        "仅思考模式",
                        "思考与非思考",
                        "非思考与思考",
                    ]
                    .contains(&mode)
                    {
                        conditions.insert("unresolved_mode".into(), json!(row[column]));
                    }
                }
                let Some(mut pricing) = token_pricing(
                    &json!({"prompt":input,"completion":outputs[0]}),
                    "CNY",
                    SOURCE,
                    rev,
                    1.0,
                ) else {
                    continue;
                };
                if let Some(rate) = cached_input {
                    pricing["cached_input_per_million"] = json!(rate);
                }
                for id in api_ids(&row[id_column]) {
                    let entry = json!({"label":"China (Beijing)","pricing":pricing,"conditions":conditions});
                    let entries = options_entry(&mut result, id, SOURCE, rev);
                    if !entries.contains(&entry) {
                        entries.push(entry);
                    }
                }
            }
        }
    }
    result
}

/// Apply only explicitly documented implicit-cache ratios for the Beijing
/// models. Region-dependent and console-only tariffs remain absent.
pub(super) fn aliyun_apply_cache(body: &str, metadata: &mut Map<String, Value>) {
    let Some(page) = aliyun_page(body) else {
        return;
    };
    let Some(content) = page["docDetailData"]["storeData"]["data"]["content"].as_str() else {
        return;
    };
    let Some((_, implicit)) = content.split_once("id=\"隐式缓存\"") else {
        return;
    };
    let Some((_, billing)) = implicit.split_once("id=\"如何计费-2\"") else {
        return;
    };
    let billing = billing.split("<h3").next().unwrap_or(billing);
    let mut ratios = BTreeMap::new();
    for item in billing.split("<li>").skip(1) {
        let Some((item, _)) = item.split_once("</li>") else {
            continue;
        };
        let text = html_text(item);
        // These sentences contain conditional geography or an unavailable rate.
        if text.contains("地域") || text.contains("控制台") || text.contains("除外") {
            continue;
        }
        for clause in text.split(['；', '，', '。']) {
            let Some((prefix, ratio)) = clause.rsplit_once('为') else {
                continue;
            };
            let Some((_, ratio)) = ratio.rsplit_once("单价的").or(Some(("", ratio))) else {
                continue;
            };
            let Some(percent) = ratio
                .trim()
                .strip_suffix('%')
                .and_then(|s| s.trim().parse::<f64>().ok())
            else {
                continue;
            };
            if !percent.is_finite() || !(0.0..=100.0).contains(&percent) {
                continue;
            }
            for id in api_ids(prefix) {
                ratios.insert(id.to_owned(), percent / 100.0);
            }
        }
    }
    for (id, ratio) in ratios {
        let Some(entry) = metadata.get_mut(&id) else {
            continue;
        };
        let Some(options) = entry["pricing_options"].as_array_mut() else {
            continue;
        };
        for option in options {
            if option["pricing"].get("cached_input_per_million").is_some() {
                continue;
            }
            let Some(input) = option["pricing"]["input_per_million"].as_f64() else {
                continue;
            };
            option["pricing"]["cached_input_per_million"] = json!(input * ratio);
            option["conditions"]["cache_mode"] = json!("implicit");
        }
        entry["cache_source"] = json!("https://help.aliyun.com/zh/model-studio/context-cache");
    }
}

pub(super) fn aliyun_metadata(body: &str) -> Map<String, Value> {
    let mut result = Map::new();
    let Some(page) = aliyun_page(body) else {
        return result;
    };
    let data = &page["docDetailData"]["storeData"]["data"];
    if let Some(content) = data["content"].as_str() {
        let catalog = aliyun_catalog(content, &version(body.as_bytes()));
        if !catalog.is_empty() {
            return catalog;
        }
    }
    let Some(id) = data["title"]
        .as_str()
        .filter(|id| !id.is_empty() && !id.contains(char::is_whitespace))
    else {
        return result;
    };
    let Some(content) = data["content"].as_str() else {
        return result;
    };
    // The exact API ID must also occur in the article's code content.
    if !content.contains(&format!("<code>{id}</code>")) {
        return result;
    }
    let Some(alias) = page["docDetailData"]["storeData"]["alias"]
        .as_str()
        .filter(|s| s.starts_with("/model-studio/"))
    else {
        return result;
    };
    let source = format!("https://help.aliyun.com/en{alias}");
    let rev = version(body.as_bytes());
    let Some(pricing_section) = content
        .split_once("id=\"pricing\"")
        .map(|v| v.1.split("<h2").next().unwrap_or(v.1))
    else {
        return result;
    };
    let Some(beijing) = pricing_section
        .split_once(">China (Beijing)</h4>")
        .map(|v| v.1)
    else {
        return result;
    };
    let rows = table_rows(beijing);
    if !rows
        .first()
        .is_some_and(|row| row.iter().any(|cell| cell == "Price (CNY)"))
    {
        return result;
    }
    let mut prices = Map::new();
    for row in rows.iter().skip(1) {
        if row.len() != 3 || row[2] != "Per 1M tokens" {
            continue;
        }
        let field = match row[0].as_str() {
            "Input" => "prompt",
            "Output" => "completion",
            "Input (Cache Hit)" => "input_cache_read",
            _ => continue,
        };
        if let Some(price) = number(&json!(row[1])) {
            prices.insert(field.into(), json!(price));
        }
    }
    let Some(pricing) = token_pricing(&Value::Object(prices), "CNY", &source, &rev, 1.0) else {
        return result;
    };
    let mut metadata = json!({"source":source,"version":rev,"pricing":pricing});
    if let Some(context_section) = content
        .split_once("id=\"context-limits\"")
        .map(|v| v.1.split("<h2").next().unwrap_or(v.1))
    {
        for row in table_rows(context_section) {
            for pair in row.chunks_exact(2) {
                if pair[0] == "Context Window" {
                    if let Ok(tokens) = pair[1].replace(',', "").parse::<u64>() {
                        metadata["context_window"] = json!(tokens);
                    }
                }
            }
        }
    }
    result.insert(id.into(), metadata);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anthropic_preserves_prompt_thresholds_and_distinct_fast_rates() {
        let doc = "## Model pricing\n| Model | Base input tokens | 5m cache writes | 1h cache writes | Cache hits and refreshes | Output tokens |\n| Claude Opus 5.5 | $4 / MTok | $5 / MTok | $8 / MTok | $0.20 / MTok | $20 / MTok |\n| Claude Haiku 5.5 (for prompts up to 100,000 tokens) | $0.10 / MTok | $0.125 / MTok | $0.20 / MTok | $0.01 / MTok | $0.50 / MTok |\n| Claude Haiku 5.5 (for prompts over 100,000 tokens) | $0.50 / MTok | $0.625 / MTok | $1 / MTok | $0.05 / MTok | $2.50 / MTok |\n| Claude Imaginary 9 | $1 / MTok | $1 / MTok | $1 / MTok | $1 / MTok | $1 / MTok |\n## Features\n### Data residency pricing\nFor Claude 4.6 and later models, specifying US-only inference incurs a 1.1x multiplier on all token pricing categories.\n### Fast mode pricing\n| Model | Input | Output |\n| Claude Opus 5.5 | $8 USD / MTok | $40 USD / MTok |\n";
        let result = anthropic_metadata(doc);
        assert_eq!(result.len(), 3);
        assert!(!result.contains_key("claude-imaginary-9"));
        let options = result["Claude Opus 5.5"]["pricing_options"]
            .as_array()
            .unwrap();
        assert_eq!(options.len(), 4);
        assert_eq!(options[1]["conditions"]["service_tier"], "fast");
        assert_eq!(options[1]["pricing"]["cached_input_per_million"], 0.4);
        assert_eq!(options[2]["conditions"]["inference_geo"], "us");
        let haiku = &result["Claude Haiku 5.5"]["pricing_options"];
        assert_eq!(haiku[0]["conditions"]["max_prompt_tokens"], 100000);
        assert_eq!(haiku[1]["conditions"]["min_prompt_tokens"], 100001);
    }

    #[test]
    fn anthropic_ids_come_from_published_api_row_not_platform_names() {
        let doc = "| Feature | Claude Future 9.2 | Claude Other 10 |\n| Claude API ID | `claude-exact-new` | `claude-other-pinned` |\n| Amazon Bedrock ID | `anthropic.future` | `anthropic.other` |";
        let ids = anthropic_model_ids(doc);
        assert_eq!(ids["Claude Future 9.2"], "claude-exact-new");
        assert_eq!(ids["Claude Other 10"], "claude-other-pinned");
        assert!(!ids.values().any(|id| id.starts_with("anthropic.")));
    }

    #[test]
    fn aliyun_catalog_keeps_inline_cache_prices_and_mode_defaults() {
        let table = "<table><tr><th>模型 ID（Model ID）</th><th>模式</th><th>单次请求的输入Token数</th><th>输入单价（每百万Token）</th><th>输出单价（每百万Token）</th></tr><tr><td>vendor/model-prime</td><td>思考与非思考（默认开启思考）</td><td>不区分阶梯</td><td><p>26<span></span>元</p><p>缓存命中输入：1.3<span></span>元</p></td><td>136元</td></tr></table>";
        let page = json!({"docDetailData":{"storeData":{"data":{"content":format!("<h4>华北2（北京）</h4>{table}<h4>新加坡</h4>{}", table.replace("26", "29.167"))}}}});
        let mut result = aliyun_metadata(&format!("window.__ICE_PAGE_PROPS__={page};"));
        let options = result["vendor/model-prime"]["pricing_options"].clone();
        assert_eq!(options.as_array().map(Vec::len), Some(1));
        assert_eq!(options[0]["pricing"]["input_per_million"], 26.0);
        assert_eq!(options[0]["pricing"]["output_per_million"], 136.0);
        assert_eq!(options[0]["pricing"]["cached_input_per_million"], 1.3);
        assert_eq!(options[0]["conditions"], json!({"service_tier":"standard"}));
        let cache = json!({"docDetailData":{"storeData":{"data":{"content":"<h2 id=\"隐式缓存\">隐式缓存</h2><h3 id=\"如何计费-2\">计费</h3><ul><li>Vendor：vendor/model-prime 为 <strong>10%</strong></li></ul>"}}}});
        aliyun_apply_cache(&format!("window.__ICE_PAGE_PROPS__={cache};"), &mut result);
        assert_eq!(result["vendor/model-prime"]["pricing_options"], options);
        assert_eq!(yuan_input("26元 缓存命中输入：unknown"), None);
        assert_eq!(yuan_input("原价26元（限时8折）"), None);
    }

    #[test]
    fn aliyun_catalog_respects_region_tiers_and_explicit_cache_ratio() {
        let table = "<table><tr><th>模型 ID（Model ID）</th><th>单次请求的输入Token范围</th><th>输入单价（每百万Token）</th><th>输出单价（每百万Token）</th></tr><tr><td><p>vendor/model-new</p><blockquote>another-model is not an alias</blockquote></td><td>256K&lt;Token≤1M</td><td>13元</td><td>68元</td></tr><tr><td>vendor/model-promotion</td><td>0&lt;Token≤1M</td><td>原价13元（限时8折）</td><td>68元</td></tr></table>";
        let article = format!(
            "<h4>华北2（北京）</h4>{table}<h4>新加坡</h4>{}",
            table.replace("13元", "1元")
        );
        let page = json!({"docDetailData":{"storeData":{"data":{"title":"模型调用计费","content":article}}}});
        let mut result = aliyun_metadata(&format!("window.__ICE_PAGE_PROPS__={page};"));
        assert_eq!(result.len(), 1);
        let option = &result["vendor/model-new"]["pricing_options"][0];
        assert_eq!(option["pricing"]["input_per_million"], 13.0);
        assert_eq!(option["conditions"]["min_prompt_tokens"], 256001);
        let cache = json!({"docDetailData":{"storeData":{"data":{"content":"<h2 id=\"隐式缓存\">隐式缓存</h2><h3 id=\"如何计费-2\">计费</h3><ul><li>Vendor：vendor/model-new 为 <strong>10%</strong></li></ul>"}}}});
        aliyun_apply_cache(&format!("window.__ICE_PAGE_PROPS__={cache};"), &mut result);
        assert_eq!(
            result["vendor/model-new"]["pricing_options"][0]["pricing"]["cached_input_per_million"],
            1.3
        );
        assert_eq!(
            result["vendor/model-new"]["pricing_options"][0]["conditions"]["cache_mode"],
            "implicit"
        );
    }

    #[test]
    fn gemini_keeps_promotion_dates_and_service_tiers_separate() {
        let doc = "\n## Gemini 4 Argon\n*[`gemini-4-argon`](/docs/models/gemini-4-argon)*\n{% tab title=\"Standard\" %}\n{% table %}\n  * Feature\n  * Free Tier\n  * Paid Tier, per 1M tokens in USD\n  ---\n  * Input price\n  * Not available\n  * $2.00 through November 30, 2026.\n  $4.00 starting December 1, 2026.\n  ---\n  * Output price (including thinking tokens)\n  * Not available\n  * $10.00 through November 30, 2026.\n  $20.00 starting December 1, 2026.\n  ---\n  * Context caching price\n  * Not available\n  * $0.10 through November 30, 2026.\n  $0.20 starting December 1, 2026.\n{% /table %}{% /tab %}\n## Another section\n*[`gemini-unrelated`](/docs/models/gemini-unrelated)*\n";
        let html = format!(
            "<noscript><pre>{}</pre></noscript>",
            doc.replace('"', "&quot;")
        );
        let result = gemini_metadata(&html);
        assert!(!result.contains_key("gemini-unrelated"));
        let options = &result["models/gemini-4-argon"]["pricing_options"];
        assert_eq!(options.as_array().unwrap().len(), 2);
        assert_eq!(options[0]["pricing"]["input_per_million"], 2.0);
        assert_eq!(
            options[0]["conditions"]["valid_until"],
            "2026-12-01T00:00:00Z"
        );
        assert_eq!(options[1]["pricing"]["cached_input_per_million"], 0.2);
        assert_eq!(
            options[1]["conditions"]["valid_from"],
            "2026-12-01T00:00:00Z"
        );
    }

    #[test]
    fn aliyun_uses_explicit_id_region_currency_and_units() {
        let article = "<code>kimi/kimi-k3.1-pro</code><h2 id=\"pricing\">Pricing</h2><h4>China (Beijing)</h4><table><tr><th>Billing Item</th><th>Price (CNY)</th><th>Unit</th></tr><tr><td>Input</td><td>13</td><td>Per 1M tokens</td></tr><tr><td>Output</td><td>68</td><td>Per 1M tokens</td></tr><tr><td>Input (Cache Hit)</td><td>1.3</td><td>Per 1M tokens</td></tr></table>";
        let page = json!({"docDetailData":{"storeData":{"alias":"/model-studio/kimi-k3-1-pro-by-moonshot","data":{"title":"kimi/kimi-k3.1-pro","content":article}}}});
        let source = format!("window.__ICE_PAGE_PROPS__={page};window.more={{}};");
        let result = aliyun_metadata(&source);
        assert_eq!(result["kimi/kimi-k3.1-pro"]["pricing"]["currency"], "CNY");
        assert_eq!(
            result["kimi/kimi-k3.1-pro"]["pricing"]["cached_input_per_million"],
            1.3
        );
        assert!(aliyun_metadata(&source.replace("Price (CNY)", "Price (USD)")).is_empty());
        assert!(aliyun_metadata(&source.replace("China (Beijing)", "Singapore")).is_empty());
    }
}
