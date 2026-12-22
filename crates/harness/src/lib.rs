//! Durable Run/Turn and model/tool continuity. Research Loop/Step state belongs
//! to the research caller; completing a Run does not complete a research goal.
mod budgets;
mod commands;
mod completion;
mod connections;
mod context_policy;
mod context_pressure;
mod continuation;
mod costs;
mod domain_control;
mod drive_io;
mod driver;
mod environment_tools;
mod embeddings;
mod error;
mod execution_output;
mod file_ops;
mod file_tools;
mod finalization;
mod git_tools;
mod import;
mod job_inbox;
mod job_observations;
mod job_tools;
mod jobs;
mod mcp_tools;
mod model;
mod model_attempts;
mod model_defaults;
mod model_dependencies;
mod output_continuation;
mod output_text;
mod provider_profiles;
mod purge;
mod reconciliation;
mod recovery;
mod remote_tool;
mod run_index;
mod runtime_observation;
mod scheduling;
mod scope_paths;
mod usage_scope;
mod store;
mod stream_writer;
mod tools;
mod work_statistics;

pub use aros_mcp;
pub use aros_storage::StoreConfig as HarnessStoreConfig;
pub use error::{HarnessError, Result};
pub use costs::reference::ReferenceCostInput;
pub use model::supported_providers;
pub use provider_profiles::model_provider_profiles;
pub use scheduling::HarnessOptions;
pub use store::migration::HarnessMigrationReceipt;
pub use store::content_index::preparation::ContentIndexProgress;
pub use tools::builtin_tools;

use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, OnceLock};

use aros_execution::LocalExecutor;

use commands::{check_revision, existing_command, record_command, validate_id};
use model::ModelClient;
use store::Store;

/// The host binds its installed preparation program; execution still owns the
/// resulting background process, resources, output and durable receipt.
pub type EnvironmentPreparer = dyn Fn(
        aros_protocol::EnvironmentPrepareRequest,
    ) -> aros_execution::Result<aros_protocol::ExecutionRequest>
    + Send
    + Sync;

/// A caller can keep its service lifecycle informed while an existing ledger
/// is upgraded. Successful completion is reported only after the schema commits.
pub type MigrationObserver =
    dyn Fn(Option<aros_protocol::ServiceMigration>) -> Result<()> + Send + Sync;

#[derive(Clone)]
pub struct Harness {
    inner: Arc<Inner>,
}

struct Inner {
    store: Store,
    executor: Arc<LocalExecutor>,
    model: ModelClient,
    driving: Mutex<HashSet<String>>,
    embedding_operations: embeddings::OperationLocks,
    settlements: budgets::Settlements,
    driver_finished: tokio::sync::Notify,
    shutting_down: AtomicBool,
    scheduler: scheduling::Scheduler,
    job_observations: Arc<job_observations::Observations>,
    connections: Arc<connections::Connections>,
    mcp: Arc<aros_mcp::McpRegistry>,
    environment_preparer: OnceLock<Arc<EnvironmentPreparer>>,
}

impl Harness {
    pub fn bind_environment_preparer(&self, preparer: Arc<EnvironmentPreparer>) -> Result<()> {
        self.inner.environment_preparer.set(preparer).map_err(|_| {
            HarnessError::Configuration("environment preparer is already configured".into())
        })
    }
    /// Bind before driving Runs when several user domains share one server.
    /// Each domain keeps its user lane; only the overall admission pool is shared.
    pub fn set_user_model_concurrency(&self, user: &str, limit: usize) -> Result<()> {
        self.inner.scheduler.set_user_limit(user, limit)
    }
    pub fn bind_model_admission(&self, semaphore: Arc<tokio::sync::Semaphore>) -> Result<()> {
        self.inner.scheduler.bind_global(semaphore)
    }
    /// Open a single-owner SQLite Harness. Clones share the owner and may be
    /// called concurrently by host commands, event readers and Run workers.
    pub fn open(path: impl AsRef<Path>, executor: Arc<LocalExecutor>) -> Result<Self> {
        Self::open_with_options(path, executor, HarnessOptions::default())
    }

    pub fn open_with_options(
        path: impl AsRef<Path>,
        executor: Arc<LocalExecutor>,
        options: HarnessOptions,
    ) -> Result<Self> {
        Self::open_with_storage(path, executor, options, HarnessStoreConfig::default())
    }

    /// PostgreSQL stores this domain's durable ledger; execution, credentials and
    /// MCP state retain their local paths. Only one owner may dispatch a namespace.
    pub fn open_with_storage(
        path: impl AsRef<Path>,
        executor: Arc<LocalExecutor>,
        options: HarnessOptions,
        storage: HarnessStoreConfig,
    ) -> Result<Self> {
        Self::open_with_storage_and_migration_observer(path, executor, options, storage, None)
    }

    pub fn open_with_storage_and_migration_observer(
        path: impl AsRef<Path>,
        executor: Arc<LocalExecutor>,
        options: HarnessOptions,
        storage: HarnessStoreConfig,
        migration_observer: Option<&MigrationObserver>,
    ) -> Result<Self> {
        Self::open_with_connection_policy(path, executor, options, storage, migration_observer, aros_mcp::ConnectionPolicy::default())
    }

    pub fn open_with_connection_policy(
        path: impl AsRef<Path>,
        executor: Arc<LocalExecutor>,
        options: HarnessOptions,
        storage: HarnessStoreConfig,
        migration_observer: Option<&MigrationObserver>,
        policy: aros_mcp::ConnectionPolicy,
    ) -> Result<Self> {
        let execution_id = executor
            .identity()
            .map_err(|error| HarnessError::Execution(error.to_string()))?;
        let store = Store::open_with_storage(
            path.as_ref(), &storage, Some(&execution_id), migration_observer,
        )?;
        let connections = Arc::new(connections::Connections::open_with_policy(
            &path.as_ref().with_extension("credentials"),
            policy.clone(),
        )?);
        let resolver = connections.clone();
        let mcp_resolver = connections.clone();
        let process_executor = executor.clone();
        let prepare: aros_mcp::ProcessPreparer = Arc::new(move |argv, cwd, env| {
            process_executor.prepare_stdio(argv, cwd, env)
                .map_err(|error| aros_mcp::McpError::Configuration(error.to_string()))
        });
        let mcp = Arc::new(
            aros_mcp::McpRegistry::open_with_policy(
                path.as_ref().with_extension("mcp.sqlite"),
                executor.workspace().root(),
                Arc::new(move |reference| {
                    mcp_resolver
                        .resolve(reference)
                        .map_err(|error| aros_mcp::McpError::Configuration(error.to_string()))
                }),
                policy.clone(),
                prepare.clone(),
            )
            .map_err(mcp_tools::error)?,
        );
        let model = ModelClient::with_connection_policy(policy, prepare, executor.workspace().root().to_owned())?
            .with_credential_resolver(Arc::new(move |reference, model| {
                resolver.resolve_model(reference, model)
            }));
        let harness = Self {
            inner: Arc::new(Inner {
                store,
                executor,
                model,
                driving: Mutex::new(HashSet::new()),
                embedding_operations: Default::default(),
                settlements: Default::default(),
                driver_finished: tokio::sync::Notify::new(),
                job_observations: Arc::default(),
                shutting_down: AtomicBool::new(false),
                scheduler: scheduling::Scheduler::new(options)?,
                connections,
                mcp,
                environment_preparer: OnceLock::new(),
            }),
        };
        embeddings::recover(&harness)?;
        harness.recover()?;
        Ok(harness)
    }
}
