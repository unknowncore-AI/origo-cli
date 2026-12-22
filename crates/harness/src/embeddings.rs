//! Input-only model calls use the same scheduler, physical attempts and budgets.
mod persistence;
pub(crate) mod schema;
#[cfg(test)]
mod tests;
#[cfg(all(test, unix))]
mod pg_content_tests;

use crate::{Harness, HarnessError, Inner, Result};
use aros_protocol::{DomainKind, EmbeddingRequest, EmbeddingResponse, ErrorInfo, Usage};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    sync::{atomic::Ordering, Arc, Mutex, Weak},
};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

#[derive(Default)]
pub(crate) struct OperationLocks(Mutex<HashMap<String, Weak<AsyncMutex<()>>>>);
impl OperationLocks {
    fn get(&self, key: &str) -> Result<Arc<AsyncMutex<()>>> {
        let mut values = self.0.lock().map_err(|_| HarnessError::LockPoisoned)?;
        values.retain(|_, value| value.strong_count() > 0);
        if let Some(value) = values.get(key).and_then(Weak::upgrade) {
            return Ok(value);
        }
        let value = Arc::new(AsyncMutex::new(()));
        values.insert(key.into(), Arc::downgrade(&value));
        Ok(value)
    }
    pub(crate) fn active(&self) -> Result<bool> {
        Ok(self
            .0
            .lock()
            .map_err(|_| HarnessError::LockPoisoned)?
            .values()
            .any(|v| v.strong_count() > 0))
    }
}
struct Guard {
    inner: Arc<Inner>,
    lock: Option<OwnedMutexGuard<()>>,
}
impl Drop for Guard {
    fn drop(&mut self) {
        self.lock.take();
        self.inner.driver_finished.notify_waiters();
    }
}

pub(crate) fn usage(raw: &Value) -> Usage {
    let usage = &raw["usage"];
    let input = usage["prompt_tokens"]
        .as_u64()
        .or_else(|| usage["input_tokens"].as_u64())
        .or_else(|| usage["total_tokens"].as_u64());
    Usage {
        input_tokens: input,
        output_tokens: Some(0),
        total_tokens: usage["total_tokens"].as_u64().or(input),
    }
}

fn failure(code: &str, message: &str, retryable: bool) -> ErrorInfo {
    ErrorInfo {
        code: code.into(),
        message: message.into(),
        retryable,
        details: Default::default(),
    }
}

fn vectors(
    raw: &Value,
    request: &EmbeddingRequest,
) -> std::result::Result<Vec<Vec<f64>>, ErrorInfo> {
    let invalid = || {
        failure(
            "response_shape",
            "embedding vectors do not match the requested inputs and dimensions",
            false,
        )
    };
    let data = raw["data"]
        .as_array()
        .filter(|data| data.len() == request.input.len())
        .ok_or_else(invalid)?;
    let mut vectors = vec![None; data.len()];
    let mut dimensions = request.configuration.dimensions.map(|v| v as usize);
    for item in data {
        let index = item["index"]
            .as_u64()
            .and_then(|i| usize::try_from(i).ok())
            .filter(|i| *i < vectors.len() && vectors[*i].is_none())
            .ok_or_else(invalid)?;
        let values = item["embedding"]
            .as_array()
            .filter(|v| !v.is_empty())
            .ok_or_else(invalid)?;
        if dimensions.is_some_and(|d| d != values.len()) {
            return Err(invalid());
        }
        dimensions = Some(values.len());
        let values = values
            .iter()
            .map(|v| v.as_f64().filter(|v| v.is_finite()).ok_or_else(invalid))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        vectors[index] = Some(values);
    }
    vectors.into_iter().map(|v| v.ok_or_else(invalid)).collect()
}

