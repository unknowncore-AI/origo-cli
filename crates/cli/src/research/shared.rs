use super::{display, print, ResearchApi, Result, SharedProjectRoute};
use aros_protocol::{
    SharedProjectMemberUpdate, SharedProjectMembership, SharedProjectPage, SharedProjectRole,
};
use clap::Subcommand;
use serde_json::Value;

#[derive(Subcommand)]
pub(super) enum SharedCommand {
    /// List projects you can access, with their research owner and your role.
    List {
        #[arg(long,default_value_t=100,value_parser=clap::value_parser!(u64).range(1..=500))]
        limit: u64,
        #[arg(long)]
        after: Option<String>,
    },
    /// Read members and the current membership revision.
    Members { owner: String, project: String },
    /// Grant or change a member's role at the displayed membership revision.
    Grant {
        owner: String,
        project: String,
        user: String,
        #[arg(long,value_parser=["viewer","editor"])]
        role: String,
        #[arg(long)]
        revision: u64,
        #[arg(long)]
        command_id: Option<String>,
    },
    /// Remove a member's access, retaining project ownership and research history.
    Revoke {
        owner: String,
        project: String,
        user: String,
        #[arg(long)]
        revision: u64,
        #[arg(long)]
        command_id: Option<String>,
    },
}

pub(super) fn run(api: &ResearchApi, command: SharedCommand, output_json: bool) -> Result<()> {
    match command {
        SharedCommand::List { limit, after } => {
            let mut request = api
                .client
                .get(crate::endpoint(&api.base, &["v1", "shared-projects"])?)
                .query(&[("limit", limit)]);
            if let Some(after) = after {
                request = request.query(&[("after", after)]);
            }
            let page: SharedProjectPage = crate::checked(request.send()?)?.json()?;
            print(&serde_json::to_value(page)?, output_json, |v| {
                display::page(
                    v,
                    &[
                        "title",
                        "owner_user_id",
                        "workspace_id",
                        "project_id",
                        "role",
                        "revision",
                    ],
                )
            })
        }
        SharedCommand::Members { owner, project } => {
            let route = selection(api, owner, project)?;
            let members: SharedProjectMembership = crate::checked(
                api.client
                    .get(route.endpoint(&api.base, &["members"])?)
                    .send()?,
            )?
            .json()?;
            print_members(members, output_json)
        }
        SharedCommand::Grant {
            owner,
            project,
            user,
            role,
            revision,
            command_id,
        } => {
            let role = match role.as_str() {
                "viewer" => SharedProjectRole::Viewer,
                "editor" => SharedProjectRole::Editor,
                _ => return Err("Choose viewer or editor".into()),
            };
            update(
                api,
                selection(api, owner, project)?,
                user,
                Some(role),
                revision,
                command_id,
                output_json,
            )
        }
        SharedCommand::Revoke {
            owner,
            project,
            user,
            revision,
            command_id,
        } => update(
            api,
            selection(api, owner, project)?,
            user,
            None,
            revision,
            command_id,
            output_json,
        ),
    }
}
fn selection(api: &ResearchApi, owner: String, project: String) -> Result<SharedProjectRoute> {
    if api
        .shared
        .as_ref()
        .is_some_and(|selected| selected.owner != owner || selected.project != project)
    {
        return Err("The membership command selects a different shared project".into());
    }
    Ok(SharedProjectRoute {
        owner,
        project,
        session: None,
        area: None,
    })
}
fn update(
    api: &ResearchApi,
    route: SharedProjectRoute,
    user: String,
    role: Option<SharedProjectRole>,
    revision: u64,
    command_id: Option<String>,
    output_json: bool,
) -> Result<()> {
    let command_id = crate::id(command_id);
    let request = SharedProjectMemberUpdate {
        command_id: command_id.clone(),
        expected_revision: revision,
        role,
    };
    let result = (|| {
        let members: SharedProjectMembership = crate::checked(
            api.client
                .put(route.endpoint(&api.base, &["members", &user])?)
                .json(&request)
                .send()?,
        )?
        .json()?;
        print_members(members, output_json)
    })();
    result.map_err(|error: Box<dyn std::error::Error>| {
        format!("{error}\nCommand identity: {command_id}; retain it when retrying the same input.")
            .into()
    })
}
fn print_members(members: SharedProjectMembership, output_json: bool) -> Result<()> {
    print(
        &serde_json::to_value(members)?,
        output_json,
        |value: &Value| {
            format!(
                "{}\n\n{}",
                display::record(
                    value,
                    &["owner_user_id", "workspace_id", "project_id", "revision"]
                ),
                display::page(&value["members"], &["user_id", "role"])
            )
        },
    )
}
