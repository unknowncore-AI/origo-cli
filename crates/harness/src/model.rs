mod anthropic;
mod anthropic_stream;
mod bedrock;
mod bedrock_iam;
mod bedrock_stream;
pub(crate) mod capabilities;
mod catalog;
mod catalog_metadata;
mod chat_stream;
mod cloud;
mod cloud_credentials;
mod cohere;
mod failure;
mod embedding;
mod gemini;
pub(crate) mod input;
mod ollama;
mod observer;
mod openai;
mod processing;
pub(crate) mod reported_usage;
mod responses;
mod sse;
mod tool_schema;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use aros_protocol::{Message, ModelConfig, RunSpec, ToolResult, Usage};
use serde_json::{json, Value};

use crate::{HarnessError, Result};
pub(crate) use observer::DeltaObserver;
pub(crate) use failure::{rejected_image_input, retained_context_error};

#[derive(Debug)]
pub(crate) struct ModelReply {
    pub raw: Value,
    pub message: Message,
    pub usage: Usage,
    /// Common transport outcome; the untouched provider reason stays in raw.
    pub finish_reason: String,
}

#[derive(Clone, Copy)]
enum Provider {
    OpenAi,
    Anthropic,
    Gemini,
    Responses,
    Ollama,
    Cohere,
    Bedrock,
}

impl Provider {
    fn resolve(name: &str) -> Result<Self> {
        match name {
            "openai_compatible" | "openai-compatible" | "openai" | "azure_openai" => {
                Ok(Self::OpenAi)
            }
            "anthropic" => Ok(Self::Anthropic),
            "gemini" | "vertex_gemini" => Ok(Self::Gemini),
            "openai_responses" | "azure_responses" => Ok(Self::Responses),
            "ollama" => Ok(Self::Ollama),
            "cohere" => Ok(Self::Cohere),
            "bedrock_converse" => Ok(Self::Bedrock),
            _ => Err(HarnessError::Configuration(format!(
                "provider adapter {name:?} is not installed; available adapters: {}",
                supported_providers().join(", ")
            ))),
        }
    }
}

pub fn supported_providers() -> Vec<String> {
    vec![
        "openai_compatible".into(),
        "anthropic".into(),
        "gemini".into(),
        "openai_responses".into(),
        "ollama".into(),
        "azure_openai".into(),
        "azure_responses".into(),
        "vertex_gemini".into(),
        "cohere".into(),
        "bedrock_converse".into(),
    ]
}

/// Shared HTTP transport; provider modules only project requests and responses.
/// Run/Turn, retries, tool dispatch and durable state remain in the Harness.
pub(crate) struct ModelClient {
    client: reqwest::Client,
    deadline_client: reqwest::Client,
    credential_resolver: Option<CredentialResolver>,
    bedrock_iam: bedrock_iam::Signer,
    connection_policy: aros_mcp::ConnectionPolicy,
    process_preparer: aros_mcp::ProcessPreparer,
    helper_directory: PathBuf,
}

type CredentialResolver = Arc<dyn Fn(&str, &ModelConfig) -> Result<String> + Send + Sync>;

const MODEL_READ_IDLE_TIMEOUT: Duration = Duration::from_secs(600);

fn connection_error(error: aros_mcp::McpError) -> HarnessError {
    HarnessError::Configuration(error.to_string())
}

fn transport_error(error: &reqwest::Error) -> HarnessError {
    if aros_mcp::ConnectionPolicy::denied_destination(error) {
        HarnessError::Configuration("This network destination is not assigned to the research workspace".into())
    } else {
        failure::transport(error, false)
    }
}

impl ModelClient {
    #[cfg(test)]
    pub fn new() -> Result<Self> {
        Self::with_read_timeout(MODEL_READ_IDLE_TIMEOUT)
    }

    #[cfg(test)]
    fn with_read_timeout(read_timeout: Duration) -> Result<Self> {
        Self::with_connection_policy_and_timeout(
            aros_mcp::ConnectionPolicy::default(),
            aros_mcp::personal_process_preparer(),
            std::env::current_dir()?,
            read_timeout,
        )
    }

    pub fn with_connection_policy(
        policy: aros_mcp::ConnectionPolicy,
        prepare: aros_mcp::ProcessPreparer,
        directory: PathBuf,
    ) -> Result<Self> {
        Self::with_connection_policy_and_timeout(policy, prepare, directory, MODEL_READ_IDLE_TIMEOUT)
    }

