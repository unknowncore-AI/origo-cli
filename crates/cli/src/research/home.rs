use super::{briefing, chat::Home, display, picker, GoalInput, ResearchApi, Result};
use std::{fs, path::Path};

const HELP: &str = "Write the objective, constraints and expected results, or load a draft.
  /goal-file goal.md
  /reference workspace:///Knowledge/materials/optics
  /reference /srv/optics/measurements
  /sources-file selections.json
  /briefing ./templates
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

fn attach(input: &mut GoalInput, command: &str, arg: &str) -> Result<String> {
    if command == "/reference" {
        if input.reference.iter().any(|item| item == arg) {
            return Ok(format!("Already referenced  {arg}"));
        }
        input.reference.push(arg.into());
        return Ok(format!("Reference  {arg}"));
    }
    let path = Path::new(arg);
    let (paths, label) = if command == "/sources-file" {
        if arg == "-" {
            return Err("Use a JSON file here. Standard input is editing the goal.".into());
        }
        briefing::sources(vec![path.into()], false)?;
        (&mut input.sources_file, "Source selection")
    } else {
        let kind = path
            .symlink_metadata()
            .map_err(|err| format!("{arg}: {err}"))?;
        if !kind.is_file() && !kind.is_dir() {
            return Err(format!("Expected a regular file or directory at {arg}.").into());
        }
        (&mut input.briefing, "Copy into briefing/")
    };
    if paths.iter().any(|p| p == path) {
        return Ok(format!("Already attached  {arg}"));
    }
    paths.push(path.into());
    Ok(format!("{label}  {arg}"))
}

pub(super) fn read(api: &ResearchApi, input: &mut GoalInput) -> Result<Choice> {
    let supplied = (
        input.reference.len(),
        input.briefing.len(),
        input.sources_file.len(),
    );
    let mut home = Home::open(api)?;
    loop {
        home.materials(input.reference.len() + input.briefing.len() + input.sources_file.len());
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
        if let Some(text) = line.strip_prefix("//") {
            return Ok(Choice::Start(format!("/{text}")));
        }
        if !line.starts_with('/') {
            return Ok(Choice::Start(line));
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
                input.reference.truncate(supplied.0);
                input.briefing.truncate(supplied.1);
                input.sources_file.truncate(supplied.2);
                "Cleared materials added here.".into()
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
            "/reference" | "/briefing" | "/sources-file" => {
                attach(input, name, arg).unwrap_or_else(|err| err.to_string())
            }
            _ => format!("Unknown command {name}. Use /help or start with // for a literal slash."),
        };
        home.note(&message);
    }
}
