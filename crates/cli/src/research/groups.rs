use super::{
    display, input_text, print,
    scope::{self, ScopeArgs},
    ResearchApi, Result, Value,
};
use clap::{Args, Subcommand};
use serde_json::json;
use std::collections::BTreeMap;

#[derive(Args)]
pub struct GroupArgs {
    #[command(flatten)]
    scope: ScopeArgs,
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: GroupCommand,
}
#[derive(Args, Default)]
struct Arrangement {
    #[arg(long)]
    shared_materials: Option<String>,
    #[arg(long)]
    exchange_points: Option<String>,
    #[arg(long)]
    synthesis: Option<String>,
}
impl Arrangement {
    fn apply(self, value: &mut Value) {
        for (key, text) in [
            ("materials", self.shared_materials),
            ("exchanges", self.exchange_points),
            ("synthesis", self.synthesis),
        ] {
            if let Some(text) = text {
                value[key] = text.into();
            }
        }
    }
}
#[derive(Subcommand)]
enum GroupCommand {
    List {
        #[arg(long,default_value_t=100,value_parser=clap::value_parser!(u64).range(1..=500))]
        limit: u64,
        #[arg(long)]
        after: Option<String>,
    },
    Show {
        group_id: String,
        #[arg(long)]
        revision: Option<u64>,
    },
    /// Define each Session's contribution; repeat --member SESSION=CONTRIBUTION.
    Create {
        title: String,
        #[arg(long)]
        question: String,
        #[arg(long="member",required=true,value_parser=scope::pair)]
        members: Vec<(String, String)>,
        #[command(flatten)]
        arrangement: Arrangement,
        #[arg(long)]
        group_id: Option<String>,
        #[arg(long)]
        command_id: Option<String>,
    },
    /// Update named fields/contributions while retaining other members and arrangement keys.
    Edit {
        group_id: String,
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        question: Option<String>,
        #[arg(long="member",value_parser=scope::pair)]
        members: Vec<(String, String)>,
        #[arg(long = "remove-member")]
        remove_members: Vec<String>,
        #[command(flatten)]
        arrangement: Arrangement,
        #[arg(long)]
        revision: u64,
        #[arg(long)]
        command_id: Option<String>,
    },
    Message {
        group_id: String,
        text: String,
        #[arg(long = "target")]
        targets: Vec<String>,
        #[arg(long,value_parser=["Agent1","Agent2","Agent3","Agent4","Spirit","SessionSpirit"])]
        to: Option<String>,
        #[arg(long)]
        command_id: Option<String>,
    },
    Control {
        group_id: String,
        #[arg(value_parser=["pause","resume","retry","cancel"])]
        action: String,
        #[arg(long = "target")]
        targets: Vec<String>,
        #[arg(long)]
        instruction: Option<String>,
        #[arg(long)]
        command_id: Option<String>,
    },
    /// Exchange an existing member message, retaining its author and source identity.
    Exchange {
        group_id: String,
        source_message_id: String,
        #[arg(long = "target")]
        targets: Vec<String>,
        #[arg(long)]
        command_id: Option<String>,
    },
    Messages {
        group_id: String,
        #[arg(long, default_value_t = 0)]
        after: u64,
        #[arg(long,default_value_t=100,value_parser=clap::value_parser!(u64).range(1..=500))]
        limit: u64,
    },
    Controls {
        group_id: String,
        #[arg(long, default_value_t = 0)]
        after: u64,
        #[arg(long,default_value_t=100,value_parser=clap::value_parser!(u64).range(1..=500))]
        limit: u64,
    },
}
fn members(values: Vec<(String, String)>) -> Result<Value> {
    let mut unique = BTreeMap::new();
    for (id, text) in values {
        if unique.insert(id, text).is_some() {
            return Err("Each --member must name a different Session".into());
        }
    }
    Ok(Value::Array(
        unique
            .into_iter()
            .map(|(id, text)| json!({"session_id":id,"contribution":text}))
            .collect(),
    ))
}
fn targets(body: &mut Value, values: Vec<String>) {
    if !values.is_empty() {
        body["targets"] = json!(values);
    }
}
pub(super) fn run(api: &ResearchApi, args: GroupArgs) -> Result<()> {
    let value = match args.command {
        GroupCommand::List { limit, after } => {
            let mut query = args.scope.query(api)?;
            query.push(("limit", limit.to_string()));
            if let Some(after) = after {
                query.push(("after", after));
            }
            return print(&api.request(&["groups"], &query, None)?, args.json, |v| {
                display::page(v, &["id", "title", "question", "revision"])
            });
        }
        GroupCommand::Show { group_id, revision } => api.request(
            &["groups", &group_id],
            &revision
                .map(|r| vec![("revision", r.to_string())])
                .unwrap_or_default(),
            None,
        )?,
        GroupCommand::Create {
            title,
            question,
            members: items,
            arrangement,
            group_id,
            command_id,
        } => {
            let mut body = json!({"title":input_text(title)?,"question":input_text(question)?,"members":members(items)?,"arrangement":{},"expected_revision":0});
            args.scope.add_to_body(api, &mut body)?;
            arrangement.apply(&mut body["arrangement"]);
            if let Some(id) = group_id {
                body["group_id"] = id.into();
            }
            api.command(&["groups"], body, command_id)?
        }
        GroupCommand::Edit {
            group_id,
            title,
            question,
            members: items,
            remove_members,
            arrangement,
            revision,
            command_id,
        } => {
            // Read the requested historical version, so repeated commands build
            // exactly the same complete arrangement despite later edits.
            let old = api.request(
                &["groups", &group_id],
                &[("revision", revision.to_string())],
                None,
            )?;
            let mut selected: BTreeMap<String, String> = old["members"]
                .as_array()
                .ok_or("Group has no members")?
                .iter()
                .map(|v| {
                    Ok((
                        v["session_id"].as_str().ok_or("Missing Session id")?.into(),
                        v["contribution"]
                            .as_str()
                            .ok_or("Missing contribution")?
                            .into(),
                    ))
                })
                .collect::<Result<_>>()?;
            for id in remove_members {
                if selected.remove(&id).is_none() {
                    return Err(format!(
                        "Session {id} is not a Group member at revision {revision}"
                    )
                    .into());
                }
            }
            for item in members(items)?.as_array().unwrap() {
                selected.insert(
                    item["session_id"].as_str().unwrap().into(),
                    item["contribution"].as_str().unwrap().into(),
                );
            }
            let mut body = json!({"scope":scope::from_record(&old)?,"title":old["title"],"question":old["question"],"members":members(selected.into_iter().collect())?,"arrangement":old["arrangement"],"expected_revision":revision});
            if let Some(title) = title {
                body["title"] = input_text(title)?.into();
            }
            if let Some(question) = question {
                body["question"] = input_text(question)?.into();
            }
            arrangement.apply(&mut body["arrangement"]);
            api.command(&["groups", &group_id], body, command_id)?
        }
        GroupCommand::Message {
            group_id,
            text,
            targets: to,
            to: recipient,
            command_id,
        } => {
            let mut body = json!({"text":input_text(text)?});
            targets(&mut body, to);
            if let Some(to) = recipient {
                body["recipient"] = if to == "Spirit" { "SessionSpirit".into() } else { to.into() };
            }
            api.command(&["groups", &group_id, "messages"], body, command_id)?
        }
        GroupCommand::Control {
            group_id,
            action,
            targets: to,
            instruction,
            command_id,
        } => {
            if instruction.is_some() && action != "retry" {
                return Err("--instruction belongs to retry only".into());
            }
            let mut body = json!({"action":action});
            targets(&mut body, to);
            if let Some(text) = instruction {
                body["instruction"] = text.into();
            }
            api.command(&["groups", &group_id, "control"], body, command_id)?
        }
        GroupCommand::Exchange {
            group_id,
            source_message_id,
            targets: to,
            command_id,
        } => {
            let mut body = json!({"source_message_id":source_message_id});
            targets(&mut body, to);
            api.command(&["groups", &group_id, "exchange"], body, command_id)?
        }
        GroupCommand::Messages {
            group_id,
            after,
            limit,
        } => return history(api, &group_id, "messages", after, limit, args.json),
        GroupCommand::Controls {
            group_id,
            after,
            limit,
        } => return history(api, &group_id, "controls", after, limit, args.json),
    };
    print(&value, args.json, |v| {
        display::record(
            v,
            &[
                "id",
                "title",
                "question",
                "revision",
                "members",
                "arrangement",
                "group_id",
                "action",
                "text",
                "deliveries",
            ],
        )
    })
}
fn history(
    api: &ResearchApi,
    id: &str,
    kind: &str,
    after: u64,
    limit: u64,
    json: bool,
) -> Result<()> {
    print(
        &api.request(
            &["groups", id, kind],
            &[("after", after.to_string()), ("limit", limit.to_string())],
            None,
        )?,
        json,
        |v| display::page(v, &["id", "text", "action", "deliveries"]),
    )
}