    fn with_connection_policy_and_timeout(
        policy: aros_mcp::ConnectionPolicy,
        prepare: aros_mcp::ProcessPreparer,
        directory: PathBuf,
        read_timeout: Duration,
    ) -> Result<Self> {
        let builder = || {
            reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(30))
        };
        let client = policy.http_client(builder().read_timeout(read_timeout)).map_err(connection_error)?;
        let deadline_client = policy.http_client(builder()).map_err(connection_error)?;
        Ok(Self {
            client,
            deadline_client,
            credential_resolver: None,
            bedrock_iam: bedrock_iam::Signer::default(),
            connection_policy: policy,
            process_preparer: prepare,
            helper_directory: directory,
        })
    }

    pub fn with_credential_resolver(mut self, resolver: CredentialResolver) -> Self {
        self.credential_resolver = Some(resolver);
        self
    }

    pub fn request_body(spec: &RunSpec, messages: &[Message]) -> Result<Value> {
        capabilities::validate(&spec.model)?;
        let messages = input::project(&spec.model, messages);
        let messages = messages.as_ref();
        let tools = crate::tools::model_tools(spec);
        capabilities::assess(&spec.model, &spec.model, messages, &tools, None).check()?;
        // Frozen Runs can retain MCP declarations observed by older runtimes.
        // Diagnose those before sending a malformed function schema to a model;
        // do not rewrite their tools or change remote invocation admission.
        for tool in spec.tools.iter().filter(|tool| tool.name.starts_with("mcp_")) {
            aros_mcp::check_schema_references(&tool.input_schema).map_err(|error|
                HarnessError::InvalidRequest(format!("MCP tool {} inputSchema: {error}", tool.name)))?;
        }
        if spec.model.base_url.trim().is_empty() || spec.model.model.trim().is_empty() {
            return Err(HarnessError::Configuration(
                "model base_url and model are required".into(),
            ));
        }
        match Provider::resolve(&spec.model.provider)? {
            Provider::OpenAi => openai::request_body(spec, messages, &tools),
            Provider::Anthropic => anthropic::request_body(spec, messages, &tools),
            Provider::Gemini => gemini::request_body(spec, messages, &tools),
            Provider::Responses => responses::request_body(spec, messages, &tools),
            Provider::Ollama => ollama::request_body(spec, messages, &tools),
            Provider::Cohere => cohere::request_body(spec, messages, &tools),
            Provider::Bedrock => bedrock::request_body(spec, messages, &tools),
        }
    }

    pub fn check_configuration(model: &ModelConfig) -> Result<()> {
        capabilities::validate(model)?;
        crate::costs::validate(model.pricing.as_ref())?;
        for option in model.pricing_options.iter().flatten() {
            crate::costs::validate(Some(&option.pricing))?;
        }
        let provider = Self::check_transport_configuration(model)?;
        endpoint(model, provider, false)?;
        Ok(())
    }

    pub(crate) fn project_pending_tools(model: &ModelConfig, external_tools: &[String], body: &mut Value) -> Result<()> {
        let (tools_path, nested, schema_path) = match Provider::resolve(&model.provider)? {
            Provider::OpenAi | Provider::Cohere | Provider::Ollama => ("/tools", Some("function"), "/parameters"),
            Provider::Anthropic => ("/tools", None, "/input_schema"),
            Provider::Gemini => ("/tools/0/functionDeclarations", None, "/parametersJsonSchema"),
            Provider::Responses => ("/tools", None, "/parameters"),
            Provider::Bedrock => ("/toolConfig/tools", Some("toolSpec"), "/inputSchema/json"),
        };
        let Some(tools) = body.pointer_mut(tools_path).and_then(Value::as_array_mut) else { return Ok(()); };
        for tool in tools {
            let tool = match nested { Some(field) => tool.get_mut(field), None => Some(tool) };
            let Some(tool) = tool else { continue; };
            let Some(name) = tool.get("name").and_then(Value::as_str) else { continue; };
            let Some(description) = tool.get("description").and_then(Value::as_str) else { continue; };
            let Some(schema) = tool.pointer(schema_path) else { continue; };
            if let Some(projected) = crate::tools::project_model_tool(name, description, schema, external_tools) {
                tool["description"] = json!(projected.description);
                *tool.pointer_mut(schema_path).unwrap() = projected.input_schema;
            }
        }
        Ok(())
    }

    pub(crate) fn check_assigned_configuration(&self, model: &ModelConfig) -> Result<()> {
        Self::check_configuration(model)?;
        self.connection_policy
            .check_url(&reqwest::Url::parse(&model.base_url).map_err(|_| {
                HarnessError::Configuration("model base_url is invalid".into())
            })?)
            .map_err(connection_error)?;
        if let Some(name) = &model.api_key_env {
            if self.connection_policy.environment_credential(name).map_err(connection_error)?.trim().is_empty() {
                return Err(HarnessError::Configuration("The assigned environment credential is empty".into()));
            }
        }
        if bedrock_iam::enabled(model) {
            self.connection_policy.require_ambient_credentials().map_err(connection_error)?;
        }
        Ok(())
    }

    fn check_transport_configuration(model: &ModelConfig) -> Result<Provider> {
        let provider = Provider::resolve(&model.provider)?;
        let url = reqwest::Url::parse(&model.base_url)
            .map_err(|_| HarnessError::Configuration("model base_url is not a valid URL".into()))?;
        if !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err(HarnessError::Configuration(
                "base_url must be HTTP(S) without inline credentials".into(),
            ));
        }
        bedrock_iam::validate(model)?;
        if usize::from(model.credential_ref.is_some())
            + usize::from(model.api_key_env.is_some())
            + usize::from(model.provider_options.contains_key("token_command"))
            > 1
        {
            return Err(HarnessError::Configuration(
                "configure only one of credential_ref, api_key_env or token_command".into(),
            ));
        }
        if model
            .credential_ref
            .as_ref()
            .is_some_and(|reference| reference.trim().is_empty())
        {
            return Err(HarnessError::Configuration(
                "credential_ref must not be empty".into(),
            ));
        }
        if let Some(name) = &model.api_key_env {
            if name.is_empty() || name.contains(['=', '\0']) {
                return Err(HarnessError::Configuration(format!(
                    "credential environment variable {name:?} is invalid"
                )));
            }
        }
        if matches!(provider, Provider::Anthropic) {
            anthropic::headers(model)?;
        }
        cloud::validate(model)?;
        cloud_credentials::validate(model)?;
        api_key_header(model)?;
        Ok(provider)
    }

    /// Fetch one native directory page without a billable inference probe.
    /// Provider pagination and metadata are returned unchanged; listing a model
    /// does not establish this connection's inference or tool capabilities.
    #[cfg(test)]
    pub async fn catalog(&self, model: &ModelConfig) -> Result<Value> {
        let provider = Self::check_transport_configuration(model)?;
        let url = catalog_endpoint(model, provider)?;
        let (response, error_context) = self
            .send_http(model, provider, self.client.get(url))
            .await?;
        let raw = response.json().await.map_err(json_response_error)?;
        reject_error(&raw, Some(&error_context))?;
        catalog::validate(provider, &raw)?;
        Ok(raw)
    }

    #[cfg(test)]
    pub async fn complete(&self, model: &ModelConfig, body: &Value) -> Result<ModelReply> {
        self.complete_observed(model, body, Arc::new(|_| {})).await
    }

    #[cfg(test)]
    pub async fn complete_observed(
        &self, model: &ModelConfig, body: &Value, observer: impl Into<DeltaObserver>,
    ) -> Result<ModelReply> {
        self.complete_observed_shared(model, Arc::new(body.clone()), observer).await
    }

    #[cfg(test)]
    pub async fn complete_stream(
        &self, model: &ModelConfig, body: &Value, observer: impl Into<DeltaObserver>,
    ) -> Result<ModelReply> {
        self.complete_stream_shared(model, Arc::new(body.clone()), observer).await
    }

    /// One JSON request, observed before content parsing so terminal counters
    /// survive an invalid provider reply just as they do for streaming calls.
    pub async fn complete_observed_shared(
        &self,
        model: &ModelConfig,
        body: Arc<Value>,
        on_delta: impl Into<DeltaObserver>,
    ) -> Result<ModelReply> {
        let on_delta = on_delta.into();
        let provider = Provider::resolve(&model.provider)?;
        let (response, error_context) = self.send(model, body, false).await?;
        processing::complete_json(response, provider, model.provider.clone(), error_context, on_delta).await
    }

    /// Calls one physical model request. Callbacks carry native provider events;
    /// only the final assembled reply may be used to dispatch tools. Dropping
    /// this future cancels the HTTP body. Scheduling and persistence stay outside.
    pub async fn complete_stream_shared(
        &self,
        model: &ModelConfig,
        body: Arc<Value>,
        on_delta: impl Into<DeltaObserver>,
    ) -> Result<ModelReply> {
        let on_delta = on_delta.into();
        let provider = Provider::resolve(&model.provider)?;
        let (mut response, error_context) = self.send(model, body, true).await?;
        let media_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if matches!(provider, Provider::Bedrock) {
            if media_type == "application/vnd.amazon.eventstream" {
                return bedrock_stream::complete_stream(response, on_delta).await;
            }
            if media_type != "application/json" {
                return Err(failure::model(
                    "invalid_response",
                    "Bedrock ConverseStream requires AWS EventStream or JSON",
                    false,
                ));
            }
        }
        if matches!(provider, Provider::Ollama) {
            if matches!(
                media_type.as_str(),
                "application/x-ndjson" | "application/ndjson"
            ) {
                return ollama::complete_stream(response, on_delta).await;
            }
            if media_type == "text/event-stream" {
                return Err(failure::model(
                    "invalid_response",
                    "Ollama native chat requires NDJSON or JSON, not SSE",
                    false,
                ));
            }
        }
        let is_sse = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|value| {
                value
                    .split(';')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .eq_ignore_ascii_case("text/event-stream")
            });
        if !is_sse {
            // Compatible servers may legitimately return JSON to stream=true.
            // Parse this single response; never retry a second model call here.
            return processing::complete_json(response, provider, model.provider.clone(), error_context, on_delta).await;
        }
        let mut decoder = sse::Decoder::default();
        let mut chat = chat_stream::ChatStream::default();
        let mut anthropic = anthropic_stream::AnthropicStream::default();
        let mut gemini = gemini::Stream::default();
        let mut responses = responses::Stream::default();
        let mut cohere = cohere::Stream::default();
        'stream: while let Some(bytes) = response
            .chunk()
            .await
            .map_err(|error| failure::transport(&error, true))?
        {
            for event in decoder.push(&bytes)? {
                if matches!(provider, Provider::OpenAi) && event.data.trim() == "[DONE]" {
                    chat.done = true;
                    on_delta.finish_receiving();
                    on_delta.publish(
                        json!({"provider":model.provider,"event_type":"done","data":"[DONE]"}),
                    ).await?;
                    break 'stream;
                }
                let data: Value = serde_json::from_str(&event.data)
                    .map_err(|_| failure::interrupted("model SSE event is not valid JSON"))?;
                let error = if event.kind == "error" {
                    Some(&data)
                } else {
                    provider_error_body(&data)
                };
                if let Some(error) = error {
                    let error = error.clone();
                    on_delta.finish_receiving();
                    return processing::offload(move || {
                        Err(error_context.provider(None, &error, None))
                    }).await;
                }
                let kind = if event.kind.is_empty() {
                    data["type"]
                        .as_str()
                        .or_else(|| data["object"].as_str())
                        .unwrap_or("generate_content")
                } else {
                    &event.kind
                };
                let done = match provider {
                    Provider::OpenAi => chat.push(&data).map(|()| false),
                    Provider::Anthropic => anthropic.push(&data).map(|()| anthropic.done),
                    Provider::Gemini => gemini.push(&data).map(|()| false),
                    Provider::Cohere => cohere.push(&data),
                    Provider::Responses => responses.push(&data),
                    Provider::Ollama => unreachable!("Ollama streams use the NDJSON decoder"),
                    Provider::Bedrock => {
                        unreachable!("Bedrock streams use the AWS EventStream decoder")
                    }
                };
                if matches!(done, Ok(true)) {
                    on_delta.finish_receiving();
                }
                on_delta.publish(delta_envelope(provider, &model.provider, kind, &data, true)).await?;
                if done? {
                    break 'stream;
                }
            }
        }
        if matches!(provider, Provider::Gemini) && decoder.has_partial_event() {
            return Err(failure::interrupted(
                "Gemini stream ended within an SSE event",
            ));
        }
        if matches!(provider, Provider::Gemini) {
            on_delta.finish_receiving();
        }
        let name = model.provider.clone();
        processing::offload(move || match provider {
            Provider::OpenAi => chat.finish(&name),
            Provider::Anthropic => anthropic.finish(),
            Provider::Gemini => gemini.finish(),
            Provider::Responses => responses.finish(),
            Provider::Cohere => cohere.finish(),
            Provider::Ollama => unreachable!("Ollama streams use the NDJSON decoder"),
            Provider::Bedrock => unreachable!("Bedrock streams use the AWS EventStream decoder"),
        }.map_err(normalize_parse_error)).await
    }

    pub(crate) fn restore_reply(provider: &str, raw: Value) -> Result<ModelReply> {
        Self::parse_reply(Provider::resolve(provider)?, provider, raw)
    }

    fn parse_reply(provider: Provider, name: &str, raw: Value) -> Result<ModelReply> {
        reject_error(&raw, None)?;
        match provider {
            Provider::OpenAi => openai::parse_response(raw, name),
            Provider::Anthropic => anthropic::parse_response(raw),
            Provider::Gemini => gemini::parse_response(raw),
            Provider::Responses => responses::parse_response(raw),
            Provider::Ollama => ollama::parse_response(raw),
            Provider::Cohere => cohere::parse_response(raw),
            Provider::Bedrock => bedrock::parse_response(raw),
        }.map_err(normalize_parse_error)
    }

    async fn send(
        &self,
        model: &ModelConfig,
        body: Arc<Value>,
        stream: bool,
    ) -> Result<(reqwest::Response, failure::HttpErrorContext)> {
        Self::check_configuration(model)?;
        let provider = Provider::resolve(&model.provider)?;
        let endpoint = endpoint(model, provider, stream)?;
        let request = processing::request(self.client.clone(), endpoint, provider, body, stream).await?;
        self.send_http(model, provider, request).await
    }

    async fn send_http(
        &self,
        model: &ModelConfig,
        provider: Provider,
        request: reqwest::RequestBuilder,
    ) -> Result<(reqwest::Response, failure::HttpErrorContext)> {
        self.send_http_with_key(model, provider, request, None).await
    }

    async fn send_http_with_key(
        &self,
        model: &ModelConfig,
        provider: Provider,
        request: reqwest::RequestBuilder,
        api_key: Option<&str>,
    ) -> Result<(reqwest::Response, failure::HttpErrorContext)> {
        self.connection_policy.check_url(&reqwest::Url::parse(&model.base_url)
            .map_err(|_| HarnessError::Configuration("model base_url is invalid".into()))?).map_err(connection_error)?;
        if bedrock_iam::enabled(model) {
            self.connection_policy.require_ambient_credentials().map_err(connection_error)?;
        }
        let mut request = request;
        if let Some(timeout_ms) = model.request_timeout_ms {
            request = request.timeout(Duration::from_millis(timeout_ms));
        }
        if matches!(provider, Provider::Anthropic) {
            request = request.headers(anthropic::headers(model)?);
        }
        request = request.headers(cloud::headers(model)?);
        let secret = if let Some(value) = api_key {
            Some(value.to_owned())
        } else if model.provider_options.contains_key("token_command") {
            Some(cloud_credentials::fetch_with_process(model, &self.process_preparer, &self.helper_directory, &self.connection_policy).await?)
        } else if let Some(reference) = &model.credential_ref {
            let resolver = self.credential_resolver.as_ref().ok_or_else(|| {
                HarnessError::Configuration(
                    "credential_ref requires the host credential resolver".into(),
                )
            })?;
            Some(resolver(reference, model)?)
        } else if let Some(name) = &model.api_key_env {
            Some(self.connection_policy.environment_credential(name).map_err(connection_error)?)
        } else {
            None
        };
        if let Some(secret) = secret {
            if secret.trim().is_empty() {
                return Err(HarnessError::Configuration(
                    "resolved model credential is empty".into(),
                ));
            }
            let custom_header = api_key_header(model)?;
            let cloud_auth = cloud::auth(model)?;
            if custom_header.is_none()
                && (matches!(cloud_auth, Some(cloud::Auth::Bearer))
                    || (cloud_auth.is_none()
                        && matches!(provider, Provider::OpenAi | Provider::Responses | Provider::Ollama | Provider::Cohere)))
            {
                request = request.bearer_auth(secret);
            } else {
                let header = custom_header.unwrap_or_else(|| {
                    reqwest::header::HeaderName::from_static(
                        if matches!(cloud_auth, Some(cloud::Auth::ApiKey)) {
                            "api-key"
                        } else if matches!(provider, Provider::Gemini) {
                            "x-goog-api-key"
                        } else {
                            "x-api-key"
                        },
                    )
                });
                let mut value = reqwest::header::HeaderValue::from_str(&secret).map_err(|_| {
                    HarnessError::Configuration(
                        "resolved model credential is not a valid HTTP header value".into(),
                    )
                })?;
                value.set_sensitive(true);
                request = request.header(header, value);
            }
        }
        let mut request = request.build().map_err(|_| {
            HarnessError::Configuration("Model HTTP request could not be built".into())
        })?;
        self.connection_policy.check_url(request.url()).map_err(connection_error)?;
        let signed_identity = if bedrock_iam::enabled(model) {
            Some(self.bedrock_iam.sign(model, &mut request).await?)
        } else {
            None
        };
        let error_context = failure::HttpErrorContext::new(&request);
        let client = if model.request_timeout_ms.is_some() {
            &self.deadline_client
        } else {
            &self.client
        };
        let mut response = client
            .execute(request)
            .await
            .map_err(|error| transport_error(&error))?;
        let status = response.status();
        if !status.is_success() {
            if matches!(status.as_u16(), 401 | 403) {
                if let Some(identity) = signed_identity {
                    self.bedrock_iam.rejected(model, &identity).await?;
                }
            }
            let retry_after = failure::retry_after(response.headers());
            // Retain useful structured error fields, never the raw page or
            // request. Credentials are removed before the error is persisted.
            let mut bytes = Vec::new();
            while let Ok(Some(chunk)) = response.chunk().await {
                let remaining = (64 * 1024usize).saturating_sub(bytes.len());
                bytes.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
                if chunk.len() >= remaining {
                    break;
                }
            }
            return processing::offload(move || Err(error_context.http(status.as_u16(), &bytes, retry_after))).await;
        }
        Ok((response, error_context))
    }

    pub fn usage(provider: &str, raw: &Value) -> Usage {
        match Provider::resolve(provider) {
            Ok(Provider::OpenAi) => openai::usage(raw),
            Ok(Provider::Anthropic) => anthropic::usage(raw),
            Ok(Provider::Gemini) => gemini::usage(raw),
            Ok(Provider::Responses) => responses::usage(raw),
            Ok(Provider::Ollama) => ollama::usage(raw),
            Ok(Provider::Cohere) => cohere::usage(raw),
            Ok(Provider::Bedrock) => bedrock::usage(raw),
            Err(_) => Usage::default(),
        }
    }

    pub fn is_final_response(provider: &str, raw: &Value) -> bool {
        Self::finish_reason(provider, raw).as_deref() == Some("stop")
    }

    pub(crate) fn finish_reason(provider: &str, raw: &Value) -> Option<String> {
        match Provider::resolve(provider) {
            Ok(Provider::OpenAi) => Some(openai::finish_reason(raw)),
            Ok(Provider::Anthropic) => Some(anthropic::finish_reason(raw)),
            Ok(Provider::Gemini) => Some(gemini::finish_reason(raw)),
            Ok(Provider::Responses) => Some(responses::finish_reason(raw)),
            Ok(Provider::Ollama) => Some(ollama::finish_reason(raw)),
            Ok(Provider::Cohere) => Some(cohere::finish_reason(raw)),
            Ok(Provider::Bedrock) => Some(bedrock::finish_reason(raw)),
            Err(_) => None,
        }
    }
}

