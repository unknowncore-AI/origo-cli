//! Yuan tariffs from DeepSeek's Chinese public pricing document.
use super::{html_text, table_rows, token_pricing, version};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

const SOURCE: &str = "https://api-docs.deepseek.com/zh-cn/quick_start/pricing/";

pub(super) fn apply_model_names(html: &str, prices: &mut Map<String, Value>) {
    let mut names = BTreeMap::<String, Option<String>>::new();
    for block in html.split("<pre").skip(1) {
        let Some((_, code)) = block.split_once('>') else {
            continue;
        };
        let Some((code, _)) = code.split_once("</pre>") else {
            continue;
        };
        let Ok(example) = serde_json::from_str::<Value>(&html_text(code)) else {
            continue;
        };
        let Some(models) = example["data"].as_array() else {
            continue;
        };
        for model in models {
            let Some((name, id)) = model["name"].as_str().zip(model["id"].as_str()) else {
                continue;
            };
            let (name, id) = (name.trim().to_ascii_lowercase(), id.to_ascii_lowercase());
            if name.is_empty() {
                continue;
            }
            names
                .entry(name)
                .and_modify(|previous| {
                    if previous.as_ref() != Some(&id) {
                        *previous = None;
                    }
                })
                .or_insert(Some(id));
        }
    }
    for (name, id) in names {
        if let Some(price) = id.and_then(|id| prices.get(&id)).cloned() {
            prices.entry(name).or_insert(price);
        }
    }
}

fn peak_windows(note: &str) -> Option<Vec<Value>> {
    let (_, tail) = note.split_once("北京时间周一至周五")?;
    let (_, times) = tail.split_once('）').or_else(|| Some(("", tail)))?;
    let times = times.split_once("为高峰时段")?.0.trim();
    let utc_minutes = |clock: &str| -> Option<u32> {
        let (hour, minute) = clock.trim().split_once(':')?;
        let (hour, minute) = (hour.parse::<u32>().ok()?, minute.parse::<u32>().ok()?);
        // These published daytime windows retain the same weekday in UTC.
        (hour >= 8 && hour < 24 && minute < 60).then(|| (hour - 8) * 60 + minute)
    };
    times
        .split('、')
        .map(|span| {
            let (start, end) = span.split_once('-')?;
            let (start, end) = (utc_minutes(start)?, utc_minutes(end)?);
            (start < end)
                .then(|| json!({"weekdays":[1,2,3,4,5],"start_minute":start,"end_minute":end}))
        })
        .collect()
}

