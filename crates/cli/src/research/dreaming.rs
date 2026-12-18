use super::{
    display, input_text, print, scope::ScopeArgs, select_model, ResearchApi, Result, Value,
};
use clap::{Args, Subcommand};
use serde_json::json;
use std::path::PathBuf;

#[derive(Args)]
pub struct DreamingArgs {
    #[command(flatten)]
    scope: ScopeArgs,
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: DreamingCommand,
}
#[derive(Subcommand)]
enum DreamingCommand {
    List {
        #[arg(long)]
        status: Option<String>,
        #[arg(long)]
        before: Option<u64>,
        #[arg(long,default_value_t=50,value_parser=clap::value_parser!(u64).range(1..=200))]
        limit: u64,
    },
    Show {
        job_id: String,
    },
    Plan,
    Mind,
    /// Configure automatic admission against an existing shared budget group.
    Configure {
        #[arg(long)]
        revision: u64,
        #[arg(long,required=true,action=clap::ArgAction::Set)]
        enabled: bool,
        #[arg(long)]
        connection: Option<String>,
        #[arg(long)]
        budget_group: Option<String>,
        #[arg(long,value_parser=clap::value_parser!(u64).range(1..))]
        max_turns: Option<u64>,
        #[arg(long,value_parser=clap::value_parser!(u64).range(1..))]
        max_total_tokens: Option<u64>,
        #[arg(long,value_parser=clap::value_parser!(u64).range(1..=128))]
        batch_size: Option<u64>,
        #[arg(long)]
        directory: Option<String>,
    },
    /// Submit one Dreaming job over committed source cuts, without opening research Sessions.
    Run {
        question: String,
        #[arg(long)]
        topic: String,
        #[arg(long)]
        connection: Option<String>,
        #[arg(
            long = "session",
            required_unless_present = "cuts_file",
            conflicts_with = "cuts_file"
        )]
        sessions: Vec<String>,
        /// JSON source-cut array returned by `memory sources`; exact versions are retained.
        #[arg(long, required_unless_present = "sessions")]
        cuts_file: Option<PathBuf>,
        #[arg(long,value_parser=clap::value_parser!(u64).range(1..))]
        max_turns: Option<u64>,
        #[arg(long,value_parser=clap::value_parser!(u64).range(1..))]
        max_total_tokens: Option<u64>,
        #[arg(long)]
        budget_group: Option<String>,
        #[arg(long = "tool")]
        tools: Vec<String>,
        #[arg(long, default_value = ".")]
        directory: String,
        #[arg(long)]
        job_id: Option<String>,
    },
    Control {
        job_id: String,
        #[arg(value_parser=["pause","resume","cancel"])]
        action: String,
        #[arg(long)]
        command_id: Option<String>,
    },
    Message {
        job_id: String,
        text: String,
        #[arg(long)]
        command_id: Option<String>,
    },
    /// Revise a published Dreaming job under the scope's existing configuration.
    Refine {
        job_id: String,
        /// Feedback text, or '-' to read standard input.
        feedback: String,
        #[arg(long)]
        command_id: Option<String>,
    },
}
pub(super) fn run(api: &ResearchApi, args: DreamingArgs) -> Result<()> {
    let value = match args.command {
        DreamingCommand::Show { job_id } => api.request(&["dreaming", &job_id], &[], None)?,
        DreamingCommand::List {
            status,
            before,
            limit,
        } => {
            let mut query = args.scope.query(api)?;
            query.push(("limit", limit.to_string()));
            if let Some(before) = before {
                query.push(("before", before.to_string()));
            }
            if let Some(status) = status {
                query.push(("status", status));
            }
            return print(&api.request(&["dreaming"], &query, None)?, args.json, |v| {
                display::page(
                    v,
                    &[
                        "job_id",
                        "topic",
                        "status",
                        "question",
                        "source_count",
                        "error",
                    ],
                )
            });
        }
        DreamingCommand::Plan => {
            api.request(&["dreaming", "plans"], &args.scope.query(api)?, None)?
        }
        DreamingCommand::Mind => {
            api.request(&["dreaming", "mind"], &args.scope.query(api)?, None)?
        }
        DreamingCommand::Configure {
            revision,
            enabled,
            connection,
            budget_group,
            max_turns,
            max_total_tokens,
            batch_size,
            directory,
        } => {
            let scope = args.scope.resolve(api)?;
            let current =
                api.request(&["dreaming", "plans"], &super::scope::query(&scope), None)?;
            let mut body = json!({"scope":scope,"enabled":enabled,"expected_revision":revision});
            if connection.is_some() || (enabled && current["config"]["model"].is_null()) {
                body["model"] = serde_json::to_value(
                    select_model(&api.client, &api.base, connection.as_deref())?.model,
                )?;
            }
            if let Some(group) = budget_group {
                body["budget_group_id"] = group.into();
            }
            if max_turns.is_some() || max_total_tokens.is_some() {
                let mut budget = current["config"]["budget"]
                    .as_object()
                    .cloned()
                    .unwrap_or_default();
                if let Some(turns) = max_turns {
                    budget.insert("max_turns".into(), turns.into());
                }
                if let Some(tokens) = max_total_tokens {
                    budget.insert("max_total_tokens".into(), tokens.into());
                }
                body["budget"] = budget.into();
            }
            if let Some(size) = batch_size {
                body["batch_size"] = size.into();
            }
            if let Some(path) = directory {
                body["working_directory"] = path.into();
            }
            api.request(&["dreaming", "plans"], &[], Some(&body))?
        }
        DreamingCommand::Run {
            question,
            topic,
            connection,
            sessions,
            cuts_file,
            max_turns,
            max_total_tokens,
            budget_group,
            tools,
            directory,
            job_id,
        } => {
            let mut cuts = Vec::<Value>::new();
            if let Some(path) = cuts_file {
                cuts = serde_json::from_reader(std::fs::File::open(path)?)?;
            } else {
                for session in sessions {
                    let batch =
                        api.request(&["sessions", &session, "memory-sources"], &[], None)?;
                    cuts.extend(
                        batch
                            .as_array()
                            .ok_or("Memory sources must be a source-cut array")?
                            .iter()
                            .cloned(),
                    );
                }
            }
            if cuts.is_empty() {
                return Err("No committed source cuts are available for this Dreaming job".into());
            }
            let scope = args.scope.resolve(api)?;
            let capabilities = api.capabilities()?;
            let selected_tools = if tools.is_empty() {
                capabilities.tools.clone()
            } else {
                let mut selected = Vec::new();
                for name in tools {
                    selected.push(
                        capabilities
                            .tools
                            .iter()
                            .find(|t| t.name == name)
                            .ok_or_else(|| format!("Unknown configured tool {name}"))?
                            .clone(),
                    );
                }
                selected
            };
            let job_id = crate::id(job_id);
            let mut budget = json!({});
            if let Some(turns) = max_turns {
                budget["max_turns"] = turns.into();
            }
            if let Some(tokens) = max_total_tokens {
                budget["max_total_tokens"] = tokens.into();
            }
            let mut body = json!({"job_id":job_id,"scope":scope,"topic":input_text(topic)?,"question":input_text(question)?,"source_cuts":cuts,"model":select_model(&api.client,&api.base,connection.as_deref())?.model,"tools":selected_tools,"budget":budget,"workspace_root":capabilities.workspace_root,"working_directory":directory});
            if let Some(group) = budget_group {
                body["budget_group_id"] = group.into();
            }
            api.request(&["dreaming"],&[],Some(&body)).map_err(|e|format!("{e}\nDreaming job identity: {job_id}; retain it when retrying the same source cuts and configuration."))?
        }
        DreamingCommand::Control {
            job_id,
            action,
            command_id,
        } => api.command(
            &["dreaming", &job_id, "control"],
            json!({"action":action}),
            command_id,
        )?,
        DreamingCommand::Message {
            job_id,
            text,
            command_id,
        } => {
            let command_id = crate::id(command_id);
            let body = json!({"message":{"message_id":format!("human-{command_id}"),"role":"user","content":[{"type":"text","text":input_text(text)?}]}});
            api.command(&["dreaming", &job_id, "input"], body, Some(command_id))?
        }
        DreamingCommand::Refine {
            job_id,
            feedback,
            command_id,
        } => api.command(
            &["dreaming", &job_id, "refine"],
            json!({"feedback":input_text(feedback)?}),
            command_id,
        )?,
    };
    print(&value, args.json, |v| {
        display::record(
            v,
            &[
                "job_id",
                "topic",
                "status",
                "question",
                "enabled",
                "revision",
                "source_cursor",
                "through_source",
                "last_job",
                "active_job",
                "text",
                "draft",
                "publication_ref",
                "error",
            ],
        )
    })
}