fn api_key_header(model: &ModelConfig) -> Result<Option<reqwest::header::HeaderName>> {
    model
        .provider_options
        .get("api_key_header")
        .map(|value| {
            let text = value.as_str().ok_or_else(|| {
                HarnessError::Configuration(
                    "provider_options.api_key_header must be a header name".into(),
                )
            })?;
            reqwest::header::HeaderName::from_bytes(text.as_bytes()).map_err(|_| {
                HarnessError::Configuration(
                    "provider_options.api_key_header is not a valid header name".into(),
                )
            })
        })
        .transpose()
}

fn endpoint(model: &ModelConfig, provider: Provider, stream: bool) -> Result<reqwest::Url> {
    let mut url = if matches!(provider, Provider::Bedrock) {
        bedrock::endpoint(model, stream)?
    } else if let Some(url) = cloud::endpoint(model, stream)? {
        url
    } else if matches!(provider, Provider::Gemini) {
        gemini::endpoint(model, stream)?
    } else {
        reqwest::Url::parse(&model.base_url)
            .map_err(|_| HarnessError::Configuration("model base_url is not a valid URL".into()))?
    };
    let path = url.path().trim_end_matches('/');
    let path = match provider {
        Provider::OpenAi if !path.ends_with("/chat/completions") => {
            format!("{path}/chat/completions")
        }
        Provider::Anthropic => anthropic::endpoint(path),
        Provider::Responses => responses::endpoint(path),
        Provider::Ollama => ollama::endpoint(path, "chat"),
        Provider::Cohere => cohere::endpoint(path),
        _ => path.to_owned(),
    };
    url.set_path(&path);
    query_options(model, &mut url)?;
    if matches!(provider, Provider::Gemini) && stream {
        let parameters: Vec<(String, String)> = url
            .query_pairs()
            .filter(|(key, _)| key != "alt")
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect();
        url.set_query(None);
        url.query_pairs_mut()
            .extend_pairs(parameters)
            .append_pair("alt", "sse");
    }
    Ok(url)
}

