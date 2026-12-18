//! Cloud endpoint/auth selection over the existing Chat, Responses and Gemini
//! wire protocols. No model loop, tool ledger or usage aggregation lives here.
use crate::{HarnessError, Result};
use aros_protocol::ModelConfig;
use reqwest::{
    header::{HeaderMap, HeaderValue},
    Url,
};

#[derive(Clone, Copy)]
pub(super) enum Auth {
    ApiKey,
    Bearer,
    Iam,
}

fn invalid(message: impl Into<String>) -> HarnessError {
    HarnessError::Configuration(message.into())
}

fn option<'a>(model: &'a ModelConfig, name: &str) -> Result<Option<&'a str>> {
    model
        .provider_options
        .get(name)
        .map(|v| {
            v.as_str().filter(|s| !s.trim().is_empty()).ok_or_else(|| {
                invalid(format!("provider_options.{name} must be a nonempty string"))
            })
        })
        .transpose()
}
fn segment<'a>(value: &'a str, label: &str) -> Result<&'a str> {
    if value.is_empty()
        || value
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || "/\\?#%".contains(c))
    {
        return Err(invalid(format!("{label} must be one URL path segment")));
    }
    Ok(value)
}
fn url(model: &ModelConfig) -> Result<Url> {
    Url::parse(&model.base_url).map_err(|_| invalid("invalid cloud base_url"))
}

pub(super) fn auth(model: &ModelConfig) -> Result<Option<Auth>> {
    let default = match model.provider.as_str() {
        "azure_openai" | "azure_responses" => "api_key",
        "vertex_gemini" | "bedrock_converse" => "bearer",
        _ => return Ok(None),
    };
    match option(model, "auth")?.unwrap_or(default) {
        "bearer" => Ok(Some(Auth::Bearer)),
        "iam" if model.provider == "bedrock_converse" => Ok(Some(Auth::Iam)),
        "api_key"
            if !matches!(
                model.provider.as_str(),
                "vertex_gemini" | "bedrock_converse"
            ) =>
        {
            Ok(Some(Auth::ApiKey))
        }
        _ => Err(invalid(
            "cloud auth must be api_key or bearer; Bedrock additionally supports iam and Vertex requires bearer",
        )),
    }
}
pub(super) fn validate(model: &ModelConfig) -> Result<()> {
    auth(model)?;
    headers(model)?;
    if model.provider_options.contains_key("token_command")
        && !matches!(auth(model)?, Some(Auth::Bearer))
    {
        return Err(invalid(
            "token_command requires a cloud provider with auth=bearer",
        ));
    }
    Ok(())
}
pub(super) fn headers(model: &ModelConfig) -> Result<HeaderMap> {
    let mut headers = HeaderMap::new();
    if model.provider == "vertex_gemini" {
        if let Some(project) = option(model, "quota_project")? {
            headers.insert(
                "x-goog-user-project",
                HeaderValue::from_str(segment(project, "quota_project")?)
                    .map_err(|_| invalid("quota_project is not a valid HTTP header value"))?,
            );
        }
    }
    Ok(headers)
}
pub(super) fn endpoint(model: &ModelConfig, stream: bool) -> Result<Option<Url>> {
    match model.provider.as_str() {
        "azure_openai" | "azure_responses" => azure(model).map(Some),
        "vertex_gemini" => vertex(model, stream).map(Some),
        _ => Ok(None),
    }
}

fn azure(model: &ModelConfig) -> Result<Url> {
    let mut url = url(model)?;
    let path = url.path().trim_end_matches('/').to_owned();
    let configured = option(model, "azure_api")?;
    let deployment_path = path.find("/openai/deployments/");
    let mode = configured.unwrap_or(if deployment_path.is_some() {
        "deployment"
    } else {
        "v1"
    });
    let action = if model.provider == "azure_responses" {
        "responses"
    } else {
        "chat/completions"
    };
    match mode {
        "v1" => {
            if deployment_path.is_some() {
                return Err(invalid("azure_api=v1 conflicts with a deployment URL"));
            }
            let root = path
                .strip_suffix("/chat/completions")
                .or_else(|| path.strip_suffix("/responses"))
                .unwrap_or(&path);
            let root = if root.ends_with("/openai/v1") {
                root.to_owned()
            } else if root.ends_with("/openai") {
                format!("{root}/v1")
            } else {
                format!("{root}/openai/v1")
            };
            url.set_path(&format!("{root}/{action}"));
        }
        "deployment" => {
            if model.provider == "azure_responses" {
                return Err(invalid(
                    "azure_responses uses the v1 API; deployment mode is for Chat Completions",
                ));
            }
            let root = if let Some(index) = deployment_path {
                &path[..index]
            } else {
                path.strip_suffix("/openai/v1")
                    .or_else(|| path.strip_suffix("/openai"))
                    .unwrap_or(&path)
            };
            let deployment = segment(&model.model, "Azure model/deployment")?;
            url.set_path(&format!("{root}/openai/deployments/{deployment}/{action}"));
        }
        _ => {
            return Err(invalid(
                "provider_options.azure_api must be v1 or deployment",
            ))
        }
    }
    let query_version = url
        .query_pairs()
        .find(|(key, _)| key == "api-version")
        .map(|(_, v)| v.into_owned());
    let extra_version = model
        .provider_options
        .get("query")
        .and_then(|v| v.get("api-version"))
        .and_then(|v| v.as_str());
    let version = option(model, "api_version")?
        .or(extra_version)
        .or(query_version.as_deref());
    if mode == "deployment" && version.is_none_or(|v| v.trim().is_empty()) {
        return Err(invalid("Azure deployment endpoints require an explicit api_version (no dated version is assumed)"));
    }
    if let Some(version) = version {
        if version.trim().is_empty() {
            return Err(invalid("Azure api_version must not be empty"));
        }
        if option(model, "api_version")?
            .zip(extra_version)
            .is_some_and(|(a, b)| a != b)
        {
            return Err(invalid("api_version conflicts with query.api-version"));
        }
        let params: Vec<_> = url
            .query_pairs()
            .filter(|(k, _)| k != "api-version")
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        let version = version.to_owned();
        url.set_query(None);
        url.query_pairs_mut()
            .extend_pairs(params)
            .append_pair("api-version", &version);
    }
    Ok(url)
}

