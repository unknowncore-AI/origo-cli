use super::{display, print, ResearchApi, Result};
use aros_protocol::ResearchMessagePage;
use clap::Args;

#[derive(Args)]
pub struct HistoryArgs {
    session_id: String,
    /// Read messages preceding this conversation sequence.
    #[arg(long, conflicts_with = "after")]
    before: Option<u64>,
    /// Read messages following this conversation sequence.
    #[arg(long)]
    after: Option<u64>,
    /// Find literal text in the saved conversation.
    #[arg(long)]
    query: Option<String>,
    #[arg(long, default_value_t=80, value_parser=clap::value_parser!(u64).range(1..=1000))]
    limit: u64,
    #[arg(long)]
    json: bool,
}

pub(super) fn run(api: &ResearchApi, args: HistoryArgs) -> Result<()> {
    let mut query = vec![("limit", args.limit.to_string())];
    if !args.json {
        query.push(("include_selections", "true".into()));
    }
    for (name, cursor) in [("before", args.before), ("after", args.after)] {
        if let Some(cursor) = cursor {
            query.push((name, cursor.to_string()));
        }
    }
    if let Some(text) = args.query {
        query.push(("query", text));
    }
    let value = api.request(&["sessions", &args.session_id, "messages"], &query, None)?;
    let page: ResearchMessagePage = serde_json::from_value(value.clone())?;
    print(&value, args.json, |value| {
        let mut text = value["items"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|message| {
                format!(
                    "Message {} · {}\n{}",
                    message["seq"],
                    display::plain(message["created_at"].as_str().unwrap_or_default()),
                    display::message(message)
                )
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        if text.is_empty() {
            text.push_str("No matching messages.");
        }
        if page.has_more {
            let (flag, cursor) = if args.after.is_some() {
                ("--after", page.next_after)
            } else {
                ("--before", page.next_before)
            };
            if let Some(cursor) = cursor {
                text.push_str(&format!("\n\nMore messages: {flag} {cursor}"));
            }
        }
        text
    })
}
