//! Embeddings share the model HTTP client and classified failure surface.
use super::{connection_error, failure, transport_error, ModelClient};
use crate::{HarnessError, Result};
use aros_protocol::ErrorInfo;
use serde_json::Value;
use std::time::Duration;

impl ModelClient {
    pub(crate) async fn embedding(
        &self,
        endpoint: reqwest::Url,
        body: &Value,
        credential: Option<String>,
    ) -> Result<(Value, Option<ErrorInfo>)> {
        self.connection_policy.check_url(&endpoint).map_err(connection_error)?;
        let mut request = self
            .client
            .post(endpoint)
            .timeout(Duration::from_secs(30))
            .json(body);
        if let Some(key) = credential {
            request = request.bearer_auth(key);
        }
        let request = request
            .build()
            .map_err(|_| HarnessError::InvalidRequest("invalid embedding request".into()))?;
        let context = failure::HttpErrorContext::new(&request);
        let mut response = self
            .client
            .execute(request)
            .await
            .map_err(|e| transport_error(&e))?;
        let status = response.status();
        let retry_after = failure::retry_after(response.headers());
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| failure::transport(&e, false))?
        {
            if bytes.len() + chunk.len() > 32 * 1024 * 1024 {
                return Err(failure::model(
                    "response_size",
                    "embedding response exceeds 32 MiB",
                    false,
                ));
            }
            bytes.extend_from_slice(&chunk);
        }
        let raw = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        let error = if !status.is_success() {
            Some(
                context
                    .http(status.as_u16(), &bytes, retry_after)
                    .info(),
            )
        } else if raw.is_null() {
            Some(
                failure::model(
                    "response_shape",
                    "embedding service returned invalid JSON",
                    false,
                )
                .info(),
            )
        } else {
            None
        };
        Ok((raw, error))
    }
}