fn vertex(model: &ModelConfig, stream: bool) -> Result<Url> {
    let mut url = url(model)?;
    let path = url.path().trim_end_matches('/');
    let version = option(model, "api_version")?.unwrap_or("v1");
    if !matches!(version, "v1" | "v1beta1") {
        return Err(invalid("Vertex api_version must be v1 or v1beta1"));
    }
    let (root, project, location) = if let Some(index) = path.find("/projects/") {
        let fields: Vec<_> = path[index + 1..].split('/').collect();
        if !matches!(fields.len(), 4 | 6 | 8)
            || fields[0] != "projects"
            || fields[2] != "locations"
            || (fields.len() >= 6 && (fields[4] != "publishers" || fields[5] != "google"))
            || (fields.len() == 8 && fields[6] != "models")
        {
            return Err(invalid("Vertex URL must select projects/<project>/locations/<location>/publishers/google[/models/<model>:generateContent]"));
        }
        for (name, saved) in [("project", fields[1]), ("location", fields[3])] {
            if option(model, name)?.is_some_and(|value| value != saved) {
                return Err(invalid(format!("Vertex {name} conflicts with base_url")));
            }
        }
        let root = &path[..index];
        if !root.ends_with("/v1") && !root.ends_with("/v1beta1") {
            return Err(invalid("Vertex project URL must include /v1 or /v1beta1"));
        }
        if option(model, "api_version")?
            .is_some_and(|version| !root.ends_with(&format!("/{version}")))
        {
            return Err(invalid("Vertex api_version conflicts with base_url"));
        }
        (root.to_owned(), fields[1].to_owned(), fields[3].to_owned())
    } else {
        let project = option(model, "project")?.ok_or_else(|| {
            invalid("Vertex requires provider_options.project or a complete project URL")
        })?;
        let location = option(model, "location")?.ok_or_else(|| {
            invalid("Vertex requires provider_options.location or a complete project URL")
        })?;
        let root = if path.ends_with("/v1") || path.ends_with("/v1beta1") {
            if option(model, "api_version")?.is_some_and(|v| !path.ends_with(&format!("/{v}"))) {
                return Err(invalid("Vertex api_version conflicts with base_url"));
            }
            path.to_owned()
        } else {
            format!("{path}/{version}")
        };
        (root, project.into(), location.into())
    };
    let project = segment(&project, "Vertex project")?;
    let location = segment(&location, "Vertex location")?;
    let name = segment(
        model.model.strip_prefix("models/").unwrap_or(&model.model),
        "Gemini model",
    )?;
    let action = if stream {
        "streamGenerateContent"
    } else {
        "generateContent"
    };
    url.set_path(&format!(
        "{root}/projects/{project}/locations/{location}/publishers/google/models/{name}:{action}"
    ));
    // A saved full streaming URL must also work when this attempt selects JSON.
    let parameters: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(name, _)| name != "alt")
        .map(|(name, value)| (name.into_owned(), value.into_owned()))
        .collect();
    url.set_query(None);
    if !parameters.is_empty() {
        url.query_pairs_mut().extend_pairs(parameters);
    }
    Ok(url)
}

pub(super) fn catalog_endpoint(model: &ModelConfig) -> Result<Option<Url>> {
    match model.provider.as_str() {
        "azure_openai" | "azure_responses" => {
            let mut endpoint = azure(model)?;
            let path = endpoint.path();
            if path.contains("/openai/deployments/") {
                return Err(invalid(
                    "Azure deployment catalog needs an explicit provider_options.catalog_url; model is the deployment name",
                ));
            }
            let root = path.strip_suffix("/chat/completions")
                .or_else(|| path.strip_suffix("/responses")).unwrap();
            let path = format!("{root}/models");
            endpoint.set_path(&path);
            Ok(Some(endpoint))
        }
        "vertex_gemini" => Err(invalid(
            "Vertex has no automatic per-project inference catalog; enter a deployed model or configure provider_options.catalog_url",
        )),
        _ => Ok(None),
    }
}
