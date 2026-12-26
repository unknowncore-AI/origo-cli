use aros_execution::{ExecutionPolicy, ExecutorOptions, FilesystemPolicy, LocalExecutor};
use aros_protocol::ExternalAccess;
use aros_harness::{Harness, HarnessOptions};
use aros_host::Host;
use clap::Parser;
use std::{net::SocketAddr, path::PathBuf, sync::Arc, time::Instant};

mod startup;

#[derive(Parser)]
#[command(
    display_name = "Qiushi Engine CLI",
    about = "Local control host for Qiushi Engine CLI",
    version
)]
struct Args {
    #[arg(long, default_value = "127.0.0.1:8780")]
    listen: SocketAddr,
    /// Browser-facing origin used for MCP authorization redirects.
    #[arg(long, env = "AROS_PUBLIC_ORIGIN")]
    public_origin: Option<String>,
    /// Identity supplied by the local service supervisor.
    #[arg(long, env = "AROS_INSTANCE_ID")]
    instance_id: Option<String>,
    /// Persistent host state, separate from research files.
    #[arg(long, env = "AROS_DATA_DIR")]
    data_dir: PathBuf,
    /// Research workspace used by this host instance.
    #[arg(long, env = "AROS_WORKSPACE")]
    workspace: PathBuf,
    #[arg(long)]
    external_access: Option<ExternalAccess>,
    #[arg(long)]
    control_state_root: Option<PathBuf>,
    #[arg(long)]
    software_read_root: Vec<PathBuf>,
    #[arg(long)]
    filesystem_access_support: bool,
    /// Local Python research service; the host forwards /v1/research without owning domain state.
    #[arg(long, env = "AROS_RESEARCH_URL")]
    research_url: Option<String>,
    /// Same Universe directory used by the research service; enables explicit asset exchange.
    #[arg(long, env = "AROS_UNIVERSE_ROOT")]
    universe_root: Option<PathBuf>,
    /// Simultaneous model attempts across all Runs.
    #[arg(long, default_value_t = HarnessOptions::default().concurrent_models)]
    model_concurrency: usize,
    /// Optional account limit across sessions. Defaults to the Host capacity.
    #[arg(long)]
    user_model_concurrency: Option<usize>,
    /// Simultaneous TTCS model requests in each research session.
    #[arg(long, env = "AROS_SESSION_TTCS_MODEL_CONCURRENCY",
        default_value_t = HarnessOptions::default().concurrent_ttcs_models_per_session)]
    session_ttcs_model_concurrency: usize,
    #[arg(long, env = "AROS_USER_ID", default_value = "local")]
    user_id: String,
    #[arg(long, env = "AROS_WORKSPACE_ID", default_value = "default")]
    workspace_id: String,
    /// Shared local execution pool configuration (CPU, memory and GPU reservations).
    #[arg(long, env = "AROS_EXECUTION_RESOURCES")]
    execution_resources: Option<PathBuf>,
    /// JSON array of installed external CLI profiles.
    #[arg(long, env = "AROS_LOOP_PROFILES")]
    loop_profiles: Option<PathBuf>,
}

