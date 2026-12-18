//! HTTP control and durable event delivery. Run state belongs to Harness.
pub mod agent_loops;
mod controls;
mod control_admission;
pub use controls::LoopProfile;
mod mcp_oauth;
pub use mcp_oauth::mcp_oauth_callback_page;
mod budgets;
mod context;
mod environment_prepare;
mod embeddings;
mod error;
pub use error::ApiError;
mod events;
mod executions;
mod extension_prepare;
mod file_ops;
mod file_preview;
pub use file_preview::{is_preview_read, SharedSessionFileScope};
mod file_render;
mod files;
mod files_capture;
mod git;
mod import;
mod jobs;
mod maintenance;
mod network;
mod user_connections;
mod remote_files;
mod notification_delivery;
mod mcp;
mod reconciliation;
mod research;
mod request_json;
mod runs;
pub use research::{remove_research_identity_headers, ProjectAccessContext, ResearchActor, ResearchStatus};
pub mod schedules;
mod seedenv;
mod terminals;
mod universe;

use aros_execution::LocalExecutor;
use aros_harness::{supported_providers, Harness};
use aros_protocol::*;
use axum::{
    extract::{DefaultBodyLimit, Path, State},
    http::{header, StatusCode, Uri},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{any, get, post},
    Json, Router,
};
use error::{blocking, blocking_json, json_response};
use std::sync::Arc;

#[derive(Clone)]
pub struct Host {
    pub harness: Harness,
    pub executor: Arc<LocalExecutor>,
    instance_id: Option<String>,
    shutdown: tokio::sync::watch::Sender<bool>,
    jobs_observer: Arc<std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>>,
    seedenv_observations: Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
    connection_updates: Arc<tokio::sync::Mutex<()>>,
    research: Option<research::ResearchProxy>,
    user_id: Option<String>,
    controls: Option<Arc<controls::Controls>>,
    control_executor: Arc<control_admission::Executor>,
    universe: Option<Arc<universe::Exchange>>,
    mcp_oauth_public_origin: Option<String>,
    environment_preparer: Option<Arc<environment_prepare::Preparer>>,
    previews: Arc<file_preview::Previews>,
    network_client: Arc<std::sync::OnceLock<reqwest::Client>>,
}

impl Host {
    pub fn new(harness: Harness, executor: Arc<LocalExecutor>) -> Self {
        let (shutdown, _) = tokio::sync::watch::channel(false);
        Self {
            harness,
            executor,
            instance_id: None,
            shutdown,
            jobs_observer: Arc::default(),
            seedenv_observations: Arc::default(),
            connection_updates: Arc::default(),
            research: None,
            user_id: None,
            controls: None,
            control_executor: Arc::default(),
            universe: None,
            mcp_oauth_public_origin: None,
            environment_preparer: None,
            previews: Arc::default(),
            network_client: Arc::default(),
        }
    }

    pub fn with_user_identity(mut self, user_id: impl Into<String>) -> Self {
        self.user_id = Some(user_id.into());
        self
    }

    pub fn with_universe(
        self,
        root: impl AsRef<std::path::Path>,
        scope: Scope,
    ) -> Result<Self, String> {
        self.with_universe_storage(root, scope, aros_storage::StoreConfig::default())
    }

    pub fn with_universe_storage(
        mut self,
        root: impl AsRef<std::path::Path>,
        scope: Scope,
        storage: aros_storage::StoreConfig,
    ) -> Result<Self, String> {
        self.universe = Some(Arc::new(universe::Exchange::new(
            root.as_ref(),
            scope,
            storage,
            self.harness.connection_policy().clone(),
        )?));
        Ok(self)
    }

    pub(crate) fn account_user_id(&self) -> Result<&str, ApiError> {
        self.user_id.as_deref()
            .or_else(|| self.controls.as_ref().map(|controls| controls.owner().user_id.as_str()))
            .ok_or_else(|| ApiError(StatusCode::SERVICE_UNAVAILABLE, ErrorInfo {
                code: "account_not_configured".into(),
                message: "This Host has no configured account".into(),
                ..Default::default()
            }))
    }

