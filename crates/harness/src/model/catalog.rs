//! Model-directory discovery uses transport credentials without saving a connection.
use super::{catalog_endpoint, failure, json_response_error, reject_error, ModelClient, Provider};
use crate::{HarnessError, Result};
use aros_protocol::ModelConfig;
use reqwest::Url;
use serde_json::Value;
use std::collections::HashSet;
use std::time::Duration;

pub(super) fn list_field(provider: Provider) -> &'static str {
    match provider {
        Provider::Gemini | Provider::Ollama | Provider::Cohere => "models",
        Provider::Bedrock => "modelSummaries",
        _ => "data",
    }
}

pub(super) fn validate(provider: Provider, raw: &Value) -> Result<()> {
    let valid = if raw.pointer("/output/models").is_some_and(Value::is_array) {
        true
    } else if matches!(provider, Provider::Gemini) {
        raw.is_object() && raw.get("models").is_none_or(Value::is_array)
    } else {
        raw.get(list_field(provider)).is_some_and(Value::is_array)
    };
    if !valid {
        return Err(failure::model(
            "invalid_response",
            "model catalog response has no native model-list shape",
            false,
        ));
    }
    Ok(())
}

impl ModelClient {
    /// Fetch the complete native directory. An entered key applies only to this
    /// call; no connection, Run or credential record is created or updated.
    pub async fn discover_catalog(
        &self,
        model: &ModelConfig,
        api_key: Option<&str>,
    ) -> Result<Value> {
        let mut transport = model.clone();
        if api_key.is_some() {
            if super::bedrock_iam::enabled(model) {
                return Err(HarnessError::Configuration(
                    "choose an API key or AWS IAM for model discovery".into(),
                ));
            }
            transport.credential_ref = None;
            transport.api_key_env = None;
            transport.provider_options.remove("token_command");
        }
        let provider = Self::check_transport_configuration(&transport)?;
        let url = catalog_endpoint(&transport, provider)?;
        tokio::time::timeout(
            Duration::from_millis(transport.request_timeout_ms.unwrap_or(120_000)),
            self.catalog_pages(&transport, provider, url, api_key),
        )
        .await
        .map_err(|_| failure::model("timeout", "model catalog discovery timed out", true))?
    }

    async fn catalog_pages(
        &self,
        model: &ModelConfig,
        provider: Provider,
        first_url: Url,
        api_key: Option<&str>,
    ) -> Result<Value> {
        let field = list_field(provider);
        let mut url = first_url.clone();
        let mut visited = HashSet::new();
        let mut combined: Option<Value> = None;
        let mut page_metadata = Vec::new();
        loop {
            if !visited.insert(url.clone()) {
                return Err(pagination_error("model catalog repeated its continuation"));
            }
            let (response, error_context) = self
                .send_http_with_key(model, provider, self.client.get(url.clone()), api_key)
                .await?;
            let raw: Value = response.json().await.map_err(json_response_error)?;
            reject_error(&raw, Some(&error_context))?;
            validate(provider, &raw)?;
            let next = continuation(provider, &url, &raw)?;
            let pointer = if raw.pointer("/output/models").is_some() {
                "/output/models".to_owned()
            } else {
                format!("/{field}")
            };
            let mut metadata = raw.as_object().cloned().unwrap();
            metadata.remove(field);
            if let Some(output) = metadata.get_mut("output").and_then(Value::as_object_mut) {
                output.remove("models");
            }
            page_metadata.push(Value::Object(metadata));
            if let Some(value) = &mut combined {
                if let Some(items) = raw.pointer(&pointer).and_then(Value::as_array) {
                    value
                        .pointer_mut(&pointer)
                        .and_then(Value::as_array_mut)
                        .ok_or_else(|| {
                            pagination_error("model catalog changed list shape between pages")
                        })?
                        .extend(items.clone());
                }
                // Preserve the first page's fields and the complete native
                // per-page metadata; only pagination describes the aggregate.
                for key in ["has_more", "hasMore", "last_id"] {
                    if let Some(current) = raw.get(key) {
                        value[key] = current.clone();
                    }
                }
            } else {
                let mut first = raw;
                if first.pointer(&pointer).is_none() {
                    first[field] = Value::Array(Vec::new());
                }
                combined = Some(first);
            }
            match next {
                Some(next) => {
                    if next.origin() != first_url.origin()
                        || !next.username().is_empty()
                        || next.password().is_some()
                    {
                        return Err(pagination_error(
                            "model catalog continuation must stay on its configured origin",
                        ));
                    }
                    url = next;
                }
                None => break,
            }
        }
        let mut result = combined.unwrap();
        clear_continuation(&mut result);
        if let Some(pagination) = result.get_mut("pagination") {
            clear_continuation(pagination);
        }
        if let Some(links) = result.get_mut("links").and_then(Value::as_object_mut) {
            links.remove("next");
        }
        if page_metadata.len() > 1 {
            result["aros_catalog_pages"] = Value::Array(page_metadata);
        }
        result["aros_catalog_complete"] = Value::Bool(true);
        result["aros_metadata"] = super::catalog_metadata::from_native(model, &first_url, &result);
        Ok(result)
    }

