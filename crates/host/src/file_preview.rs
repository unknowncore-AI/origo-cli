//! Short-lived read links for native media and documents with relative assets.
//! The grant owns a selected file scope; it carries no control API credential.
use crate::{error::ApiError, files, Host};
use aros_execution::{SnapshotView, Workspace};
use aros_protocol::{FilePreviewLink, FilePreviewRequest};
use axum::{
    extract::{Extension, Path, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    response::Response,
    Json,
};
use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use std::{
    collections::HashMap,
    path::{Component, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const LIFETIME: Duration = Duration::from_secs(30 * 60);
const DOCUMENT_POLICY: &str = "sandbox allow-scripts";

/// Set by the Server after checking this Session's project membership and files.
/// This context is never accepted from client headers or preview JSON.
#[derive(Clone)]
pub struct SharedSessionFileScope(pub String);

#[derive(Clone)]
enum PreviewSource {
    Current(Workspace),
    Universe(UniverseSource),
    Snapshot {
        view: Arc<SnapshotView>,
        root: String,
    },
}

#[derive(Clone)]
pub(crate) struct UniverseSource {
    pub exchange: Arc<crate::universe::Exchange>,
    pub reference: aros_universe::ObjectRef,
    pub scope: aros_universe::Scope,
    pub exact_scope: bool,
}

impl PreviewSource {
    fn open_read(&self, path: &str) -> Result<std::fs::File, ApiError> {
        match self {
            Self::Current(workspace) => workspace.open_read(path).map_err(Into::into),
            Self::Universe(source) => source
                .exchange
                .open_content(&source.reference, &source.scope, source.exact_scope)
                .map(|(_, file)| file)
                .map_err(crate::universe::domain_error),
            Self::Snapshot { view, root } => view
                .open_read_within(&logical(&PathBuf::from(root).join(path)), root)
                .map_err(Into::into),
        }
    }
}

#[derive(Clone)]
struct Grant {
    source: PreviewSource,
    owner_root: PathBuf,
    actor: Option<String>,
    project_id: Option<String>,
    session_id: Option<String>,
    file: Option<(String, String)>,
    media_type: Option<HeaderValue>,
    expires: Instant,
}

#[derive(Default)]
pub(crate) struct Previews(Mutex<HashMap<String, Grant>>);

fn relative(value: &str) -> Result<PathBuf, ApiError> {
    let mut result = PathBuf::new();
    for part in std::path::Path::new(value).components() {
        match part {
            Component::CurDir => (),
            Component::Normal(part) => result.push(part),
            _ => {
                return Err(ApiError::invalid(
                    "Use a path within the selected research files",
                ))
            }
        }
    }
    Ok(result)
}

fn logical(path: &std::path::Path) -> String {
    path.iter()
        .map(|part| part.to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

fn missing() -> ApiError {
    ApiError(
        StatusCode::NOT_FOUND,
        aros_protocol::ErrorInfo {
            code: "preview_unavailable".into(),
            message: "This preview expired or was closed; open the file again".into(),
            ..Default::default()
        },
    )
}

pub async fn create(
    State(host): State<Host>,
    scope: Option<Extension<Workspace>>,
    actor: Option<Extension<crate::ResearchActor>>,
    project: Option<Extension<crate::ProjectAccessContext>>,
    session: Option<Extension<SharedSessionFileScope>>,
    Json(request): Json<FilePreviewRequest>,
) -> Result<Json<FilePreviewLink>, ApiError> {
    let workspace = files::selected_workspace(&host, scope);
    let owner_root = workspace.root().to_owned();
    let path = relative(&request.path)?;
    let directory = request.resource_root.as_deref().map(relative).transpose()?;
    let relative_file = match &directory {
        Some(directory) => path
            .strip_prefix(directory)
            .map_err(|_| ApiError::invalid("Preview file must be within resource_root"))?
            .to_owned(),
        None => PathBuf::from(
            path.file_name()
                .ok_or_else(|| ApiError::invalid("Select a file to preview"))?,
        ),
    };
    let content_path = logical(&relative_file);
    let only_file = directory
        .is_none()
        .then(|| (content_path.clone(), logical(&path)));
    let single = only_file.is_some();
    let root =
        directory.unwrap_or_else(|| path.parent().unwrap_or(std::path::Path::new("")).to_owned());
    let selected_path = logical(&path);
    let media_type = mime_guess::from_path(&path)
        .first_or_octet_stream()
        .to_string();
    let executor = host.executor.clone();
    let (source, size_bytes) = crate::error::execution_blocking(move || {
        let root = logical(&root);
        match request.snapshot_id {
            Some(id) => {
                let view = Arc::new(executor.snapshot_view(&id, &workspace)?);
                let size = view.open_read(&selected_path)?.metadata()?.len();
                let root = if single { String::new() } else { root };
                Ok((PreviewSource::Snapshot { view, root }, size))
            }
            None => {
                let size = workspace.open_read(&selected_path)?.metadata()?.len();
                let workspace = if single {
                    workspace
                } else {
                    workspace.scope_directory(if root.is_empty() { "." } else { &root })?
                };
                Ok((PreviewSource::Current(workspace), size))
            }
        }
    })
    .await?;
    let project_id = project
        .as_ref()
        .map(|Extension(project)| project.access.project_id.clone());
    let session_id = project_id
        .as_ref()
        .and(session.map(|Extension(session)| session.0));
    let actor = project
        .map(|Extension(project)| project.actor_user_id)
        .or_else(|| actor.map(|Extension(actor)| actor.0))
        .or_else(|| host.user_id.clone());
    publish(
        &host,
        Grant {
            source,
            owner_root,
            actor,
            project_id,
            session_id,
            file: only_file,
            media_type: None,
            expires: Instant::now() + LIFETIME,
        },
        content_path,
        media_type,
        size_bytes,
    )
    .map(Json)
}

fn publish(
    host: &Host,
    grant: Grant,
    content_path: String,
    media_type: String,
    size_bytes: u64,
) -> Result<FilePreviewLink, ApiError> {
    let mut random = [0_u8; 32];
    getrandom::fill(&mut random).map_err(|error| {
        ApiError::from(aros_execution::ExecutionError::Io(std::io::Error::other(
            error,
        )))
    })?;
    let preview_id: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
    let expires_at_unix_ms = (SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        + LIFETIME)
        .as_millis() as u64;
    let encoded = content_path
        .split('/')
        .map(|part| utf8_percent_encode(part, NON_ALPHANUMERIC).to_string())
        .collect::<Vec<_>>()
        .join("/");
    let link = FilePreviewLink {
        url: format!("preview/{preview_id}/{encoded}"),
        preview_id: preview_id.clone(),
        expires_at_unix_ms,
        media_type,
        size_bytes,
    };
    let mut previews = host.previews.0.lock().map_err(|_| missing())?;
    previews.retain(|_, grant| grant.expires > Instant::now());
    previews.insert(preview_id, grant);
    Ok(link)
}

pub(crate) fn universe_link(
    host: &Host,
    source: UniverseSource,
    object: serde_json::Value,
    filename: Option<&str>,
    actor: Option<crate::ResearchActor>,
    project: Option<crate::ProjectAccessContext>,
) -> Result<FilePreviewLink, ApiError> {
    let media_type = object["media_type"]
        .as_str()
        .ok_or_else(missing)?
        .to_owned();
    let mut name = filename
        .or_else(|| object["title"].as_str())
        .unwrap_or("material")
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("material")
        .to_owned();
    if name.is_empty() || matches!(name.as_str(), "." | "..") {
        if filename.is_some() {
            return Err(ApiError::invalid("Select a nonempty original filename"));
        }
        name = "material".into();
    }
    if name.chars().any(char::is_control) {
        return Err(ApiError::invalid("The original filename contains a control character"));
    }
    if filename.is_none() && std::path::Path::new(&name).extension().is_none() {
        if let Some(extension) =
            mime_guess::get_mime_extensions_str(media_type.split(';').next().unwrap_or(&media_type))
                .and_then(|extensions| extensions.first())
        {
            name.push('.');
            name.push_str(extension);
        }
    }
    let project_id = project
        .as_ref()
        .map(|context| context.access.project_id.clone());
    let actor = project
        .map(|context| context.actor_user_id)
        .or_else(|| actor.map(|actor| actor.0))
        .or_else(|| host.user_id.clone());
    let header = media_type
        .parse()
        .map_err(|_| ApiError::invalid("Material media type is invalid"))?;
    publish(
        host,
        Grant {
            source: PreviewSource::Universe(source),
            owner_root: host.executor.workspace().root().to_owned(),
            actor,
            project_id,
            session_id: None,
            file: Some((name.clone(), name.clone())),
            media_type: Some(header),
            expires: Instant::now() + LIFETIME,
        },
        name,
        media_type,
        object["size_bytes"].as_u64().ok_or_else(missing)?,
    )
}

pub(crate) fn close_universe_link(
    host: &Host,
    preview_id: &str,
    project: Option<&crate::ProjectAccessContext>,
) -> Result<StatusCode, ApiError> {
    let mut previews = host.previews.0.lock().map_err(|_| missing())?;
    if let Some(grant) = previews.get(preview_id) {
        if !matches!(grant.source, PreviewSource::Universe(_))
            || project.is_some_and(|context| {
                grant.project_id.as_deref() != Some(&context.access.project_id)
                    || grant.actor.as_deref() != Some(&context.actor_user_id)
            })
        {
            return Err(missing());
        }
    }
    previews.remove(preview_id);
    Ok(StatusCode::NO_CONTENT)
}

pub async fn close(
    State(host): State<Host>,
    scope: Option<Extension<Workspace>>,
    Path(preview_id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let workspace = files::selected_workspace(&host, scope);
    let mut previews = host.previews.0.lock().map_err(|_| missing())?;
    if previews
        .get(&preview_id)
        .is_some_and(|grant| grant.owner_root != workspace.root())
    {
        return Err(missing());
    }
    previews.remove(&preview_id);
    Ok(StatusCode::NO_CONTENT)
}

pub(crate) async fn content(
    State(host): State<Host>,
    Path((preview_id, path)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    host.file_preview(&preview_id, &path, headers).await
}

/// Only these read routes may accept a sandboxed document's opaque Origin.
pub fn is_preview_read(method: &Method, path: &str) -> bool {
    matches!(*method, Method::GET | Method::HEAD)
        && (path.starts_with("/preview/") || path.starts_with("/api/preview/"))
}

impl Host {
    pub(crate) fn revoke_session_project_file_previews(&self, session_id: &str, project_id: &str) {
        if let Ok(mut previews) = self.previews.0.lock() {
            previews.retain(|_, grant| {
                !(grant.session_id.as_deref() == Some(session_id)
                    && grant.project_id.as_deref() == Some(project_id))
            });
        }
    }

    pub fn revoke_project_file_previews(&self, project_id: &str, actor: &str) {
        if let Ok(mut previews) = self.previews.0.lock() {
            previews.retain(|_, grant| {
                !(grant.project_id.as_deref() == Some(project_id)
                    && grant.actor.as_deref() == Some(actor))
            });
        }
    }

    /// Account disablement also retires links previously opened by that user.
    pub fn revoke_file_previews_for_user(&self, user_id: &str) {
        if let Ok(mut previews) = self.previews.0.lock() {
            let owner = self.user_id.as_deref() == Some(user_id);
            previews.retain(|_, grant| !owner && grant.actor.as_deref() != Some(user_id));
        }
    }

    pub fn has_file_preview(&self, preview_id: &str) -> bool {
        let Ok(mut previews) = self.previews.0.lock() else {
            return false;
        };
        let available = previews
            .get(preview_id)
            .is_some_and(|grant| grant.expires > Instant::now());
        if !available {
            previews.remove(preview_id);
        }
        available
    }

    pub async fn file_preview(
        &self,
        preview_id: &str,
        path: &str,
        headers: HeaderMap,
    ) -> Result<Response, ApiError> {
        let grant = {
            let mut previews = self.previews.0.lock().map_err(|_| missing())?;
            if previews
                .get(preview_id)
                .is_some_and(|grant| grant.expires <= Instant::now())
            {
                previews.remove(preview_id);
            }
            previews.get(preview_id).cloned().ok_or_else(missing)?
        };
        let mut path = logical(&relative(path)?);
        if let Some((exposed, selected)) = grant.file {
            if exposed != path {
                return Err(missing());
            }
            path = selected;
        }
        let selected = path.clone();
        let media_type = grant.media_type.clone();
        let file = tokio::task::spawn_blocking(move || grant.source.open_read(&selected))
            .await
            .map_err(|error| {
                ApiError::from(aros_execution::ExecutionError::Io(std::io::Error::other(
                    error,
                )))
            })??;
        let mut response = files::stream_open_file(file, path, false, headers).await?;
        let headers = response.headers_mut();
        if let Some(media_type) = media_type {
            headers.insert(header::CONTENT_TYPE, media_type);
        }
        headers.insert(
            header::CONTENT_SECURITY_POLICY,
            DOCUMENT_POLICY.parse().unwrap(),
        );
        headers.insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
        headers.insert(header::REFERRER_POLICY, "no-referrer".parse().unwrap());
        // Module scripts, fonts and fetch from a sandboxed HTML origin can read
        // this exact grant without cookies or an Authorization header.
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*".parse().unwrap());
        Ok(response)
    }
}