    pub fn validate_user(&self, user_id: &str) -> Result<(), ApiError> {
        if self
            .user_id
            .as_deref()
            .is_some_and(|owner| owner != user_id)
        {
            return Err(ApiError(
                StatusCode::FORBIDDEN,
                ErrorInfo {
                    code: "user_scope_mismatch".into(),
                    message: "This runtime belongs to a different user".into(),
                    ..Default::default()
                },
            ));
        }
        Ok(())
    }

    pub fn with_instance_id(mut self, id: impl Into<String>) -> Self {
        self.instance_id = Some(id.into());
        self
    }

    pub fn with_research_url(mut self, url: &str) -> Result<Self, String> {
        self.research = Some(research::ResearchProxy::new(url)?);
        Ok(self)
    }

    pub fn with_research_readiness(mut self, readiness: tokio::sync::watch::Receiver<ResearchStatus>) -> Result<Self, String> {
        self.research.as_mut().ok_or("No Research service is configured")?.readiness = Some(readiness);
        Ok(self)
    }

    /// Close long-lived event connections before stopping HTTP acceptance.
    pub fn close_events(&self) {
        self.shutdown.send_replace(true);
    }

    pub fn router(self) -> Router {
        let api = Router::new()
            .merge(file_ops::routes())
            .merge(file_render::routes())
            .merge(jobs::routes())
            .merge(seedenv::routes())
            .merge(reconciliation::routes())
            .merge(import::routes())
            .route("/v1/network/requests", post(network::request))
            .route("/v1/network/smtp", post(notification_delivery::smtp))
            .route("/health", get(health))
            .route("/v1/capabilities", get(capabilities))
            .route("/v1/budgets/{id}", get(budgets::get).post(budgets::write))
            .route("/v1/budgets/{id}/members", post(budgets::bind))
            .route("/v1/runs/{id}/usage", get(budgets::usage))
            .route("/v1/runs/usage", post(budgets::usage_batch))
            .route("/v1/runs/work", post(budgets::work_batch))
            .route("/v1/account/usage", get(budgets::account_usage))
            .route("/v1/runs/{id}/costs", get(budgets::costs))
            .route("/v1/runs/{id}/context", post(context::update))
            .route("/v1/runs/{id}/context-policy", post(context::policy))
            .route("/v1/runs/{id}/context/{version}", get(context::archive))
            .route(
                "/v1/models",
                get(model_connections).put(save_model_connection),
            )
            .route("/v1/embeddings", post(embeddings::execute))
            .route("/v1/models/catalog", post(model_catalog))
            .route("/v1/models/providers", get(model_providers))
            .route("/v1/models/discover", post(discover_models))
            .route("/v1/models/metadata", post(model_metadata))
            .route("/v1/models/exchange-rates", get(exchange_rates))
            .route("/v1/models/{id}/catalog", get(connection_catalog))
            .route("/v1/models/{id}/credential", get(model_credential))
            .route("/v1/models/{id}", axum::routing::delete(delete_model_connection))
            .route("/v1/credentials", get(stored_credentials))
            .route("/v1/credentials/{id}", axum::routing::put(save_stored_credential))
            .route("/v1/credentials/{id}/value", get(stored_credential_value))
            .route("/v1/connections", get(user_connections::list))
            .route("/v1/connections/network", axum::routing::put(user_connections::select_network))
            .route("/v1/connections/networks/{id}", axum::routing::put(user_connections::save_network).delete(user_connections::remove_network))
            .route("/v1/connections/networks/{id}/connect", post(user_connections::connect))
            .route("/v1/connections/networks/{id}/disconnect", post(user_connections::disconnect))
            .route("/v1/connections/networks/{id}/browser/{*path}", get(user_connections::browser))
            .route("/v1/connections/computers/{id}", axum::routing::put(user_connections::save_computer).delete(user_connections::remove_computer))
            .route("/v1/connections/computers/{id}/check", post(user_connections::check_computer))
            .route("/v1/compute-targets/{id}/files/stat", get(remote_files::stat))
            .route("/v1/compute-targets/{id}/files/list", get(remote_files::list))
            .route("/v1/compute-targets/{id}/files/read", get(remote_files::read))
            .route("/v1/compute-targets/{id}/files/write", post(remote_files::write))
            .merge(runs::routes())
            .route("/v1/files", get(files::list).put(files::write))
            .route("/v1/files/stat", get(files::stat))
            .route("/v1/files/resolve", get(files::resolve))
            .route("/v1/files/capture", get(files_capture::capture))
            .route("/v1/files/observations", post(files::observations))
            .route("/v1/files/directory", post(files::directory))
            .route("/v1/files/extract", post(files::extract))
            .route("/v1/files/read", get(files::read))
            .route("/v1/files/text", get(files::text))
            .route("/v1/files/image", get(files::image))
            .route("/v1/files/search", post(files::search))
            .route("/v1/files/find", post(files::find))
            .route("/v1/git/status", get(git::status))
            .route("/v1/git/diff", get(git::diff))
            .route("/v1/git/log", get(git::log))
            .route("/v1/files/page", get(files::page))
            .route("/v1/files/edit", post(files::edit))
            .route("/v1/files/content", get(files::content).put(files::upload))
            .route("/v1/files/preview", post(file_preview::create))
            .route("/v1/files/preview/{id}", axum::routing::delete(file_preview::close))
            .route("/v1/execution-backends", get(executions::backends))
            .route(
                "/v1/execution-environments",
                get(executions::environments).post(executions::register_environment),
            )
            .route(
                "/v1/execution-environments/disable",
                post(executions::disable_environment),
            )
            .route(
                "/v1/execution-environments/enable",
                post(executions::enable_environment),
            )
            .route(
                "/v1/execution-environments/prepare",
                post(environment_prepare::prepare),
            )
            .route(
                "/v1/extensions/source-executions",
                post(extension_prepare::prepare),
            )
            .route("/v1/execution/resources", get(executions::resources))
            .route("/v1/account/resources", get(executions::account_resources))
            .route(
                "/v1/executions",
                post(executions::start).get(executions::list),
            )
            .route("/v1/workspace/snapshots", post(executions::snapshot))
            .route(
                "/v1/workspace/snapshots/{id}/restore",
                post(executions::restore_snapshot),
            )
            .route("/v1/executions/{id}", get(executions::receipt))
            .route("/v1/executions/{id}/cancel", post(executions::cancel))
            .route("/v1/executions/{id}/output", get(executions::output))
            .route("/v1/executions/{id}/output/stream", get(executions::stream))
            .route("/v1/terminals", get(terminals::list).post(terminals::create))
            .route("/v1/terminals/{id}", get(terminals::attach))
            .route("/v1/terminals/{id}/input", post(terminals::input))
            .route("/v1/terminals/{id}/resize", post(terminals::resize))
            .route("/v1/terminals/{id}/close", post(terminals::close))
            .route("/v1/terminals/{id}/ws", get(terminals::websocket))
            .route("/v1/research", any(research::proxy))
            .route("/v1/research/{*path}", any(research::proxy))
            .merge(mcp::routes())
            .merge(universe::routes())
            .with_state(self.clone());
        let api = match &self.controls {
            Some(controls) => api.merge(controls.router()),
            None => api,
        };
        Router::new()
            .merge(api.clone())
            .nest("/api", api)
            .route("/preview/{id}/{*path}", get(file_preview::content).with_state(self.clone()))
            .route("/api/preview/{id}/{*path}", get(file_preview::content).with_state(self.clone()))
            .layer(DefaultBodyLimit::max(files::MAX_BODY_BYTES))
            .layer(middleware::from_fn_with_state(
                self.clone(),
                maintenance::admission,
            ))
            .layer(middleware::from_fn(same_origin))
    }