    pub async fn public_metadata(
        &self,
        model: &ModelConfig,
        model_ids: &[String],
    ) -> Result<Value> {
        Ok(super::catalog_metadata::official_reference(&self.client, model, model_ids).await)
    }
}

fn pagination_error(message: &str) -> HarnessError {
    failure::model("invalid_catalog_pagination", message, false)
}

fn clear_continuation(raw: &mut Value) {
    let Some(object) = raw.as_object_mut() else {
        return;
    };
    for key in [
        "nextPageToken",
        "next_page_token",
        "nextToken",
        "next",
        "next_cursor",
    ] {
        object.remove(key);
    }
    for key in ["has_more", "hasMore"] {
        if object.contains_key(key) {
            object.insert(key.into(), Value::Bool(false));
        }
    }
}

fn nonempty<'a>(raw: &'a Value, key: &str) -> Option<&'a str> {
    raw.get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
}

fn with_cursor(url: &Url, key: &str, value: &str) -> Url {
    let mut next = url.clone();
    let retained: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(name, _)| name != key)
        .map(|(name, value)| (name.into_owned(), value.into_owned()))
        .collect();
    next.set_query(None);
    next.query_pairs_mut()
        .extend_pairs(retained)
        .append_pair(key, value);
    next
}

fn continuation(provider: Provider, url: &Url, raw: &Value) -> Result<Option<Url>> {
    if let Some(output) = raw
        .get("output")
        .filter(|value| value.get("models").is_some())
    {
        let total = output.get("total").and_then(Value::as_u64);
        let page = output.get("page_no").and_then(Value::as_u64);
        let size = output.get("page_size").and_then(Value::as_u64);
        if let (Some(total), Some(page), Some(size)) = (total, page, size) {
            if page == 0 || size == 0 {
                return Err(pagination_error(
                    "model catalog page and page size must be positive",
                ));
            }
            if page.saturating_mul(size) < total {
                if output["models"].as_array().is_none_or(Vec::is_empty) {
                    return Err(pagination_error(
                        "model catalog returned an empty unfinished page",
                    ));
                }
                return Ok(Some(with_cursor(url, "page_no", &(page + 1).to_string())));
            }
        }
        return Ok(None);
    }
    let cursor = match provider {
        Provider::Gemini => nonempty(raw, "nextPageToken").map(|value| ("pageToken", value)),
        Provider::Cohere => nonempty(raw, "next_page_token").map(|value| ("page_token", value)),
        Provider::Bedrock => nonempty(raw, "nextToken").map(|value| ("nextToken", value)),
        Provider::Anthropic if raw.get("has_more").and_then(Value::as_bool) == Some(true) => {
            let backward = url.query_pairs().any(|(key, _)| key == "before_id");
            let (field, parameter) = if backward {
                ("first_id", "before_id")
            } else {
                ("last_id", "after_id")
            };
            Some((
                parameter,
                nonempty(raw, field).ok_or_else(|| {
                    pagination_error("model catalog has_more requires a continuation ID")
                })?,
            ))
        }
        _ => None,
    };
    if let Some((key, value)) = cursor {
        return Ok(Some(with_cursor(url, key, value)));
    }
    if let Some(next) = nonempty(raw, "next")
        .or_else(|| raw.get("links").and_then(|links| nonempty(links, "next")))
        .or_else(|| {
            raw.get("pagination")
                .and_then(|page| nonempty(page, "next"))
        })
    {
        // A provider-supplied URL is actionable. An opaque token without its
        // native parameter mapping cannot be turned into a guessed request.
        if !next.starts_with(['/', '?'])
            && !next.starts_with("http://")
            && !next.starts_with("https://")
        {
            return Err(pagination_error("model catalog continuation is not a URL"));
        }
        return url
            .join(next)
            .map(Some)
            .map_err(|_| pagination_error("model catalog continuation URL is invalid"));
    }
    let has_more = |value: &Value| {
        value.get("has_more").and_then(Value::as_bool) == Some(true)
            || value.get("hasMore").and_then(Value::as_bool) == Some(true)
            || [
                "nextPageToken",
                "next_page_token",
                "nextToken",
                "next_cursor",
            ]
            .iter()
            .any(|key| nonempty(value, key).is_some())
    };
    let more = has_more(raw) || raw.get("pagination").is_some_and(has_more);
    if more {
        return Err(pagination_error(
            "model catalog uses an unsupported continuation format",
        ));
    }
    Ok(None)
}
