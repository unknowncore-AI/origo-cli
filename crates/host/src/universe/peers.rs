//! Explicit endpoint configuration, scoped to this Host account. Secrets are
//! resolved from protected environment variables only while sending a request.
use super::*;
use aros_execution::{ExecutionError, Workspace};
use aros_protocol::{UniverseNodeInfo, UniversePeer, UniversePeerWrite};
use axum::extract::Query;
use std::collections::BTreeMap;

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct Registry {
    revision: u64,
    entries: BTreeMap<String, UniversePeer>,
}
pub(super) struct PeerRegistry {
    files: Workspace,
}
impl PeerRegistry {
    pub(super) fn new(root: &std::path::Path) -> Result<Self, String> {
        let files = Workspace::open(root).map_err(|e| e.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(files.root(), std::fs::Permissions::from_mode(0o700))
                .map_err(|e| e.to_string())?;
        }
        Ok(Self { files })
    }
    fn load(&self) -> Result<(Registry, String), ApiError> {
        match self.files.read("peers.json", 0, 4 * 1024 * 1024) {
            Ok(file) => {
                if file.truncated {
                    return Err(ApiError::invalid("Peer registry exceeds 4 MiB"));
                }
                let entries = serde_json::from_slice(&file.data).map_err(|_| {
                    error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "peer_registry",
                        "Invalid persisted peer registry",
                    )
                })?;
                Ok((entries, format!("{:x}", Sha256::digest(&file.data))))
            }
            Err(ExecutionError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                Ok((Registry::default(), String::new()))
            }
            Err(e) => Err(e.into()),
        }
    }
    pub(super) fn list(&self) -> Result<Vec<UniversePeer>, ApiError> {
        Ok(self.load()?.0.entries.into_values().collect())
    }
    pub(super) fn get(&self, id: &str) -> Result<UniversePeer, ApiError> {
        self.load()?.0.entries.remove(id).ok_or_else(|| {
            error(
                StatusCode::NOT_FOUND,
                "peer_not_found",
                "Universe peer is not registered",
            )
        })
    }
    fn write(&self, entries: Registry, digest: &str) -> Result<(), ApiError> {
        let bytes = serde_json::to_vec(&entries).map_err(|e| ApiError::invalid(e.to_string()))?;
        if bytes.len() > 4 * 1024 * 1024 {
            return Err(ApiError::invalid("Peer registry exceeds 4 MiB"));
        }
        self.files.write("peers.json", &bytes, Some(digest))?;
        Ok(())
    }
    fn save(
        &self,
        mut peer: UniversePeer,
        expected: Option<u64>,
    ) -> Result<UniversePeer, ApiError> {
        let (mut entries, digest) = self.load()?;
        let revision = entries.entries.get(&peer.peer_id).map(|p| p.revision);
        if revision != expected {
            return Err(error(
                StatusCode::CONFLICT,
                "conflict",
                "Peer revision changed; update requires its current revision",
            ));
        }
        peer.revision = entries
            .revision
            .checked_add(1)
            .ok_or_else(|| ApiError::invalid("Peer revision exhausted"))?;
        entries.revision = peer.revision;
        entries.entries.insert(peer.peer_id.clone(), peer.clone());
        self.write(entries, &digest)?;
        Ok(peer)
    }
    fn remove(&self, id: &str, expected: u64) -> Result<(), ApiError> {
        let (mut entries, digest) = self.load()?;
        let peer = entries.entries.get(id).ok_or_else(|| {
            error(
                StatusCode::NOT_FOUND,
                "peer_not_found",
                "Universe peer is not registered",
            )
        })?;
        if peer.revision != expected {
            return Err(error(
                StatusCode::CONFLICT,
                "conflict",
                "Peer revision changed",
            ));
        }
        entries.entries.remove(id);
        self.write(entries, &digest)
    }
}
pub(super) async fn registry<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, ApiError> + Send + 'static,
) -> Result<T, ApiError> {
    tokio::task::spawn_blocking(f).await.map_err(|_| {
        error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "peer_registry",
            "Peer registry worker failed",
        )
    })?
}
pub(super) fn routes() -> Router<Host> {
    Router::new()
        .route("/v1/universe/peers", get(list).post(register))
        .route("/v1/universe/peers/{id}", axum::routing::delete(remove))
        .route(
            "/v1/universe/peers/{id}/{action}",
            post(super::remote::query),
        )
        .route("/v1/universe/peers/{id}/pull", post(super::remote::pull))
}
async fn list(State(host): State<Host>) -> Result<Json<Value>, ApiError> {
    let exchange = exchange(&host)?;
    Ok(Json(
        json!({"items":registry(move||exchange.peers.list()).await?}),
    ))
}
async fn register(
    State(host): State<Host>,
    Json(mut request): Json<UniversePeerWrite>,
) -> Result<Json<UniversePeer>, ApiError> {
    let exchange = exchange(&host)?;
    if request.peer_id.is_empty()
        || request.peer_id.len() > 128
        || !request
            .peer_id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
        || request.label.trim().is_empty()
    {
        return Err(ApiError::invalid(
            "Peer needs an id (letters, digits, dash, dot, underscore) and label",
        ));
    }
    if request.token_env.as_ref().is_some_and(|s| {
        s.is_empty()
            || s.len() > 256
            || !s
                .bytes()
                .enumerate()
                .all(|(i, c)| c == b'_' || c.is_ascii_alphabetic() || (i > 0 && c.is_ascii_digit()))
    }) {
        return Err(ApiError::invalid(
            "token_env must name an environment variable",
        ));
    }
    let mut base = reqwest::Url::parse(&request.base_url)
        .map_err(|_| ApiError::invalid("Peer base_url must be HTTP(S)"))?;
    if !matches!(base.scheme(), "http" | "https")
        || !base.username().is_empty()
        || base.password().is_some()
        || base.query().is_some()
        || base.fragment().is_some()
    {
        return Err(ApiError::invalid(
            "Peer base_url must be HTTP(S) without credentials, query or fragment",
        ));
    }
    base.set_path(&format!("{}/", base.path().trim_end_matches('/')));
    request.base_url = base.to_string();
    let mut peer = UniversePeer {
        peer_id: request.peer_id,
        label: request.label,
        base_url: request.base_url,
        token_env: request.token_env,
        origin: String::new(),
        scope: Scope {
            project_id: request.remote_project_id,
            ..Default::default()
        },
        revision: 0,
    };
    let info: UniverseNodeInfo = super::remote::info(&exchange, &peer).await?;
    peer.origin = info.origin;
    peer.scope = info.scope;
    Ok(Json(
        registry(move || exchange.peers.save(peer, request.expected_revision)).await?,
    ))
}
#[derive(Deserialize)]
struct Revision {
    expected_revision: u64,
}
async fn remove(
    State(host): State<Host>,
    Path(id): Path<String>,
    Query(revision): Query<Revision>,
) -> Result<Json<Value>, ApiError> {
    let exchange = exchange(&host)?;
    let result = id.clone();
    registry(move || exchange.peers.remove(&id, revision.expected_revision)).await?;
    Ok(Json(json!({"peer_id":result,"removed":true})))
}
