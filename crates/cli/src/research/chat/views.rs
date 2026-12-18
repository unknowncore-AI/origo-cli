//! Read-only views run on the action thread while the console continues to accept input.
use super::{display, field, ResearchApi, Result, Value};
use aros_protocol::{DirectoryListing, EntryKind};
use std::time::Duration;

pub(super) fn status_line(session: &Value, status: &str) -> String {
    let mut line = status
        .strip_prefix(field(session, "id"))
        .and_then(|s| s.strip_prefix(" · "))
        .unwrap_or(status)
        .lines()
        .next()
        .unwrap_or_default()
        .to_owned();
    let main = &session["main_run"];
    let actor = field(main, "actor");
    if !actor.is_empty() && matches!(field(main, "status"), "running" | "ready" | "waiting") {
        line.push_str(&format!(" · {}", display::actor(actor)));
    }
    line
}

fn activity(session: &Value) -> String {
    let mut rows = Vec::new();
    for run in session["runs"].as_array().into_iter().flatten() {
        let status = field(run, "status");
        if !matches!(
            status,
            "running" | "waiting" | "ready" | "pending_create" | "paused" | "cancelling"
        ) {
            continue;
        }
        let mut row = format!(
            "{} · {}",
            display::actor(field(run, "actor")),
            status.replace('_', " ")
        );
        let reason = field(run, "waiting_reason");
        if status == "waiting" && !reason.is_empty() {
            row.push_str(&format!(" ({})", reason.replace('_', " ")));
        }
        if let Some(title) = run["title"].as_str().filter(|t| !t.is_empty()) {
            row.push_str(&format!(" · {title}"));
        }
        rows.push(row);
    }
    rows.join("\n")
}

pub(super) enum View {
    Status,
    Goal,
    Budget,
    Steps(usize),
    Decisions,
    History(Option<u64>),
    Files { area: &'static str, path: String },
}

impl View {
    pub fn parse(line: &str) -> Result<Option<Self>> {
        let (name, arg) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
        let arg = arg.trim();
        Ok(Some(match name {
            "/status" if arg.is_empty() => Self::Status,
            "/goal" if arg.is_empty() => Self::Goal,
            "/budget" if arg.is_empty() => Self::Budget,
            "/decisions" if arg.is_empty() => Self::Decisions,
            "/steps" => Self::Steps(if arg.is_empty() {
                8
            } else {
                arg.parse()
                    .ok()
                    .filter(|n| *n > 0)
                    .ok_or("Use /steps [count].")?
            }),
            "/history" => {
                Self::History(if arg.is_empty() {
                    None
                } else {
                    Some(arg.parse().map_err(|_| {
                        "Use /history or the earlier page shown below a conversation."
                    })?)
                })
            }
            "/files" | "/results" => Self::Files {
                area: if name == "/files" {
                    "workspace"
                } else {
                    "deliverables"
                },
                path: arg.into(),
            },
            _ => return Ok(None),
        }))
    }

    pub fn read(self, api: &ResearchApi, id: &str) -> Result<String> {
        if let Self::History(before) = self {
            let mut query = vec![("limit", "10".into())];
            if let Some(seq) = before {
                query.push(("before", seq.to_string()));
            }
            let page = api.request(&["sessions", id, "messages"], &query, None)?;
            let mut items = page["items"]
                .as_array()
                .ok_or("Missing messages.")?
                .iter()
                .map(display::message)
                .collect::<Vec<_>>();
            if page["has_more"] == true {
                items.push(format!(
                    "Earlier messages: /history {}",
                    page["next_before"]
                ));
            }
            return Ok(if items.is_empty() {
                "No earlier messages.".into()
            } else {
                items.join("\n\n")
            });
        }

        let session = api.workspace(id)?;
        let decisions = || display::decisions(&session);
        Ok(match self {
            Self::Goal => {
                let current = field(&session, "goal");
                let original = field(&session, "original_goal");
                if original.is_empty() || current == original {
                    current.to_owned()
                } else {
                    format!("Original objective\n{original}\n\nCurrent objective\n{current}")
                }
            }
            Self::Steps(count) => {
                let steps = session["steps"].as_array().ok_or("Missing steps.")?;
                if steps.is_empty() {
                    return Ok("No steps yet.".into());
                }
                steps[steps.len().saturating_sub(count)..]
                    .iter()
                    .map(|s| {
                        let mut row = format!(
                            "Step {}  {} · {} · {}",
                            s["ordinal"],
                            display::actor(field(s, "role")),
                            field(s, "phase"),
                            field(s, "status")
                        );
                        if let Some(calls) = s["tool_count"].as_u64() {
                            row.push_str(&format!(" · {calls} tool calls"));
                        }
                        row
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            }
            Self::Decisions => {
                let items = decisions();
                if items.is_empty() {
                    "No pending decisions.".into()
                } else {
                    items
                }
            }
            Self::Budget => {
                let mut text = format!(
                    "{}\n{}",
                    display::status(&session),
                    display::usage(&session)
                );
                if let Some(remaining) = session["budget"]["steps_remaining"].as_u64() {
                    text.push_str(&format!("\nRemaining steps: {remaining}"));
                }
                if let Some(max) = session["loops"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|item| item["id"] == session["current_loop"])
                    .and_then(|item| item["max_steps"].as_u64())
                {
                    text.push_str(&format!("\nCurrent loop limit: {max} steps"));
                }
                text
            }
            Self::Status => [
                api.conversation_status(&session),
                activity(&session),
                decisions(),
            ]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
            Self::Files { area, path } => return files(api, &session, area, &path),
            Self::History(_) => unreachable!(),
        })
    }
}

fn files(api: &ResearchApi, session: &Value, area: &str, subdir: &str) -> Result<String> {
    let root = if area == "deliverables" {
        display::results_directory(session).ok_or("No separate results directory. Use /files.")?
    } else {
        session["working_directory"]
            .as_str()
            .ok_or("Missing working directory.")?
            .to_owned()
    };
    let (url, base) = if let Some(mut route) = api.shared.clone() {
        route.session = Some(field(session, "id").to_owned());
        route.area = Some(area.to_owned());
        (route.files(&api.base, &["files"])?, ".")
    } else {
        (crate::endpoint(&api.base, &["v1", "files"])?, root.as_str())
    };
    let join = |base: &str| {
        if subdir.is_empty() {
            base.to_owned()
        } else {
            format!("{}/{subdir}", base.trim_end_matches('/'))
        }
    };
    let listing: DirectoryListing = crate::checked(
        api.client
            .get(url)
            .query(&[("path", join(base)), ("max_entries", "100".to_owned())])
            .timeout(Duration::from_secs(30))
            .send()?,
    )?
    .json()?;
    let mut lines = vec![join(&root)];
    if listing.entries.is_empty() {
        lines.push("  No files yet.".into());
    }
    for entry in listing.entries {
        let name = entry.path.rsplit('/').next().unwrap_or_default();
        lines.push(match entry.kind {
            EntryKind::Directory => format!("  {name}/"),
            EntryKind::File => format!("  {name}  {} B", entry.size_bytes),
            _ => format!("  {name}"),
        });
    }
    if listing.truncated {
        lines.push("Showing 100 entries. Use files list --max-entries for more.".into());
    }
    Ok(lines.join("\n"))
}
