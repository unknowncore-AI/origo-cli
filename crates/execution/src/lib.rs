//! Workspace file operations and durable local process execution.
//!
//! The caller supplies stable execution identities. This crate never advances
//! a research Step, Agent Run, or tool ledger. A previously registered execution
//! is queried, never implicitly repeated, including after supervisor loss.

mod backends;
mod network_connections;
pub use network_connections::{ConnectionTransport, NetworkAdapterConfig, UserConnectionOptions};
mod background;
mod runtime_limit;
mod runtime_lease;
pub use runtime_lease::lease_runtime;
pub use background::{run_background_supervisor, take_over_queued_execution};
mod admission;
pub use admission::PreparedExecution;
#[cfg(windows)]
pub use platform::windows_pause::run_terminal_child;
pub use backends::{BackendConfig, ContainerNetwork, ExecutorOptions, ManagedSsh};
mod compute_targets;
mod connection_guide;
mod remote_files;
pub use remote_files::RemoteWorkspace;
mod directory;
mod environments;
pub use environments::{EnvironmentConfig, EnvironmentConfigExt};
mod filesystem;
pub use filesystem::DirectoryCapture;
mod file_ops;
mod pdf;
mod document;
mod document_worker;
mod knowledge_parse;
mod product_worker;
pub use product_worker::{product_worker_module, ProductPythonConfig};
mod layout_render;
pub use layout_render::FileRenderRequest;
mod git;
mod images;
mod index;
mod purge;
mod job_control;
mod observations;
mod offline;
pub use offline::{lease_offline_execution_state, OfflineExecutionLease};
mod platform;
#[cfg(windows)]
pub use platform::ControlProcessJob;
pub fn spawn_control_process<T, F>(command: std::process::Command, spawn: F) -> std::io::Result<T>
where
    T: Send + 'static,
    F: FnOnce(std::process::Command) -> std::io::Result<T> + Send + 'static,
{
    #[cfg(target_os = "linux")]
    { platform::spawn_control_process(command, spawn) }
    #[cfg(not(target_os = "linux"))]
    { spawn(command) }
}

/// Keep control services out of ordinary PID-based task cleanup. Owned service
/// handles and Job Objects still provide normal shutdown and forced teardown.
pub fn protect_control_process() -> Result<()> {
    #[cfg(windows)]
    platform::protect_current_process()?;
    Ok(())
}
mod process;
mod process_owner;
mod stdio;
pub use stdio::{run_stdio_supervisor, PreparedStdio, StdioGuard};
mod stdio_capture;
pub use stdio_capture::CapturedStdio;
mod policy;
mod process_boundary;
pub use policy::{ExecutionPolicy, FilesystemPolicy, ProcessNetwork};
mod filesystem_access;
pub use filesystem_access::{ensure_filesystem_access, local_filesystem_access, run_filesystem_access_probe};
pub use aros_protocol::{ExternalAccess, FilesystemAccessSupport};
mod process_input;
mod resources;
#[cfg(target_os = "linux")]
pub use resources::native::LocalExecutionReaper;
pub use resources::{
    LocalGpuCapacity, LocalResourceCapacity, LocalResourcePool, LocalResourcePoolConfig, UserEnvironmentResources,
    LocalResourceSnapshot, LocalResourceUsage,
};
mod search;
mod snapshot;
pub use snapshot::SnapshotView;
mod storage;
pub use storage::read_published_file;
mod terminal;
mod terminal_log;
mod terminal_queue;
pub use terminal_queue::TerminalCommandWait;
mod terminal_readiness;
mod write_scope;
#[cfg(windows)]
pub fn run_write_scope_launcher(roots: &[std::path::PathBuf], command: &[std::ffi::OsString]) -> Result<i32> {
    platform::launch_write_scoped(roots, command)
}
#[cfg(windows)]
pub fn run_psec_write_scope_launcher(read_roots: &[std::path::PathBuf], roots: &[std::path::PathBuf], denied_roots: &[std::path::PathBuf], command: &[std::ffi::OsString], terminal: bool) -> Result<i32> {
    platform::launch_psec_write_scoped(read_roots, roots, denied_roots, command, terminal)
}

pub use aros_protocol::{DirectoryPage, FileFindRequest, FileFindResult};
pub use aros_protocol::ImageReadResult;
pub use aros_protocol::{GitDiff, GitLog, GitLogEntry, GitStatus, GitStatusEntry};
pub use aros_protocol::{
    TerminalAttachment, TerminalInputReceipt, TerminalInputRequest, TerminalOutputChunk,
    TerminalRequest, TerminalSize,
};
pub use aros_protocol::{
    WorkspaceSearchIssue, WorkspaceSearchMatch, WorkspaceSearchRequest, WorkspaceSearchResult,
};
pub use filesystem::{
    read_file, read_text_file, workspace_uri,
    DirectoryEntry, DirectoryListing, EntryKind, FileChunk, FileWriteReceipt, TextFileChunk,
    canonical_research_path, Workspace, WorkspaceEntry, WorkspaceUpload, KNOWLEDGE_BUFFER_DIRECTORY,
    KNOWLEDGE_DIRECTORIES, KNOWLEDGE_FILTER_DIRECTORY, SYSTEM_DIRECTORIES,
    USER_SHARED_DIRECTORIES, USER_UPLOAD_DIRECTORY,
};
pub use file_ops::FileCommandOutcome;
pub use git::{MAX_GIT_DIFF_BYTES, MAX_GIT_LOG_ENTRIES, MAX_GIT_STATUS_ENTRIES};
pub use images::{ImageReadLimits, DEFAULT_IMAGE_MAX_DIMENSION, DEFAULT_IMAGE_MAX_OUTPUT_BYTES};
pub use pdf::PdfRendererConfig;
pub use process::{LocalExecutor, OutputChunk, OutputStream};

use thiserror::Error;

pub type Result<T> = std::result::Result<T, ExecutionError>;

#[derive(Debug, Error)]
pub enum ExecutionError {
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("invalid execution record: {0}")]
    Json(#[from] serde_json::Error),
    #[error("workspace-relative path required: {0}")]
    InvalidPath(String),
    #[error("write is outside the Run's filesystem write_scope: {0}")]
    WriteScope(String),
    #[error("execution id must contain 1-128 ASCII letters, digits, hyphens, or underscores")]
    InvalidExecutionId,
    #[error("execution command must contain a program")]
    EmptyCommand,
    #[error("execution {0} already has a different request")]
    ExecutionConflict(String),
    #[error("Parser {0} is still changing owners")]
    ParserBusy(String),
    #[error("execution not found: {0}")]
    NotFound(String),
    #[error("file revision changed: {path}; expected {expected}, found {actual:?}")]
    VersionConflict {
        path: String,
        expected: String,
        actual: Option<String>,
    },
    #[error("file operation conflict: {0}")]
    FileOperationConflict(String),
    #[error("snapshot source changed while reading {path}")]
    SnapshotSourceChanged { path: String },
    #[error("execution {0} has no live supervisor; its process state requires reconciliation")]
    Unsupervised(String),
    #[error("operation not implemented by this platform adapter: {0}")]
    Unsupported(&'static str),
}
