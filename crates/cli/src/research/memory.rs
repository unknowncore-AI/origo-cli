use super::{display, input_text, print, scope, select_model, ResearchApi, Result};
use clap::{Args, Subcommand};
use serde_json::json;
use std::path::PathBuf;

#[derive(Args)]
pub struct MemoryArgs {
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: MemoryCommand,
}
#[derive(Args)]
struct Configuration {
    session_id: String,
    #[arg(long)]
    revision: u64,
    #[arg(long,value_parser=clap::value_parser!(u64).range(1..))]
    dense_interval: Option<u64>,
    #[arg(long,value_parser=clap::value_parser!(u64).range(1..))]
    sparse_interval: Option<u64>,
    #[arg(long,value_parser=clap::value_parser!(u64).range(1..))]
    dense_output_tokens: Option<u64>,
    #[arg(long,value_parser=clap::value_parser!(u64).range(1..))]
    sparse_output_tokens: Option<u64>,
    #[arg(long,value_parser=clap::value_parser!(u64).range(1..))]
    review_output_tokens: Option<u64>,
    /// Select module=connection, e.g. dense=research-model. Other module routes are retained.
    #[arg(long="model",value_parser=scope::pair)]
    models: Vec<(String, String)>,
}
#[derive(Subcommand)]
enum MemoryCommand {
    /// Read and organize the SessionSpirit's continuing research understanding.
    Spirit {
        #[command(subcommand)]
        command: super::spirit_memory::SpiritMemoryCommand,
    },
    Status {
        session_id: String,
    },
    Sources {
        session_id: String,
    },
    /// Enable long memory and wake its owner; eligibility, history and budgets remain service-owned.
    Request(Configuration),
    Configure {
        #[command(flatten)]
        configuration: Configuration,
        #[arg(long,required=true,action=clap::ArgAction::Set)]
        enabled: bool,
    },
    Job {
        session_id: String,
        job_id: String,
    },
    /// Publish authored memory against the exact version returned by status.
    Revise {
        session_id: String,
        /// JSON containing expected_ref and modules (history, evidence, trajectory).
        request_file: PathBuf,
        #[arg(long)]
        command_id: Option<String>,
    },
    /// Add a correction to an existing task without replacing its cached prefix.
    Input {
        session_id: String,
        job_id: String,
        /// Correction text, or '-' for standard input.
        text: String,
        #[arg(long)]
        command_id: Option<String>,
    },
    Control {
        session_id: String,
        job_id: String,
        #[arg(value_parser=["pause","resume","cancel","retry"])]
        action: String,
        #[arg(long)]
        command_id: Option<String>,
    },
}
pub(super) fn run(api: &ResearchApi, args: MemoryArgs) -> Result<()> {
    let value = match args.command {
        MemoryCommand::Spirit { command } => {
            return super::spirit_memory::run(api, command, args.json);
        }
        MemoryCommand::Status { session_id } => {
            api.request(&["sessions", &session_id, "memory"], &[], None)?
        }
        MemoryCommand::Sources { session_id } => {
            return print(
                &api.request(&["sessions", &session_id, "memory-sources"], &[], None)?,
                args.json,
                |v| {
                    display::page(
                        v,
                        &[
                            "source_id",
                            "session_id",
                            "through_step",
                            "through_event",
                            "refs",
                        ],
                    )
                },
            )
        }
        MemoryCommand::Request(configuration) => configure(api, configuration, true)?,
        MemoryCommand::Configure {
            configuration,
            enabled,
        } => configure(api, configuration, enabled)?,
        MemoryCommand::Job { session_id, job_id } => api.request(
            &["sessions", &session_id, "memory", "jobs", &job_id],
            &[],
            None,
        )?,
        MemoryCommand::Revise {
            session_id,
            request_file,
            command_id,
        } => api.command(
            &["sessions", &session_id, "memory", "revisions"],
            serde_json::from_slice(&std::fs::read(request_file)?)?,
            command_id,
        )?,
        MemoryCommand::Input {
            session_id,
            job_id,
            text,
            command_id,
        } => api.command(
            &["sessions", &session_id, "memory", "jobs", &job_id, "input"],
            json!({"text":input_text(text)?}),
            command_id,
        )?,
        MemoryCommand::Control {
            session_id,
            job_id,
            action,
            command_id,
        } => api.command(
            &["sessions", &session_id, "memory", "jobs", &job_id],
            json!({"action":action}),
            command_id,
        )?,
    };
    print(&value, args.json, |v| {
        display::record(
            v,
            &[
                "session_id",
                "configured",
                "enabled",
                "revision",
                "active_job_id",
                "job_id",
                "kind",
                "status",
                "plan",
                "branches",
                "published_memory",
                "ref",
                "modules",
                "error",
            ],
        )
    })
}
fn configure(api: &ResearchApi, args: Configuration, enabled: bool) -> Result<serde_json::Value> {
    let mut body = json!({"expected_revision":args.revision,"enabled":enabled});
    if let Some(value) = args.dense_interval {
        body["dense_interval"] = value.into();
    }
    if let Some(value) = args.sparse_interval {
        body["sparse_interval"] = value.into();
    }
    if !args.models.is_empty()
        || [
            args.dense_output_tokens,
            args.sparse_output_tokens,
            args.review_output_tokens,
        ]
        .into_iter()
        .any(|v| v.is_some())
    {
        let current = api.request(&["sessions", &args.session_id, "memory"], &[], None)?;
        if !args.models.is_empty() {
            let mut models = current["config"]["models"]
                .as_object()
                .cloned()
                .unwrap_or_default();
            for (module, connection) in args.models {
                models.insert(
                    module,
                    serde_json::to_value(
                        select_model(&api.client, &api.base, Some(&connection))?.model,
                    )?,
                );
            }
            body["models"] = models.into();
        }
        let mut limits = current["config"]["output_limits"]
            .as_object()
            .cloned()
            .unwrap_or_default();
        for (key, value) in [
            ("dense", args.dense_output_tokens),
            ("sparse", args.sparse_output_tokens),
            ("review", args.review_output_tokens),
        ] {
            if let Some(value) = value {
                limits.insert(key.into(), value.into());
            }
        }
        if !limits.is_empty() {
            body["output_limits"] = limits.into();
        }
    }
    api.request(&["sessions", &args.session_id, "memory"], &[], Some(&body))
}
