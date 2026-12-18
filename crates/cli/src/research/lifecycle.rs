use super::{display, print, ResearchApi, Result};
use clap::Subcommand;
use serde_json::json;

/// Recoverable removal has its own revision; archive visibility is independent.
#[derive(Subcommand)]
pub enum LifecycleCommand {
    /// Read the current removal revision and affected Session identities.
    Show { id: String },
    /// Move to research trash and request pause; files and history are retained.
    #[command(alias = "trash")]
    Delete {
        id: String,
        #[arg(long)]
        revision: u64,
        #[arg(long)]
        command_id: Option<String>,
    },
    /// Restore from research trash. Research remains paused until explicitly resumed.
    Restore {
        id: String,
        #[arg(long)]
        revision: u64,
        #[arg(long)]
        command_id: Option<String>,
    },
}

pub(super) fn run(
    api: &ResearchApi,
    collection: &str,
    command: LifecycleCommand,
    output_json: bool,
) -> Result<()> {
    let value = match command {
        LifecycleCommand::Show { id } => api.request(&[collection, &id, "lifecycle"], &[], None)?,
        LifecycleCommand::Delete {
            id,
            revision,
            command_id,
        } => api.command(
            &[collection, &id, "lifecycle"],
            json!({"action":"delete","expected_revision":revision}),
            command_id,
        )?,
        LifecycleCommand::Restore {
            id,
            revision,
            command_id,
        } => api.command(
            &[collection, &id, "lifecycle"],
            json!({"action":"restore","expected_revision":revision}),
            command_id,
        )?,
    };
    print(&value, output_json, |value| {
        display::record(
            value,
            &[
                "kind",
                "id",
                "revision",
                "deleted_at",
                "affected_session_ids",
            ],
        )
    })
}
