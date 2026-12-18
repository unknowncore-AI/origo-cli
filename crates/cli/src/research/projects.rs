use super::{
    display, input_text,
    lifecycle::{self, LifecycleCommand},
    print,
    scope::{self, ScopeArgs},
    shared::{self, SharedCommand},
    ResearchApi, Result,
};
use clap::{Args, Subcommand};
use serde_json::json;

#[derive(Args)]
pub struct ProjectArgs {
    #[command(flatten)]
    scope: ScopeArgs,
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: ProjectCommand,
}
#[derive(Subcommand)]
enum ProjectCommand {
    /// Discover shared projects and manage their human membership.
    Shared {
        #[command(subcommand)]
        command: SharedCommand,
    },
    /// Inspect, move a project and its Sessions to trash, or restore that batch.
    Lifecycle {
        #[command(subcommand)]
        command: LifecycleCommand,
    },
    List {
        #[arg(long,default_value="active",value_parser=["active","deleted","all"])]
        life: String,
        #[arg(long,default_value_t=100,value_parser=clap::value_parser!(u64).range(1..=500))]
        limit: u64,
        #[arg(long)]
        after: Option<String>,
    },
    Show {
        project_id: String,
    },
    Create {
        title: String,
        #[arg(long, default_value = "")]
        purpose: String,
        #[arg(long)]
        project_id: Option<String>,
        #[arg(long)]
        command_id: Option<String>,
    },
    /// Edit fields at the revision shown by `project show`; omitted fields are retained.
    Edit {
        project_id: String,
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        purpose: Option<String>,
        #[arg(long)]
        revision: u64,
        #[arg(long)]
        command_id: Option<String>,
    },
}
pub(super) fn run(api: &ResearchApi, args: ProjectArgs) -> Result<()> {
    let value = match args.command {
        ProjectCommand::Shared { command } => return shared::run(api, command, args.json),
        ProjectCommand::Lifecycle { command } => {
            return lifecycle::run(api, "projects", command, args.json)
        }
        ProjectCommand::List { limit, after, life } => {
            if api.shared.is_some() {
                return Err("Use `project shared list` to discover accessible projects, or `project show ID` within the selected shared project".into());
            }
            let mut query = args.scope.query(api)?;
            query.push(("life", life));
            query.push(("limit", limit.to_string()));
            if let Some(after) = after {
                query.push(("after", after));
            }
            return print(&api.request(&["projects"], &query, None)?, args.json, |v| {
                display::page(v, &["id", "title", "purpose", "revision"])
            });
        }
        ProjectCommand::Show { project_id } => {
            api.request(&["projects", &project_id], &[], None)?
        }
        ProjectCommand::Create {
            title,
            purpose,
            project_id,
            command_id,
        } => {
            if api.shared.is_some() {
                return Err(
                    "Create a new project in your personal scope, then grant its members access"
                        .into(),
                );
            }
            let mut body = json!({"scope":args.scope.resolve(api)?,"title":input_text(title)?,"purpose":purpose,"expected_revision":0});
            if let Some(id) = project_id {
                body["project_id"] = id.into();
            }
            api.command(&["projects"], body, command_id)?
        }
        ProjectCommand::Edit {
            project_id,
            title,
            purpose,
            revision,
            command_id,
        } => {
            if title.is_none() && purpose.is_none() {
                return Err("Choose --title or --purpose to edit".into());
            }
            let old = api.request(&["projects", &project_id], &[], None)?;
            let mut body = json!({"scope":scope::from_record(&old)?,"title":old["title"],"purpose":old["purpose"],"expected_revision":revision});
            if let Some(title) = title {
                body["title"] = input_text(title)?.into();
            }
            if let Some(purpose) = purpose {
                body["purpose"] = purpose.into();
            }
            api.command(&["projects", &project_id], body, command_id)?
        }
    };
    print(&value, args.json, |v| {
        display::record(v, &["id", "title", "purpose", "revision"])
    })
}
