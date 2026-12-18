use super::{print, ResearchApi, Result};
use aros_protocol::{RunContextPolicy, SessionContextPolicy, SessionContextPolicyUpdateRequest};
use clap::Subcommand;

#[derive(Subcommand)]
pub enum ContextPolicyCommand {
    Show {
        session_id: String,
    },
    /// Apply to future Main Runs; --apply-to-running also queues changes for current Runs.
    Set {
        session_id: String,
        #[arg(long, conflicts_with = "clear", required_unless_present = "clear", value_parser=clap::value_parser!(u64).range(1..))]
        target_input_tokens: Option<u64>,
        /// Remove the working target; the model's known capacity still applies.
        #[arg(long)]
        clear: bool,
        #[arg(long)]
        apply_to_running: bool,
        #[arg(long)]
        revision: Option<u64>,
        #[arg(long)]
        command_id: Option<String>,
    },
}

pub(super) fn run(
    api: &ResearchApi,
    command: ContextPolicyCommand,
    output_json: bool,
) -> Result<()> {
    let value = match command {
        ContextPolicyCommand::Show { session_id } => {
            api.request(&["sessions", &session_id, "context-policy"], &[], None)?
        }
        ContextPolicyCommand::Set {
            session_id,
            target_input_tokens,
            clear: _,
            apply_to_running,
            revision,
            command_id,
        } => {
            let command_id = crate::id(command_id);
            let request = SessionContextPolicyUpdateRequest {
                command_id: command_id.clone(),
                context_policy: target_input_tokens.map(|target_input_tokens| RunContextPolicy {
                    target_input_tokens,
                }),
                apply_to_running,
                expected_revision: revision,
            };
            api.command(
                &["sessions", &session_id, "context-policy"],
                serde_json::to_value(request)?,
                Some(command_id),
            )?
        }
    };
    let policy: SessionContextPolicy = serde_json::from_value(value.clone())?;
    print(&value, output_json, |_| {
        let target = policy
            .context_policy
            .as_ref()
            .map(|policy| format!("{} input tokens", policy.target_input_tokens))
            .unwrap_or_else(|| "No working target".into());
        let mut text = format!(
            "{} · revision {}\nWorking context: {}",
            policy.session_id, policy.revision, target
        );
        if let Some(runs) = &policy.updated_runs {
            if !runs.is_empty() {
                text.push_str(&format!("\nQueued updates: {}", runs.join(", ")));
            }
        }
        text
    })
}