fn query_options(model: &ModelConfig, url: &mut reqwest::Url) -> Result<()> {
    if let Some(query) = model.provider_options.get("query") {
        let query = query.as_object().ok_or_else(|| {
            HarnessError::Configuration(
                "provider_options.query must be an object of non-secret string query parameters"
                    .into(),
            )
        })?;
        let mut parameters: Vec<(String, String)> = url
            .query_pairs()
            .filter(|(key, _)| !query.contains_key(key.as_ref()))
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect();
        for (key, value) in query {
            let value = value.as_str().ok_or_else(|| {
                HarnessError::Configuration("provider_options.query values must be strings".into())
            })?;
            parameters.push((key.clone(), value.into()));
        }
        url.set_query(None);
        if !parameters.is_empty() {
            url.query_pairs_mut().extend_pairs(parameters);
        }
    }
    Ok(())
}

fn catalog_endpoint(model: &ModelConfig, provider: Provider) -> Result<reqwest::Url> {
    if !model.provider_options.contains_key("catalog_url") {
        if let Some(mut url) = cloud::catalog_endpoint(model)? {
            query_options(model, &mut url)?;
            return Ok(url);
        }
    }
    let mut url = reqwest::Url::parse(&model.base_url)
        .map_err(|_| HarnessError::Configuration("model base_url is not a valid URL".into()))?;
    if let Some(value) = model.provider_options.get("catalog_url") {
        let target = value
            .as_str()
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| {
                HarnessError::Configuration(
                    "provider_options.catalog_url must be a URL or relative URL".into(),
                )
            })?;
        url = url.join(target).map_err(|_| {
            HarnessError::Configuration("provider_options.catalog_url is not a valid URL".into())
        })?;
        if !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err(HarnessError::Configuration(
                "catalog_url must be HTTP(S) without inline credentials".into(),
            ));
        }
    } else {
        let path = url.path().trim_end_matches('/');
        let prefix = match provider {
            Provider::OpenAi => path
                .strip_suffix("/chat/completions")
                .unwrap_or(path)
                .to_owned(),
            Provider::Responses => path.strip_suffix("/responses").unwrap_or(path).to_owned(),
            Provider::Anthropic if path.ends_with("/models") => path.to_owned(),
            Provider::Anthropic => anthropic::endpoint(path)
                .trim_end_matches("/messages")
                .to_owned(),
            Provider::Gemini
                if path.ends_with(":generateContent")
                    || path.ends_with(":streamGenerateContent") =>
            {
                path.rsplit_once("/models/")
                    .map(|(prefix, _)| prefix)
                    .ok_or_else(|| {
                        HarnessError::Configuration(
                            "Gemini action URL must contain /models/<name>".into(),
                        )
                    })?
                    .to_owned()
            }
            Provider::Gemini if path.is_empty() => "/v1beta".into(),
            Provider::Gemini => path.to_owned(),
            Provider::Ollama => ollama::endpoint(path, "tags"),
            Provider::Cohere => cohere::catalog(path),
            Provider::Bedrock => return Err(HarnessError::Configuration(
                "Bedrock catalog_url must explicitly name its control-plane /foundation-models endpoint; the Runtime endpoint serves inference".into(),
            )),
        };
        let root_path = prefix.strip_suffix("/models").unwrap_or(&prefix);
        for profile in crate::model_provider_profiles()?.profiles {
            if profile.catalog_support != "unavailable" {
                continue;
            }
            let Some(base) = profile
                .base_url
                .as_deref()
                .and_then(|base| reqwest::Url::parse(base).ok())
            else {
                continue;
            };
            if base.origin() == url.origin() && base.path().trim_end_matches('/') == root_path {
                return Err(failure::model(
                    "catalog_unavailable",
                    format!("{} does not provide a model directory. Enter a supported model ID directly.", profile.label),
                    false,
                ));
            }
        }
        url.set_path(
            &if matches!(provider, Provider::Ollama) || prefix.ends_with("/models") {
                prefix
            } else {
                format!("{prefix}/models")
            },
        );
    }
    query_options(model, &mut url)?;
    if matches!(provider, Provider::Gemini) {
        let parameters: Vec<(String, String)> = url
            .query_pairs()
            .filter(|(key, _)| key != "alt")
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect();
        url.set_query(None);
        if !parameters.is_empty() {
            url.query_pairs_mut().extend_pairs(parameters);
        }
    }
    Ok(url)
}