fn validate(request: &EmbeddingRequest) -> Result<reqwest::Url> {
    for (value, name) in [
        (&request.command_id, "command_id"),
        (&request.operation_id, "operation_id"),
        (&request.budget_group_id, "budget_group_id"),
    ] {
        crate::validate_id(value, name)?;
    }
    let config = &request.configuration;
    if request.scope.user_id.is_empty()
        || request.scope.workspace_id.is_empty()
        || !matches!(request.purpose.as_str(), "index" | "query")
        || request.input.is_empty()
        || request.input.len() > 32
        || config.provider != "openai_compatible"
        || config.model.trim().is_empty()
        || config.dimensions == Some(0)
        || config.max_input_characters == Some(0)
    {
        return Err(HarnessError::InvalidRequest(
            "embedding requires a scope, index/query purpose, remote model and 1..32 inputs".into(),
        ));
    }
    if config.max_input_characters.is_some_and(|limit| {
        request
            .input
            .iter()
            .any(|text| text.chars().count() as u64 > limit)
    }) {
        return Err(HarnessError::InvalidRequest(
            "embedding input exceeds the configured fragment size".into(),
        ));
    }
    if config
        .credential_ref
        .as_ref()
        .is_some_and(|v| !v.starts_with("secret:"))
    {
        return Err(HarnessError::Configuration(
            "embedding requires a saved service credential reference".into(),
        ));
    }
    crate::costs::validate(config.pricing.as_ref())?;
    let mut url = reqwest::Url::parse(config.base_url.as_deref().unwrap_or(""))
        .map_err(|_| HarnessError::InvalidRequest("embedding base_url must be HTTP(S)".into()))?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(HarnessError::InvalidRequest(
            "embedding base_url must be HTTP(S) without embedded credentials, query or fragment"
                .into(),
        ));
    }
    if !url.path().trim_end_matches('/').ends_with("/embeddings") {
        url.set_path(&format!("{}/embeddings", url.path().trim_end_matches('/')));
    }
    Ok(url)
}

impl Harness {
    /// The task owns the call after admission, even if its HTTP waiter disconnects.
    pub async fn embeddings(&self, request: EmbeddingRequest) -> Result<EmbeddingResponse> {
        let endpoint = validate(&request)?;
        let harness = self.clone();
        tokio::spawn(async move { harness.execute_embedding(request, endpoint).await })
            .await
            .map_err(|e| HarnessError::Io(std::io::Error::other(e)))?
    }

    async fn execute_embedding(
        &self,
        request: EmbeddingRequest,
        endpoint: reqwest::Url,
    ) -> Result<EmbeddingResponse> {
        let key = format!(
            "embedding:{:x}",
            Sha256::digest(serde_json::to_vec(&json!([
                request.scope,
                request.command_id
            ]))?)
        );
        let lock = self
            .inner
            .embedding_operations
            .get(&key)?
            .lock_owned()
            .await;
        let _guard = Guard {
            inner: self.inner.clone(),
            lock: Some(lock),
        };
        let request = Arc::new(request);
        let saved_request = request.clone();
        let operation = key.clone();
        if let Some(response) = self
            .blocking(move |h| persistence::prepare(h, &operation, &saved_request))
            .await?
        {
            return Ok(response);
        }
        let credential = request
            .configuration
            .credential_ref
            .as_deref()
            .map(|reference| self.inner.connections.resolve(reference))
            .transpose()?;
        let permit = {
            let admission = self.acquire_model(
                crate::budgets::BudgetOwner::Group(request.budget_group_id.clone()),
                || self.inner.scheduler.acquire_for_scope(&request.scope, DomainKind::ResearchTask, None),
            );
            tokio::pin!(admission);
            loop {
                let notified = self.inner.driver_finished.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self.inner.shutting_down.load(Ordering::Acquire) {
                    return Ok(persistence::waiting(
                        &request,
                        failure(
                            "host_shutdown",
                            "embedding admission waits for the host to resume",
                            true,
                        ),
                    ));
                }
                tokio::select! {
                    result = &mut admission => break result?,
                    _ = notified => continue,
                }
            }
        };
        let operation = key.clone();
        let saved_request = request.clone();
        let admitted = self
            .blocking(move |h| persistence::admit(h, &operation, &saved_request))
            .await?;
        let attempt = match admitted {
            Ok(id) => id,
            Err(response) => return Ok(response),
        };
        let body = persistence::body(&request);
        let outcome = self.inner.model.embedding(endpoint, &body, credential).await;
        let _settling = self.inner.settlements.begin(
            crate::budgets::BudgetOwner::Group(request.budget_group_id.clone()),
        );
        drop(permit);
        let (raw, error) = match outcome {
            Ok((raw, error)) => {
                let error = error.or_else(|| vectors(&raw, &request).err());
                (Some(raw), error)
            }
            Err(error) => (None, Some(error.info())),
        };
        self.persist_received(&key, (request, attempt, raw, error), |h, key, (request, attempt, raw, error)| {
            persistence::finish(h, key, request, attempt, raw.as_ref(), error.as_ref())
        }).await
    }
}

pub(crate) fn recover(harness: &Harness) -> Result<()> {
    persistence::recover(harness)
}
