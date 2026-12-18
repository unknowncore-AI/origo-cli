use super::{briefing, chat::Home, display, picker, GoalInput, ResearchApi, Result};
use std::{fs, path::PathBuf};

const HELP: &str = "Write the objective, constraints and expected results, or load a draft.
  /goal-file goal.md
  /reference workspace:///Knowledge/materials/optics
  /reference /srv/optics/measurements
  /sources-file selections.json
  /briefing ./templates
Use /remove N to detach one numbered material or /clear to detach all added here.
Use /resume to reopen a study. Start with // for a literal slash.";

pub(super) enum Choice {
    Start(String),
    Resume(String),
    Exit,
}

fn latest(api: &ResearchApi) -> Result<String> {
    let Some(id) = api.select_session(None)? else {
        return Ok("No sessions yet. Enter a research objective to start one.".into());
    };
    let session = api.workspace(&id)?;
    Ok([
        display::subject(&session),
        api.conversation_status(&session),
        display::usage(&session),
    ]
    .into_iter()
    .filter(|s| !s.is_empty())
    .collect::<Vec<_>>()
    .join("\n"))
}

#[derive(PartialEq)]
enum Material {
    Link(String),
    Copy(PathBuf),
    Selection(PathBuf),
}

impl Material {
    fn read(command: &str, arg: &str) -> Result<Self> {
        let path = PathBuf::from(arg);
        Ok(match command {
            "/reference" => Self::Link(arg.into()),
            "/sources-file" => {
                if arg == "-" {
                    return Err("Use a JSON file here. Standard input is editing the goal.".into());
                }
                briefing::sources(vec![path.clone()], false)?;
                Self::Selection(path)
            }
            _ => {
                let kind = path
                    .symlink_metadata()
                    .map_err(|err| format!("{arg}: {err}"))?;
                if !kind.is_file() && !kind.is_dir() {
                    return Err(format!("Expected a regular file or directory at {arg}.").into());
                }
                Self::Copy(path)
            }
        })
    }

    fn label(&self) -> (&'static str, String) {
        match self {
            Self::Link(uri) => ("Link", uri.clone()),
            Self::Copy(path) => ("Copy", path.display().to_string()),
            Self::Selection(path) => ("Sources", path.display().to_string()),
        }
    }
}

pub(super) fn read(api: &ResearchApi, input: &mut GoalInput) -> Result<Choice> {
    let mut materials: Vec<_> = input
        .reference
        .iter()
        .cloned()
        .map(Material::Link)
        .chain(input.briefing.iter().cloned().map(Material::Copy))
        .chain(input.sources_file.iter().cloned().map(Material::Selection))
        .map(|m| (None, m))
        .collect();
    let mut next = 1;
    let mut home = Home::open(api)?;
    loop {
        home.materials(materials.iter().map(|(id, item)| (*id, item.label())));
        let Some(line) = home.read()? else {
            return Ok(Choice::Exit);
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if line == "-" {
            home.note("Enter the objective here or use /goal-file PATH.");
            continue;
        }
        if !line.starts_with('/') || line.starts_with("//") {
            for (_, material) in materials.into_iter().filter(|(id, _)| id.is_some()) {
                match material {
                    Material::Link(uri) => input.reference.push(uri),
                    Material::Copy(path) => input.briefing.push(path),
                    Material::Selection(path) => input.sources_file.push(path),
                }
            }
            let goal = line
                .strip_prefix("//")
                .map(|text| format!("/{text}"))
                .unwrap_or(line);
            return Ok(Choice::Start(goal));
        }
        let (name, arg) = trimmed
            .split_once(char::is_whitespace)
            .unwrap_or((trimmed, ""));
        let arg = arg.trim();
        let message = match name {
            "/exit" if arg.is_empty() => return Ok(Choice::Exit),
            "/help" if arg.is_empty() => HELP.into(),
            "/status" if arg.is_empty() => latest(api).unwrap_or_else(|err| err.to_string()),
            "/resume" if arg.is_empty() => {
                let (draft, cursor) = home.take_draft();
                drop(home);
                let picked = picker::select(api);
                if let Ok(Some(id)) = picked {
                    return Ok(Choice::Resume(id));
                }
                home = Home::open(api)?;
                home.draft(draft, cursor);
                if let Err(err) = picked {
                    home.note(&err.to_string());
                }
                continue;
            }
            "/clear" if arg.is_empty() => {
                materials.retain(|(id, _)| id.is_none());
                "Cleared materials added here.".into()
            }
            "/remove" => {
                if let Some(index) = arg
                    .parse::<usize>()
                    .ok()
                    .and_then(|n| materials.iter().position(|(id, _)| *id == Some(n)))
                {
                    let (_, item) = materials.remove(index);
                    format!("Detached  {}", item.label().1)
                } else {
                    "Use /remove N with a numbered material.".into()
                }
            }
            "/reference" if arg.is_empty() => "Use /reference PATH, URI or URL.".into(),
            "/goal-file" | "/briefing" | "/sources-file" if arg.is_empty() => {
                format!("Use {name} PATH.")
            }
            _ if arg.contains(['\n', '\r', '\0']) => "Enter one location per command.".into(),
            "/goal-file" => match fs::read_to_string(arg) {
                Ok(text) if text.trim().is_empty() => format!("The goal in {arg} is empty."),
                Ok(text) => {
                    let mut text = display::plain(&text.replace("\r\n", "\n").replace('\r', "\n"));
                    if text.starts_with('/') {
                        text.insert(0, '/');
                    }
                    home.note(&format!("Loaded  {arg}"));
                    home.draft(text.chars().collect(), 0);
                    continue;
                }
                Err(err) => format!("Cannot read goal {arg}: {err}"),
            },
            "/reference" | "/briefing" | "/sources-file" => match Material::read(name, arg) {
                Ok(item) if materials.iter().any(|(_, old)| *old == item) => {
                    format!("Already attached  {arg}")
                }
                Ok(item) => {
                    materials.push((Some(next), item));
                    next += 1;
                    String::new()
                }
                Err(err) => err.to_string(),
            },
            _ => format!("Unknown command {name}. Use /help or start with // for a literal slash."),
        };
        home.note(&message);
    }
}