    pub fn drive(&self, id: String) {
        let host = self.clone();
        tokio::spawn(async move {
            let changed = match host.harness.event_notify_for(&id) {
                Ok(changed) => changed,
                Err(error) => {
                    tracing::error!(run_id = %id, error = %error, "Could not observe Run continuation");
                    return;
                }
            };
            let mut shutdown = host.shutdown.subscribe();
            loop {
                if *shutdown.borrow() { break; }
                let notified = changed.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                match host.harness.drive(&id).await {
                    Ok(snapshot) if snapshot.status == aros_protocol::RunStatus::Waiting
                        && matches!(snapshot.waiting_reason.as_deref(), Some("budget" | "budget_group"))
                        && snapshot.error.as_ref().is_some_and(|error| error.code == "budget_headroom_reserved") => {}
                    Ok(_) => break,
                    Err(error) => {
                        tracing::error!(run_id = %id, error = %error, "Run stopped with an error");
                        break;
                    }
                }
                tokio::select! { _ = notified => {}, _ = shutdown.changed() => break }
            }
        });
    }

    /// Attach recovered, runnable work. Explicit human/model/configuration waits
    /// remain waiting; starting the host does not change research decisions.
    pub async fn recover(&self) -> Result<usize, String> {
        self.harness
            .recover_mcp_oauth()
            .await
            .map_err(|error| error.to_string())?;
        let harness = self.harness.clone();
        let runs = blocking(move || harness.runnable_run_ids())
            .await
            .map_err(|error| error.1.message)?;
        let count = runs.len();
        for run in runs {
            self.drive(run);
        }
        let harness = self.harness.clone();
        let executions = blocking(move || harness.recovered_execution_run_ids())
            .await.map_err(|error| error.1.message)?;
        for run in executions {
            self.harness.observe_recovered_executions(&run).map_err(|error| error.to_string())?;
        }
        jobs::observe(self);
        seedenv::recover(self).await?;
        if let Some(controls) = &self.controls {
            controls.start(self.shutdown.subscribe());
        }
        Ok(count)
    }
}

