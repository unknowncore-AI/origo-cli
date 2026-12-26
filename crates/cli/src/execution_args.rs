//! Human CLI options translate once into the generated execution contract.
use aros_protocol::{
    ExecutionEnvironmentRef, ExecutionLimits, ExecutionRequest, ExecutionResources,
};
use clap::Args;
use std::collections::BTreeMap;
use std::{
    io::{self, Read},
    path::PathBuf,
};

#[derive(Args)]
pub struct BatchArgs {
    #[command(flatten)]
    execution: RunArgs,
    /// Read UTF-8 input from a local file, or '-' for standard input.
    #[arg(long)]
    stdin_file: Option<PathBuf>,
}

impl BatchArgs {
    pub fn request(self) -> io::Result<ExecutionRequest> {
        let mut request = self.execution.request();
        if let Some(path) = self.stdin_file {
            request.stdin = Some(if path.as_os_str() == "-" {
                let mut text = String::new();
                io::stdin().read_to_string(&mut text)?;
                text
            } else {
                std::fs::read_to_string(path)?
            });
        }
        Ok(request)
    }
}

#[derive(Args, Default)]
pub struct ResourceArgs {
    /// Planned admission resources JSON (cpu_millis, memory_bytes, gpu_count,
    /// gpu_memory_bytes per GPU). These reservations are separate from OS limits.
    #[arg(long, value_parser=parse_resources)]
    pub resources_json: Option<ExecutionResources>,
}
impl ResourceArgs {
    pub fn apply(self, request: &mut ExecutionRequest) {
        if let Some(resources) = self.resources_json {
            request.resources = Some(resources);
        }
    }
}
fn parse_resources(value: &str) -> Result<ExecutionResources, String> {
    serde_json::from_str(value).map_err(|e| format!("invalid ExecutionResources JSON: {e}"))
}
fn parse_limits(value: &str) -> Result<ExecutionLimits, String> {
    serde_json::from_str(value).map_err(|e| format!("invalid ExecutionLimits JSON: {e}"))
}
fn parse_environment(value: &str) -> Result<ExecutionEnvironmentRef, String> {
    serde_json::from_str(value).map_err(|e| format!("invalid ExecutionEnvironmentRef JSON: {e}"))
}
fn parse_env(value: &str) -> Result<(String, String), String> {
    let (name, value) = value
        .split_once('=')
        .ok_or("environment must have NAME=VALUE form")?;
    if name.is_empty() {
        return Err("environment name must not be empty".into());
    }
    Ok((name.into(), value.into()))
}

#[derive(Args)]
pub struct RunArgs {
    /// Stable identity for retries; omitted identities are generated once.
    #[arg(long)]
    execution_id: Option<String>,
    /// Working directory relative to the backend workspace, independent of the CLI directory.
    #[arg(long, default_value = ".")]
    cwd: String,
    /// Choose a location from `exec backends`. Check mounts and remote paths on that backend.
    #[arg(long)]
    backend_id: Option<String>,
    /// Exact reference returned by `exec environments`.
    #[arg(long,value_parser=parse_environment)]
    environment_ref_json: Option<ExecutionEnvironmentRef>,
    /// Workspace-relative root for toolchain caches; defaults to cwd.
    #[arg(long)]
    environment_scope: Option<String>,
    /// Supported native OS restrictions, distinct from planned admission.
    #[arg(long,value_parser=parse_limits)]
    limits_json: Option<ExecutionLimits>,
    #[command(flatten)]
    resources: ResourceArgs,
    #[arg(long)]
    timeout_ms: Option<u64>,
    /// Retained bytes per stream; omitted output is kept completely on disk.
    #[arg(long)]
    max_output_bytes: Option<u64>,
    #[arg(long,value_parser=parse_env)]
    env: Vec<(String, String)>,
    /// Explicit program and argv after --. Use sh -c or another installed shell
    /// explicitly when shell syntax is needed.
    #[arg(last = true, required = true)]
    command: Vec<String>,
}
impl RunArgs {
    pub fn request(self) -> ExecutionRequest {
        let mut request = ExecutionRequest {
            execution_id: self
                .execution_id
                .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string()),
            command: self.command,
            cwd: self.cwd,
            backend_id: self.backend_id,
            environment_ref: self.environment_ref_json,
            environment_scope: self.environment_scope,
            limits: self.limits_json.unwrap_or_default(),
            timeout_ms: self.timeout_ms,
            max_output_bytes: self.max_output_bytes,
            env: self.env.into_iter().collect::<BTreeMap<_, _>>(),
            ..Default::default()
        };
        self.resources.apply(&mut request);
        request
    }
}