fn private_paths(args: &Args) -> std::io::Result<Vec<PathBuf>> {
    let Some(root) = &args.control_state_root else {
        return Ok(vec![args.data_dir.clone()]);
    };
    if !matches!(args.external_access, Some(ExternalAccess::None | ExternalAccess::Read))
        || args.data_dir != root.join("host")
        || args.workspace == *root
        || !args.workspace.starts_with(root)
    {
        return Ok(vec![root.clone()]);
    }

    // The CLI keeps the workspace beside its control directories by default.
    // Bind all four, including those created lazily by the worker and client.
    aros_state_layout::CONTROL_DIRECTORIES
        .into_iter()
        .map(|name| {
            let path = root.join(name);
            std::fs::create_dir_all(&path)?;
            Ok(path)
        })
        .collect()
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();
    if args.filesystem_access_support {
        println!("{}", serde_json::to_string(&aros_execution::local_filesystem_access())?);
        return Ok(());
    }
    if let Some(access @ (ExternalAccess::None | ExternalAccess::Read)) = args.external_access {
        aros_execution::ensure_filesystem_access(access)?;
    }
    aros_execution::protect_control_process()?;
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    if !args.listen.ip().is_loopback() {
        return Err("This local host binds loopback; remote access requires an authenticated deployment gateway".into());
    }
    let control = startup::Control::from_environment(args.instance_id.as_deref())?;
    let started = Instant::now();
    tracing::info!(
        instance_id = args.instance_id.as_deref().unwrap_or("standalone"),
        process_id = std::process::id(),
        phase = "execution",
        "Preparing local Host"
    );
    aros_state_layout::ensure_control_state_available(&args.data_dir)?;
    std::fs::create_dir_all(&args.data_dir)?;
    let private_paths = private_paths(&args)?;
    let mut filesystem = args.external_access.map(FilesystemPolicy::from).unwrap_or_default();
    if let FilesystemPolicy::Restricted { read_only, .. } = &mut filesystem {
        read_only.extend(args.software_read_root);
    }
    // Opening the executor restores its saved pool under a shared lock.
    // Resolve idle capacity before we acquire that lock ourselves.
    tracing::info!(phase = "resources", elapsed_ms = started.elapsed().as_millis(), "Preparing local Host");
    let resources: aros_execution::LocalResourcePoolConfig = match args.execution_resources {
        Some(path) => serde_json::from_slice(&std::fs::read(path)?)?,
        None => aros_execution::LocalResourcePoolConfig::default(),
    };
    let shared = resources.state_root.is_some();
    let pool = Arc::new(aros_execution::LocalResourcePool::open(
        args.data_dir.join("execution-resources"),
        resources,
    )?);
    let executor = Arc::new(LocalExecutor::open_with_options(
        &args.workspace,
        args.data_dir.join("execution"),
        ExecutorOptions {
            policy: ExecutionPolicy {
                filesystem,
                private_paths,
                ..Default::default()
            },
            ..Default::default()
        },
    )?);
    executor.workspace().initialize_user_research_space()?;
    if shared {
        executor.bind_local_resources(pool, &args.user_id)?;
    } else {
        executor.bind_personal_local_resources(pool, &args.user_id, &args.data_dir)?;
    }
    tracing::info!(phase = "harness", elapsed_ms = started.elapsed().as_millis(), "Preparing local Host");
    let migration_observer = move |migration| match &control {
        Some(control) => control.migration(migration),
        None => Ok(()),
    };
    let harness = Harness::open_with_storage_and_migration_observer(
        args.data_dir.join("harness.sqlite"),
        executor.clone(),
        HarnessOptions {
            concurrent_models: args.model_concurrency,
            concurrent_models_per_user: args.user_model_concurrency.unwrap_or(args.model_concurrency),
            concurrent_ttcs_models_per_session: args.session_ttcs_model_concurrency,
        },
        Default::default(),
        Some(&migration_observer),
    )?;
    let mut host = Host::new(harness, executor.clone());
    if let Some(config) = aros_execution::PdfRendererConfig::from_environment() {
        tracing::info!(phase = "research_python", elapsed_ms = started.elapsed().as_millis(), "Preparing local Host");
        host = host
            .with_pdf_renderer(config.clone())?
            .with_environment_preparer(config)?;
    }
    tokio::task::spawn_blocking(move || {
        if let Err(error) = executor.refresh_local_software() {
            tracing::warn!(%error, "Local software discovery could not publish its observations");
        }
    });
    if let Some(id) = args.instance_id {
        host = host.with_instance_id(id);
    }
    if let Some(url) = args.research_url {
        host = host
            .with_research_url(&url)
            .map_err(std::io::Error::other)?;
    }
    let profiles = match args.loop_profiles {
        Some(path) => serde_json::from_slice(&std::fs::read(path)?)?,
        None => Vec::new(),
    };
    let scope = aros_protocol::Scope {
        user_id: args.user_id,
        workspace_id: args.workspace_id,
        project_id: None,
    };
    if let Some(root) = args.universe_root {
        tracing::info!(phase = "universe", elapsed_ms = started.elapsed().as_millis(), "Preparing local Host");
        host = host
            .with_universe(root, scope.clone())
            .map_err(std::io::Error::other)?;
    }
    tracing::info!(phase = "controls", elapsed_ms = started.elapsed().as_millis(), "Preparing local Host");
    host = host.with_controls(args.data_dir.join("control.sqlite"), scope, profiles)?;
    tracing::info!(phase = "listener", elapsed_ms = started.elapsed().as_millis(), "Preparing local Host");
    let listener = tokio::net::TcpListener::bind(args.listen).await?;
    let origin = args.public_origin.unwrap_or_else(|| {
        format!(
            "http://{}",
            listener.local_addr().expect("bound listener address")
        )
    });
    host = host
        .with_mcp_oauth_public_origin(&origin)
        .map_err(std::io::Error::other)?;
    tracing::info!(phase = "recovery", elapsed_ms = started.elapsed().as_millis(), "Preparing local Host");
    let recovered = host.recover().await.map_err(std::io::Error::other)?;
    tracing::info!(address = %listener.local_addr()?, recovered, elapsed_ms = started.elapsed().as_millis(), "Qiushi Engine CLI host ready");
    let shutdown = host.clone();
    axum::serve(listener, host.router())
        .with_graceful_shutdown(async move {
            if let Err(error) = shutdown_signal().await {
                tracing::error!(%error,"Shutdown signal listener failed");
            }
            shutdown.close_events();
            tracing::info!("Finishing active calls and saving continuation points");
            if let Err(error) = shutdown.shutdown().await {
                tracing::error!(error = %error, "Could not finish host shutdown");
            }
        })
        .await?;
    Ok(())
}

async fn shutdown_signal() -> std::io::Result<()> {
    #[cfg(windows)]
    {
        let mut interrupt = tokio::signal::windows::ctrl_break()?;
        tokio::select! {result=tokio::signal::ctrl_c()=>result,_=interrupt.recv()=>Ok(())}
    }
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! { result=tokio::signal::ctrl_c()=>result, _=terminate.recv()=>Ok(()) }
    }
    #[cfg(not(any(unix, windows)))]
    {
        tokio::signal::ctrl_c().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_workspace_is_a_sibling_of_private_state() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("data");
        let mut args = Args::parse_from([
            "aros-host", "--data-dir", "host", "--workspace", "workspace",
            "--external-access", "none",
        ]);
        args.data_dir = root.join("host");
        args.control_state_root = Some(root.clone());
        args.workspace = root.join("workspace");
        for access in [ExternalAccess::None, ExternalAccess::Read] {
            args.external_access = Some(access);
            let dirs = private_paths(&args).unwrap();
            assert_eq!(dirs, ["host", "research", "client", "service"].map(|name| root.join(name)));
            assert!(dirs.iter().all(|dir| dir.is_dir()));
        }
        args.workspace = home.path().join("project");
        assert_eq!(private_paths(&args).unwrap(), [root]);
    }
}