async fn health(State(host): State<Host>) -> Json<HealthResponse> {
    Json(HealthResponse {
        status: if host.is_draining() {
            "draining"
        } else {
            "ready"
        }
        .into(),
        protocol: SCHEMA_VERSION,
        instance_id: host.instance_id,
    })
}

async fn same_origin(request: axum::extract::Request, next: Next) -> Response {
    if is_preview_read(request.method(), request.uri().path()) {
        return next.run(request).await;
    }
    if let Some(origin) = request.headers().get(header::ORIGIN) {
        let accepted = origin
            .to_str()
            .ok()
            .and_then(|origin| origin.parse::<Uri>().ok())
            .filter(|origin| matches!(origin.scheme_str(), Some("http" | "https")))
            .and_then(|origin| {
                origin
                    .authority()
                    .map(|authority| authority.as_str().to_owned())
            })
            .zip(
                request
                    .headers()
                    .get(header::HOST)
                    .and_then(|host| host.to_str().ok()),
            )
            .is_some_and(|(origin, host)| origin.eq_ignore_ascii_case(host));
        if !accepted {
            return (
                StatusCode::FORBIDDEN,
                Json(ErrorInfo {
                    code: "origin_mismatch".into(),
                    message: "Browser requests must use the host's origin or a same-origin proxy"
                        .into(),
                    ..Default::default()
                }),
            )
                .into_response();
        }
    }
    next.run(request).await
}

async fn model_connections(
    State(host): State<Host>,
) -> Result<Json<Vec<ModelConnection>>, ApiError> {
    blocking(move || host.harness.model_connections())
        .await
        .map(Json)
}

async fn exchange_rates(State(host): State<Host>) -> Result<Json<Vec<CurrencyExchangeRate>>, ApiError> {
    host.harness.exchange_rates().await.map(Json).map_err(Into::into)
}

