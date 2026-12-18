use super::{display, input_text, print, ResearchApi, Result};
use clap::Subcommand;
use serde_json::{json, Value};
use std::{fs::File, path::PathBuf};

#[derive(Subcommand)]
pub(super) enum SpiritMemoryCommand {
    /// Read published memory, its configuration and a page of organizing jobs.
    Status {
        session_id: String,
        #[arg(long, default_value_t = 50, value_parser = clap::value_parser!(u64).range(1..=100))]
        limit: u64,
        #[arg(long)]
        before: Option<String>,
    },
    /// Set the target size of future memory publications at the displayed revision.
    Configure {
        session_id: String,
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
        target_tokens: u64,
        #[arg(long)]
        revision: u64,
        #[arg(long)]
        command_id: Option<String>,
    },
    /// Organize new source records using the existing Session model and allowance.
    Request {
        session_id: String,
        /// Request organization before the automatic size trigger is reached.
        #[arg(long)]
        force: bool,
        #[arg(long)]
        command_id: Option<String>,
    },
    Job {
        session_id: String,
        job_id: String,
    },
    /// Save an authored Spirit memory version; this does not call a model.
    Revise {
        session_id: String,
        /// Memory content, or '-' to read standard input.
        content: String,
        #[arg(long)]
        revision: u64,
        #[arg(long)]
        command_id: Option<String>,
    },
    /// Append a correction to an existing organizing task.
    Input {
        session_id: String,
        job_id: String,
        text: String,
        #[arg(long)]
        command_id: Option<String>,
    },
    /// Continue a failed task with its retained observations.
    Retry {
        session_id: String,
        job_id: String,
        #[arg(long)]
        command_id: Option<String>,
    },
    /// Read the frozen source reference returned by a memory job or publication.
    Source {
        session_id: String,
        reference: PathBuf,
        #[arg(long, default_value_t = 0)]
        offset: u64,
        #[arg(long, default_value_t = 65536, value_parser = clap::value_parser!(u64).range(1..=1048576))]
        limit: u64,
    },
}

pub(super) fn run(
    api: &ResearchApi,
    command: SpiritMemoryCommand,
    output_json: bool,
) -> Result<()> {
    let result = match command {
        SpiritMemoryCommand::Status {
            session_id,
            limit,
            before,
        } => {
            let mut query = vec![("limit", limit.to_string())];
            if let Some(before) = before {
                query.push(("before", before));
            }
            api.request(&["sessions", &session_id, "spirit-memory"], &query, None)?
        }
        SpiritMemoryCommand::Configure {
            session_id,
            target_tokens,
            revision,
            command_id,
        } => api.command(
            &["sessions", &session_id, "spirit-memory", "config"],
            json!({"memory_target_tokens": target_tokens, "expected_revision": revision}),
            command_id,
        )?,
        SpiritMemoryCommand::Request {
            session_id,
            force,
            command_id,
        } => api.command(
            &["sessions", &session_id, "spirit-memory"],
            json!({"force": force}),
            command_id,
        )?,
        SpiritMemoryCommand::Job { session_id, job_id } => api.request(
            &["sessions", &session_id, "spirit-memory", "jobs", &job_id],
            &[],
            None,
        )?,
        SpiritMemoryCommand::Revise {
            session_id,
            content,
            revision,
            command_id,
        } => api.command(
            &["sessions", &session_id, "spirit-memory", "revisions"],
            json!({"content":input_text(content)?, "expected_revision":revision}),
            command_id,
        )?,
        SpiritMemoryCommand::Input {
            session_id,
            job_id,
            text,
            command_id,
        } => api.command(
            &[
                "sessions",
                &session_id,
                "spirit-memory",
                "jobs",
                &job_id,
                "input",
            ],
            json!({"text":input_text(text)?}),
            command_id,
        )?,
        SpiritMemoryCommand::Retry {
            session_id,
            job_id,
            command_id,
        } => api.command(
            &[
                "sessions",
                &session_id,
                "spirit-memory",
                "jobs",
                &job_id,
                "retry",
            ],
            json!({}),
            command_id,
        )?,
        SpiritMemoryCommand::Source {
            session_id,
            reference,
            offset,
            limit,
        } => {
            let reference: Value = serde_json::from_reader(File::open(reference)?)?;
            api.request(
                &["sessions", &session_id, "spirit-memory", "source"],
                &[],
                Some(&json!({"ref": reference, "offset": offset, "limit": limit})),
            )?
        }
    };
    print(&result, output_json, |value| {
        if value.is_null() {
            return "No new memory job was admitted; existing source coverage and Session controls are unchanged.".into();
        }
        display::record(
            value,
            &[
                "session_id",
                "configuration",
                "latest",
                "jobs",
                "next_before",
                "revision",
                "content",
                "memory_target_tokens",
                "job_id",
                "status",
                "run_id",
                "run_status",
                "source_cut",
                "published_revision",
                "waiting_reason",
                "error",
                "ref",
                "text",
                "offset",
                "next_offset",
                "total_characters",
            ],
        )
    })
}
