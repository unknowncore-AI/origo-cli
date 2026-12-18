//! Scope-bound catalog reads. Peer transport calls these same deterministic APIs.
use super::*;
use aros_protocol::{
    UniverseFindRequest, UniverseHistoryRequest, UniverseReadRequest, UniverseRelatedRequest,
};
use axum::extract::{Extension, Query};

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Project {
    pub project_id: Option<String>,
}

pub(super) fn routes() -> Router<Host> {
    Router::new()
        .route("/v1/universe/info", get(info))
        .route("/v1/universe/{action}", post(query))
}

pub(super) fn scope(
    exchange: &Exchange,
    project: Option<&str>,
) -> Result<aros_universe::Scope, ApiError> {
    let mut scope = exchange.scope.clone();
    if let Some(project) = project {
        if project.trim().is_empty() {
            return Err(ApiError::invalid("project_id must not be empty"));
        }
        if scope
            .project_id
            .as_ref()
            .is_some_and(|bound| bound != project)
        {
            return Err(error(
                StatusCode::FORBIDDEN,
                "scope_mismatch",
                "Project is outside this Universe scope",
            ));
        }
        scope.project_id = Some(project.into());
    }
    Ok(scope)
}

async fn info(
    State(host): State<Host>,
    Query(project): Query<Project>,
) -> Result<Json<Value>, ApiError> {
    let exchange = exchange(&host)?;
    let scope = scope(&exchange, project.project_id.as_deref())?;
    Ok(Json(
        blocking(move || {
            Ok(
                json!({"protocol_version":1,"origin":exchange.store()?.origin(),
        "scope":scope,"index_kind":"full_text"}),
            )
        })
        .await?,
    ))
}

pub(super) enum CatalogQuery {
    Find(UniverseFindRequest),
    Read(UniverseReadRequest),
    History(UniverseHistoryRequest),
    Related(UniverseRelatedRequest),
}
impl CatalogQuery {
    pub(super) fn parse(action: &str, value: Value) -> Result<Self, ApiError> {
        fn decode<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, ApiError> {
            serde_json::from_value(value).map_err(|e| ApiError::invalid(e.to_string()))
        }
        Ok(match action {
            "find" => Self::Find(decode(value)?),
            "read" => Self::Read(decode(value)?),
            "history" => Self::History(decode(value)?),
            "related" => Self::Related(decode(value)?),
            _ => {
                return Err(error(
                    StatusCode::NOT_FOUND,
                    "not_found",
                    "Unknown Universe query",
                ))
            }
        })
    }
    pub(super) fn project(&self) -> Option<&str> {
        match self {
            Self::Find(r) => r.project_id.as_deref(),
            Self::Read(r) => r.project_id.as_deref(),
            Self::History(r) => r.project_id.as_deref(),
            Self::Related(r) => r.project_id.as_deref(),
        }
    }
    pub(super) fn body(&self, project: Option<&str>) -> Result<Value, ApiError> {
        let result = match self {
            Self::Find(r) => serde_json::to_value(r),
            Self::Read(r) => serde_json::to_value(r),
            Self::History(r) => serde_json::to_value(r),
            Self::Related(r) => serde_json::to_value(r),
        };
        let mut value = result.map_err(|e| ApiError::invalid(e.to_string()))?;
        if let Some(project) = project {
            value["project_id"] = json!(project);
        }
        Ok(value)
    }
    pub(super) fn execute(
        self,
        store: &Store,
        scope: &aros_universe::Scope,
    ) -> aros_universe::Result<Value> {
        fn limit(n: u64) -> aros_universe::Result<usize> {
            usize::try_from(n)
                .map_err(|_| aros_universe::Error::Invalid("limit is too large".into()))
        }
        let mut value = match self {
            Self::Find(r) => store.find_category_filtered(
                scope,
                &r.query,
                r.kind.as_deref(),
                r.category.as_deref(),
                r.current_sources_only.unwrap_or(false),
                r.cursor.as_deref(),
                limit(r.limit)?,
                r.library_filter.as_ref(),
            ),
            Self::Read(r) => store.read(&reference(r.r#ref), scope, r.offset, limit(r.limit)?),
            Self::History(r) => store.history_from(
                &r.origin,
                &r.object_id,
                scope,
                r.cursor.as_deref(),
                limit(r.limit)?,
            ),
            Self::Related(r) => store.related_at(
                &reference(r.r#ref),
                scope,
                r.predicate.as_deref(),
                r.cursor.as_deref(),
                limit(r.limit)?,
                r.direction.unwrap_or_default(),
                r.through,
                r.target_history.unwrap_or(false),
            ),
        }?;
        value["repository_origin"] = json!(store.origin());
        Ok(value)
    }
}
pub(super) fn reference(value: aros_protocol::KnowledgeRef) -> ObjectRef {
    ObjectRef {
        origin: value.origin,
        object_id: value.object_id,
        version_id: value.version_id,
    }
}
async fn query(
    State(host): State<Host>,
    Path(action): Path<String>,
    actor: Option<Extension<crate::ResearchActor>>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let exchange = exchange(&host)?;
    let query = CatalogQuery::parse(&action, body)?;
    let scope = scope(&exchange, query.project())?;
    // Ordinary catalog reads stay local. Explicit reader requests use Knowledge
    // for both recorded attention and its read-only projection on restoration.
    if let CatalogQuery::Read(read) = &query {
        if read.track_read.is_some() && host.research.is_some() {
            let mut body = serde_json::to_value(read).map_err(|e| ApiError::invalid(e.to_string()))?;
            body.as_object_mut().unwrap().remove("project_id");
            body["scope"] = json!(scope);
            let mut request = Request::builder()
                .method("POST")
                .uri("/v1/research/universe/read")
                .header(header::CONTENT_TYPE, "application/json");
            if let Some(Extension(actor)) = actor {
                request = request.extension(actor);
            }
            let request = request.body(Body::from(serde_json::to_vec(&body)
                .map_err(|e| ApiError::invalid(e.to_string()))?))
                .map_err(|e| ApiError::invalid(e.to_string()))?;
            let response = crate::research::proxy(State(host), request).await?;
            if !response.status().is_success() {
                return Ok(response);
            }
            let bytes = axum::body::to_bytes(response.into_body(), 16 * 1024 * 1024)
                .await.map_err(|e| ApiError::invalid(e.to_string()))?;
            let mut value: Value = serde_json::from_slice(&bytes)
                .map_err(|e| ApiError::invalid(e.to_string()))?;
            value["repository_origin"] = json!(exchange.store().map_err(domain_error)?.origin());
            return Ok(Json(value).into_response());
        }
    }
    blocking(move || {
        query
            .execute(&exchange.store()?, &scope)
            .map(|value| Json(value).into_response())
    })
    .await
}