async fn save_model_connection(
    State(host): State<Host>,
    Json(request): Json<ModelConnectionWrite>,
) -> Result<Json<ModelConnection>, ApiError> {
    blocking(move || host.harness.save_model_connection(request))
        .await
        .map(Json)
}

async fn model_credential(
    State(host): State<Host>,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let credential = blocking(move || host.harness.model_connection_credential(&id)).await?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(credential)).into_response())
}

async fn delete_model_connection(
    State(host): State<Host>,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    blocking(move || host.harness.delete_model_connection(&id)).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn stored_credentials(
    State(host): State<Host>,
) -> Result<Json<StoredCredentialPage>, ApiError> {
    blocking(move || host.harness.stored_credentials())
        .await
        .map(|items| Json(StoredCredentialPage { items }))
}

async fn save_stored_credential(
    State(host): State<Host>,
    Path(id): Path<String>,
    Json(request): Json<StoredCredentialWrite>,
) -> Result<Json<StoredCredential>, ApiError> {
    let _update = host.connection_updates.lock().await;
    let key = request.api_key.clone();
    let reference = format!("secret:{id}");
    let harness = host.harness.clone();
    let saved = blocking(move || harness.save_stored_credential(&id, request)).await?;
    if let Some(key) = key {
        let executor = host.executor.clone();
        error::execution_blocking(move || executor.refresh_compute_credential(&reference, &key)).await?;
    }
    Ok(Json(saved))
}

async fn stored_credential_value(
    State(host): State<Host>,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let credential = blocking(move || host.harness.stored_credential_value(&id)).await?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(credential)).into_response())
}

async fn model_catalog(
    State(host): State<Host>,
    Json(model): Json<ModelConfig>,
) -> Result<Response, ApiError> {
    json_response(host.harness.model_catalog(&model).await?).await
}

async fn model_providers() -> Result<Response, ApiError> {
    blocking_json(aros_harness::model_provider_profiles).await
}

async fn discover_models(
    State(host): State<Host>,
    Json(request): Json<ModelDiscoveryRequest>,
) -> Result<Response, ApiError> {
    json_response(host.harness.discover_models(request).await?).await
}
async fn model_metadata(
    State(host): State<Host>,
    Json(request): Json<ModelMetadataRequest>,
) -> Result<Response, ApiError> {
    json_response(host.harness.model_metadata(request).await?).await
}

async fn connection_catalog(
    State(host): State<Host>,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    json_response(host.harness.connection_catalog(&id).await?).await
}

async fn capabilities(State(host): State<Host>) -> Result<Response, ApiError> {
    blocking_json(move || {
        Ok(HostCapabilities {
            job_result_inbox: true,
            model_dependencies: true,
            protocol: SCHEMA_VERSION,
            tools: host.harness.available_tools()?,
            workspace_root: host.executor.workspace().root().to_string_lossy().into(),
            model_providers: supported_providers(),
            workspace_mode: if host.user_id.is_some() {
                WorkspaceMode::Account
            } else {
                WorkspaceMode::Single
            },
            default_scope: host.controls.as_ref().map(|controls| controls.owner().clone()),
            workspace_snapshots: true,
            shared_directories: aros_execution::USER_SHARED_DIRECTORIES
                .iter()
                .map(|name| SharedResearchDirectory {
                    name: (*name).into(),
                    path: (*name).into(),
                })
                .collect(),
            environment_preparation: host.environment_preparer.as_ref().is_some_and(|p| p.available()),
            upload_directory: Some(aros_execution::USER_UPLOAD_DIRECTORY.into()),
            knowledge_workspaces: Some(aros_protocol::KnowledgeWorkspaces {
                buffer: aros_execution::KNOWLEDGE_BUFFER_DIRECTORY.into(),
                filter: aros_execution::KNOWLEDGE_FILTER_DIRECTORY.into(),
            }),
        })
    })
    .await
}