pub(super) fn deepseek_chinese_metadata(html: &str) -> Map<String, Value> {
    let rows = table_rows(html);
    let Some(header) = rows
        .iter()
        .find(|row| row.first().is_some_and(|s| s == "模型"))
    else {
        return Map::new();
    };
    let Some(first_model) = header.iter().position(|s| s != "模型") else {
        return Map::new();
    };
    let paragraphs: Vec<_> = html
        .split("<p>")
        .skip(1)
        .filter_map(|s| s.split_once("</p>").map(|v| v.0))
        .collect();
    let notes: Vec<_> = paragraphs
        .iter()
        .map(|s| html_text(s))
        .filter(|s| s.contains("高峰时段") || s.contains("按 Flash 价格计费"))
        .collect();
    let schedule = notes.iter().find_map(|note| peak_windows(note));
    let holidays = notes.iter().any(|note| note.contains("不含中国法定节假日"));
    let rev = version(html.as_bytes());
    let mut result = Map::new();
    for (offset, id) in header[first_model..].iter().enumerate() {
        let column = first_model + offset;
        let mut tariffs: BTreeMap<&str, Map<String, Value>> = BTreeMap::new();
        for row in &rows {
            let Some(amount) = row
                .get(column)
                .and_then(|s| s.strip_suffix('元'))
                .and_then(|s| s.trim().parse::<f64>().ok())
                .filter(|n| n.is_finite() && *n >= 0.0)
            else {
                continue;
            };
            let labels = row[..first_model.min(row.len())].join(" ");
            if !labels.contains("百万tokens") {
                continue;
            }
            let field = if labels.contains("缓存命中") {
                "input_cache_read"
            } else if labels.contains("输入") {
                "prompt"
            } else if labels.contains("输出") {
                "completion"
            } else {
                continue;
            };
            let period = if labels.contains("空闲时段") {
                "off_peak"
            } else if labels.contains("高峰时段") {
                "peak"
            } else {
                continue;
            };
            tariffs
                .entry(period)
                .or_default()
                .insert(field.into(), json!(amount));
        }
        let mut options = Vec::new();
        for (period, rates) in tariffs {
            let Some(pricing) = token_pricing(&Value::Object(rates), "CNY", SOURCE, &rev, 1.0)
            else {
                continue;
            };
            let mut conditions = json!({"source_text":notes});
            if let Some(windows) = &schedule {
                conditions["period"] = json!(period);
                conditions["utc_peak_windows"] = json!(windows);
                if holidays {
                    conditions["excludes_public_holidays"] = json!("CN");
                }
            }
            options.push(json!({"label":if period == "peak" { "高峰时段" } else { "空闲时段" },"pricing":pricing,"conditions":conditions}));
        }
        if !options.is_empty() {
            result.insert(
                id.clone(),
                json!({"source":SOURCE,"version":rev,"pricing_options":options}),
            );
        }
    }
    // The official version row names the model behind each API alias. Keep
    // those identifiers usable when a gateway exposes the version directly.
    if let Some(versions) = rows
        .iter()
        .find(|row| row.first().is_some_and(|s| s == "模型版本"))
    {
        for (offset, id) in header[first_model..].iter().enumerate() {
            if let Some((version_id, value)) = versions
                .get(first_model + offset)
                .zip(result.get(id).cloned())
            {
                result.insert(version_id.to_ascii_lowercase(), value);
            }
        }
    }
    for paragraph in paragraphs {
        let text = html_text(paragraph);
        if !(text.contains("模型名请使用")
            && text.contains("旧模型名")
            && text.contains("价格计费"))
        {
            continue;
        }
        let ids: Vec<_> = paragraph
            .split("<code>")
            .skip(1)
            .filter_map(|s| s.split_once("</code>").map(|v| html_text(v.0)))
            .collect();
        if let Some(entry) = ids.first().and_then(|id| result.get(id)).cloned() {
            for alias in ids.iter().skip(1) {
                result.insert(alias.clone(), entry.clone());
            }
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_names_use_only_unambiguous_published_identifiers() {
        let price = json!({"pricing":{"source":SOURCE,"currency":"CNY","input_per_million":2,"cached_input_per_million":0.04,"output_per_million":8}});
        let mut prices = Map::from_iter([
            ("deepseek-flash".into(), price.clone()),
            ("deepseek-pro".into(), json!({"pricing":{"input_per_million":9}})),
        ]);
        let models = json!({"data":[
            {"id":"deepseek-flash","name":"DeepSeek-V4.1-Flash"},
            {"id":"deepseek-pro","name":"DeepSeek-Pro"},
            {"id":"deepseek-flash","name":"Ambiguous"},
            {"id":"deepseek-pro","name":"Ambiguous"},
            {"id":"unpriced","name":"Unpriced-Model"},
            {"id":"deepseek-pro","name":"deepseek-flash"}
        ]});
        apply_model_names(
            &format!("<pre class=\"language-json\"><code><span>{}</span></code></pre><pre>invalid</pre>", models.to_string().replace('"', "&quot;")),
            &mut prices,
        );
        assert_eq!(prices["deepseek-v4.1-flash"], price);
        assert_eq!(prices["deepseek-flash"], price);
        assert!(!prices.contains_key("ambiguous"));
        assert!(!prices.contains_key("unpriced-model"));
        assert!(!prices.contains_key("deepseek-v4.1-flash-unknown"));
    }

    #[test]
    fn chinese_tariff_keeps_yuan_schedule_and_only_declared_aliases() {
        let html = "<table><tr><td colspan=\"3\">模型</td><td>deepseek-new</td></tr><tr><td rowspan=\"6\">价格</td><td rowspan=\"2\">百万tokens输入（缓存命中）</td><td>空闲时段</td><td>0.02元</td></tr><tr><td>高峰时段</td><td>0.04元</td></tr><tr><td rowspan=\"2\">百万tokens输入（缓存未命中）</td><td>空闲时段</td><td>1元</td></tr><tr><td>高峰时段</td><td>2元</td></tr><tr><td rowspan=\"2\">百万tokens输出</td><td>空闲时段</td><td>4元</td></tr><tr><td>高峰时段</td><td>8元</td></tr></table><p>北京时间周一至周五（不含中国法定节假日）9:00 - 12:00、14:00 - 18:00 为高峰时段。</p><p>模型名请使用 <code>deepseek-new</code>。旧模型名 <code>deepseek-old</code>仍可调用，并按 Flash 价格计费。</p>";
        let result = deepseek_chinese_metadata(html);
        assert_eq!(result.len(), 2);
        assert_eq!(result["deepseek-old"], result["deepseek-new"]);
        let options = &result["deepseek-new"]["pricing_options"];
        assert_eq!(options[0]["pricing"]["currency"], "CNY");
        assert_eq!(options[0]["pricing"]["input_per_million"], 1.0);
        assert_eq!(options[1]["pricing"]["output_per_million"], 8.0);
        assert_eq!(options[1]["conditions"]["excludes_public_holidays"], "CN");
        assert_eq!(
            options[1]["conditions"]["utc_peak_windows"][0]["start_minute"],
            60
        );
        assert_eq!(
            options[1]["conditions"]["utc_peak_windows"][1]["end_minute"],
            600
        );
        assert!(!result.contains_key("deepseek-flash"));
    }
}
