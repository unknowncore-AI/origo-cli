//! IAM credentials and HTTP SigV4 for the existing Bedrock transport. SDK
//! providers own environment/profile/role resolution; no model call runs here.
use crate::{HarnessError, Result};
use aros_protocol::ModelConfig;
use aws_credential_types::{
    provider::{ProvideCredentials, SharedCredentialsProvider},
    Credentials,
};
use aws_sigv4::{
    http_request::{sign, PayloadChecksumKind, SignableBody, SignableRequest, SigningSettings},
    sign::v4,
};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime},
};

fn invalid(message: &str) -> HarnessError {
    HarnessError::Configuration(message.into())
}
fn option<'a>(model: &'a ModelConfig, name: &str) -> Result<Option<&'a str>> {
    model.provider_options.get(name).map(|value|value.as_str().filter(|s|!s.trim().is_empty()&&!s.chars().any(char::is_control)).ok_or_else(||invalid("IAM region/profile options must be nonempty strings without control characters"))).transpose()
}
fn region(value: &str) -> Result<()> {
    if value.is_empty()
        || value.len() > 64
        || !value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return Err(invalid("AWS signing region must be a region identifier"));
    }
    Ok(())
}
fn timeout(model: &ModelConfig) -> Result<Duration> {
    let ms = model
        .provider_options
        .get("aws_credentials_timeout_ms")
        .map(|value| {
            value
                .as_u64()
                .filter(|ms| (1..=60000).contains(ms))
                .ok_or_else(|| invalid("aws_credentials_timeout_ms must be 1..60000"))
        })
        .transpose()?
        .unwrap_or(10000);
    Ok(Duration::from_millis(ms))
}
pub(super) fn enabled(model: &ModelConfig) -> bool {
    model.provider == "bedrock_converse"
        && model
            .provider_options
            .get("auth")
            .and_then(serde_json::Value::as_str)
            == Some("iam")
}
pub(super) fn validate(model: &ModelConfig) -> Result<()> {
    if !enabled(model) {
        return Ok(());
    }
    if model.api_key_env.is_some()
        || model.credential_ref.is_some()
        || ["token_command", "api_key_header"]
            .iter()
            .any(|key| model.provider_options.contains_key(*key))
    {
        return Err(invalid("Bedrock auth=iam uses the AWS credential chain; remove api_key_env, credential_ref, token_command and api_key_header"));
    }
    if let Some(value) = option(model, "region")? {
        region(value)?;
    }
    option(model, "aws_profile")?;
    timeout(model)?;
    Ok(())
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Key {
    region: Option<String>,
    profile: Option<String>,
}
impl Key {
    fn for_model(model: &ModelConfig) -> Result<Self> {
        Ok(Self {
            region: option(model, "region")?.map(str::to_owned),
            profile: option(model, "aws_profile")?.map(str::to_owned),
        })
    }
}
struct Session {
    region: String,
    provider: SharedCredentialsProvider,
    cached: Option<(Credentials, Instant)>,
}
#[derive(Default)]
pub(super) struct Signer {
    sessions: Mutex<BTreeMap<Key, Arc<tokio::sync::Mutex<Option<Session>>>>>,
}
impl Signer {
    pub async fn sign(
        &self,
        model: &ModelConfig,
        request: &mut reqwest::Request,
    ) -> Result<String> {
        let key = Key::for_model(model)?;
        let session = self
            .sessions
            .lock()
            .map_err(|_| invalid("AWS credential cache lock unavailable"))?
            .entry(key.clone())
            .or_default()
            .clone();
        let (credentials, region) = tokio::time::timeout(timeout(model)?, async {
            let mut state = session.lock().await;
            if state.is_none() {
                let mut loader = aws_config::defaults(aws_config::BehaviorVersion::latest());
                if let Some(region) = &key.region {
                    loader = loader.region(aws_config::Region::new(region.clone()));
                }
                if let Some(profile) = &key.profile {
                    loader = loader.profile_name(profile);
                }
                let config = loader.load().await;
                let signing_region = config.region().ok_or_else(|| invalid(
                    "AWS signing region is unavailable; configure provider_options.region or the SDK region chain"
                ))?.as_ref().to_owned();
                region(&signing_region)?;
                let provider = config.credentials_provider().ok_or_else(||
                    invalid("AWS default credential provider is unavailable"))?;
                *state = Some(Session { region: signing_region, provider, cached: None });
            }
            let session = state.as_mut().unwrap();
            // Refresh temporary identities before expiry and periodically
            // revisit nonexpiring credentials. The per-profile load lock
            // never spans model HTTP work.
            let reusable = session.cached.as_ref().is_some_and(|(credentials, loaded)| {
                loaded.elapsed() < Duration::from_secs(900)
                    && credentials.expiry().is_none_or(|expiry| {
                        expiry.duration_since(SystemTime::now())
                            .is_ok_and(|left| left > Duration::from_secs(60))
                    })
            });
            if !reusable {
                let credentials = session.provider.provide_credentials().await.map_err(|_| invalid(
                    "AWS IAM credentials could not be resolved; configure this Host's environment, shared profile or workload role"
                ))?;
                if credentials.expiry().is_some_and(|expiry| expiry <= SystemTime::now()) {
                    return Err(invalid(
                        "AWS credential provider returned an expired identity; refresh the selected profile or workload role"
                    ));
                }
                session.cached = Some((credentials, Instant::now()));
            }
            Ok((session.cached.as_ref().unwrap().0.clone(), session.region.clone()))
        }).await.map_err(|_| invalid(
            "AWS credential resolution timed out; check the selected profile, role endpoint or credential process"
        ))??;
        let identity = credentials.access_key_id().to_owned();
        sign_request(request, credentials, &region, SystemTime::now())?;
        Ok(identity)
    }
    /// A later physical attempt must observe a repaired profile/role. Rebuild
    /// the SDK profile reader after explicit rejection; never retry inference
    /// inside authentication or evict a newer identity for an old response.
    pub async fn rejected(&self, model: &ModelConfig, identity: &str) -> Result<()> {
        let session = self
            .sessions
            .lock()
            .map_err(|_| invalid("AWS credential cache lock unavailable"))?
            .get(&Key::for_model(model)?)
            .cloned();
        if let Some(session) = session {
            let mut state = session.lock().await;
            if state
                .as_ref()
                .and_then(|s| s.cached.as_ref())
                .is_some_and(|(credentials, _)| credentials.access_key_id() == identity)
            {
                *state = None;
            }
        }
        Ok(())
    }
}
fn sign_request(
    request: &mut reqwest::Request,
    credentials: Credentials,
    region: &str,
    time: SystemTime,
) -> Result<()> {
    let identity = credentials.into();
    let mut settings = SigningSettings::default();
    settings.payload_checksum_kind = PayloadChecksumKind::XAmzSha256;
    let parameters = v4::SigningParams::builder()
        .identity(&identity)
        .region(region)
        .name("bedrock")
        .time(time)
        .settings(settings)
        .build()
        .map_err(|_| invalid("Could not construct Bedrock IAM signing parameters"))?
        .into();
    let body = match request.body() {
        Some(body) => body
            .as_bytes()
            .ok_or_else(|| invalid("Bedrock SigV4 requires a buffered request body"))?,
        None => &[],
    };
    let headers = request
        .headers()
        .iter()
        .map(|(name, value)| {
            value
                .to_str()
                .map(|value| (name.as_str(), value))
                .map_err(|_| invalid("Bedrock signing headers must be valid text"))
        })
        .collect::<Result<Vec<_>>>()?;
    let signable = SignableRequest::new(
        request.method().as_str(),
        request.url().as_str(),
        headers.into_iter(),
        SignableBody::Bytes(body),
    )
    .map_err(|_| invalid("Could not construct the Bedrock canonical request"))?;
    let (instructions, _) = sign(signable, &parameters)
        .map_err(|_| invalid("Bedrock IAM request signing failed"))?
        .into_parts();
    for (name, value) in instructions.headers() {
        let name = reqwest::header::HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| invalid("AWS signing returned an invalid header name"))?;
        let mut value = reqwest::header::HeaderValue::from_str(value)
            .map_err(|_| invalid("AWS signing returned an invalid header value"))?;
        value.set_sensitive(true);
        request.headers_mut().insert(name, value);
    }
    Ok(())
}