pub(crate) fn tool_result_extensions(
    provider: &str,
    result: &ToolResult,
) -> BTreeMap<String, Value> {
    match Provider::resolve(provider) {
        Ok(Provider::Anthropic | Provider::Gemini | Provider::Bedrock) => {
            [("is_error".into(), json!(result.is_error))].into()
        }
        _ => BTreeMap::new(),
    }
}

fn provider_error_body(raw: &Value) -> Option<&Value> {
    if raw.get("error").is_some_and(|error| !error.is_null()) || raw["type"] == "error" {
        return Some(raw);
    }
    if raw["type"] == "response.failed"
        || raw
            .pointer("/response/error")
            .is_some_and(|error| !error.is_null())
    {
        return Some(&raw["response"]);
    }
    None
}

fn reject_error(raw: &Value, context: Option<&failure::HttpErrorContext>) -> Result<()> {
    match provider_error_body(raw) {
        Some(body) => Err(match context {
            Some(context) => context.provider(None, body, None),
            None => failure::provider(None, body, None, None),
        }),
        None => Ok(()),
    }
}

fn normalize_parse_error(error: HarnessError) -> HarnessError {
    match error {
        HarnessError::Provider(message) => failure::model("invalid_response", message, false),
        other => other,
    }
}

fn json_response_error(error: reqwest::Error) -> HarnessError {
    if error.is_timeout() || error.is_body() || error.is_connect() {
        failure::transport(&error, false)
    } else {
        failure::model(
            "invalid_response",
            "model response was not valid JSON",
            false,
        )
    }
}

