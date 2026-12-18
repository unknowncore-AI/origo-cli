use super::super::{display, input_text, print, scope::ScopeArgs, ResearchApi, Result};
use clap::Subcommand;
use serde_json::json;

#[derive(Subcommand)]
pub(super) enum AgentCommand {
    List {
        #[arg(long)]
        session: Option<String>,
        #[arg(long, default_value_t = 50, value_parser = clap::value_parser!(u64).range(1..=100))]
        limit: u64,
        #[arg(long)]
        before: Option<u64>,
    },
    Show {
        task_id: String,
    },
    Events {
        task_id: String,
        #[arg(long, default_value_t = 0)]
        after: u64,
        #[arg(long, default_value_t = 50, value_parser = clap::value_parser!(u64).range(1..=100))]
        limit: u64,
    },
    Input {
        task_id: String,
        /// New input, or '-' to read standard input.
        text: String,
        #[arg(long)]
        command_id: Option<String>,
    },
    Control {
        task_id: String,
        #[arg(value_parser = ["pause", "resume", "cancel"])]
        action: String,
        #[arg(long)]
        command_id: Option<String>,
    },
    Continue {
        task_id: String,
        /// New work, or '-' to read standard input.
        text: String,
        /// The run_id or planned_run_id returned by show for the current task version.
        #[arg(long)]
        source_run_id: String,
        #[arg(long)]
        command_id: Option<String>,
    },
}

pub(super) fn run(
    api: &ResearchApi,
    command: AgentCommand,
    scope: &ScopeArgs,
    output_json: bool,
) -> Result<()> {
    let value = match command {
        AgentCommand::List {
            session,
            limit,
            before,
        } => {
            let mut query = scope.query(api)?;
            query.extend([("kind", "agent".into()), ("limit", limit.to_string())]);
            if let Some(session) = session {
                query.push(("session_id", session));
            }
            if let Some(before) = before {
                query.push(("before", before.to_string()));
            }
            api.request(&["knowledge", "tasks"], &query, None)?
        }
        AgentCommand::Show { task_id } => {
            api.request(&["knowledge", "tasks", &task_id], &scope.query(api)?, None)?
        }
        AgentCommand::Events {
            task_id,
            after,
            limit,
        } => {
            let mut query = scope.query(api)?;
            query.extend([("after", after.to_string()), ("limit", limit.to_string())]);
            api.request(&["knowledge", "tasks", &task_id, "events"], &query, None)?
        }
        AgentCommand::Input {
            task_id,
            text,
            command_id,
        } => {
            let mut body = json!({"text":input_text(text)?});
            scope.add_to_body(api, &mut body)?;
            api.command(&["knowledge", "tasks", &task_id, "input"], body, command_id)?
        }
        AgentCommand::Control {
            task_id,
            action,
            command_id,
        } => {
            let mut body = json!({"action":action});
            scope.add_to_body(api, &mut body)?;
            api.command(
                &["knowledge", "tasks", &task_id, "control"],
                body,
                command_id,
            )?
        }
        AgentCommand::Continue {
            task_id,
            text,
            source_run_id,
            command_id,
        } => {
            let mut body = json!({"text":input_text(text)?, "source_run_id":source_run_id});
            scope.add_to_body(api, &mut body)?;
            api.command(
                &["knowledge", "tasks", &task_id, "continue"],
                body,
                command_id,
            )?
        }
    };
    print(&value, output_json, |value| {
        let fields = &[
            "task_id",
            "run_id",
            "planned_run_id",
            "native_created",
            "session_id",
            "loop_id",
            "status",
            "waiting_reason",
            "result_ref",
            "pending_input_count",
            "continuation",
            "sequence",
            "kind",
            "payload",
        ];
        if value.get("items").is_some() {
            display::page(value, fields)
        } else {
            display::record(value, fields)
        }
    })
}