fn delta_envelope(
    provider: Provider,
    name: &str,
    kind: &str,
    data: &Value,
    streaming: bool,
) -> Value {
    let text = match provider {
        Provider::Cohere if streaming && data["type"]=="content-delta" => data.pointer("/delta/message/content/text").and_then(Value::as_str).map(str::to_owned),
        Provider::Cohere if !streaming => data.pointer("/message/content").and_then(Value::as_array).map(|parts|parts.iter().filter(|p|p["type"]=="text").filter_map(|p|p["text"].as_str()).collect::<String>()),
        Provider::Bedrock if streaming => data
            .pointer("/delta/text")
            .and_then(Value::as_str)
            .map(str::to_owned),
        Provider::Bedrock => data
            .pointer("/output/message/content")
            .and_then(Value::as_array)
            .map(|content| {
                content
                    .iter()
                    .filter_map(|b| b["text"].as_str())
                    .collect::<String>()
            }),
        Provider::Ollama => data
            .pointer("/message/content")
            .and_then(Value::as_str)
            .map(str::to_owned),
        Provider::Responses if streaming && data["type"] == "response.output_text.delta" => {
            data["delta"].as_str().map(str::to_owned)
        }
        Provider::Responses if !streaming => data["output"].as_array().map(|output| {
            output
                .iter()
                .filter(|item| item["type"] == "message")
                .filter_map(|item| item["content"].as_array())
                .flatten()
                .filter(|part| part["type"] == "output_text")
                .filter_map(|part| part["text"].as_str())
                .collect::<String>()
        }),
        Provider::OpenAi => data
            .pointer(if streaming {
                "/choices/0/delta/content"
            } else {
                "/choices/0/message/content"
            })
            .and_then(Value::as_str)
            .map(str::to_owned),
        Provider::Anthropic
            if streaming
                && data.pointer("/delta/type").and_then(Value::as_str) == Some("text_delta") =>
        {
            data.pointer("/delta/text")
                .and_then(Value::as_str)
                .map(str::to_owned)
        }
        Provider::Anthropic if !streaming => data["content"].as_array().map(|blocks| {
            blocks
                .iter()
                .filter(|b| b["type"] == "text")
                .filter_map(|b| b["text"].as_str())
                .collect::<String>()
        }),
        Provider::Gemini => data
            .pointer("/candidates/0/content/parts")
            .and_then(Value::as_array)
            .map(|parts| {
                parts
                    .iter()
                    .filter(|part| part["thought"] != true)
                    .filter_map(|part| part["text"].as_str())
                    .collect::<String>()
            }),
        _ => None,
    };
    let mut envelope = json!({"provider":name,"event_type":kind,"data":data});
    if let Some(text) = text.filter(|text| !text.is_empty()) {
        envelope["text_delta"] = json!(text);
    }
    envelope
}
