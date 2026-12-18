use super::{checked, endpoint, field, input_text, ResearchApi, Result, Value};
use aros_protocol::ResearchMessageSourceInput;
use clap::Args;
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

#[derive(Args, Default)]
pub struct GoalInput {
    /// Research objective. Use '-' to read the full brief from standard input.
    #[arg(value_name = "GOAL", conflicts_with = "goal_file")]
    pub(super) goal: Option<String>,
    /// Read the initial objective from a UTF-8 text or Markdown file.
    #[arg(long, value_name = "FILE")]
    goal_file: Option<PathBuf>,
    /// Reference a workspace URI, URL or execution host path in place. Repeat as needed.
    #[arg(long, value_name = "LOCATION", value_parser = clap::builder::NonEmptyStringValueParser::new())]
    reference: Vec<String>,
    /// Attach a Knowledge or Universe selection. Repeat for more files, or use '-' for stdin.
    #[arg(long, value_name = "FILE")]
    sources_file: Vec<PathBuf>,
    /// Copy a file or a directory's contents into briefing/. Repeat for more paths.
    #[arg(long, value_name = "PATH")]
    briefing: Vec<PathBuf>,
}

impl GoalInput {
    pub(super) fn has_goal(&self) -> bool {
        self.goal.is_some() || self.goal_file.is_some()
    }

    pub(super) fn read(self) -> Result<(String, Materials, Vec<ResearchMessageSourceInput>)> {
        let selected = sources(self.sources_file, self.goal.as_deref() == Some("-"))?;
        let mut goal = match (self.goal_file, self.goal) {
            (Some(path), _) => {
                let text = fs::read_to_string(&path)
                    .map_err(|e| format!("Cannot read goal {}: {e}", path.display()))?;
                if text.trim().is_empty() {
                    return Err(format!("The research goal in {} is empty.", path.display()).into());
                }
                text
            }
            (_, Some(text)) => input_text(text)?,
            _ => return Err("Supply a research goal, --goal-file FILE or '-' for stdin.".into()),
        };
        if !self.reference.is_empty() {
            goal.push_str("\n\n## Research materials\n");
            for location in self.reference {
                goal.push_str("\n- ");
                goal.push_str(&location);
            }
        }
        let mut files = BTreeMap::new();
        for path in self.briefing {
            let count = files.len();
            let base = if path.is_dir() {
                &path
            } else {
                path.parent().unwrap_or(Path::new(""))
            };
            collect(&path, base, &mut files)?;
            if files.len() == count {
                return Err(format!("No research materials found in {}.", path.display()).into());
            }
        }
        for name in files.keys() {
            if let Some(other) = name
                .match_indices('/')
                .map(|(i, _)| &name[..i])
                .find(|prefix| files.contains_key(*prefix))
            {
                return Err(
                    format!("briefing/{other} would be both a file and a directory.").into(),
                );
            }
        }
        Ok((goal, Materials(files), selected))
    }
}

pub(super) fn sources(
    paths: Vec<PathBuf>,
    text_from_stdin: bool,
) -> Result<Vec<ResearchMessageSourceInput>> {
    if paths.iter().filter(|p| *p == Path::new("-")).count() + usize::from(text_from_stdin) > 1 {
        return Err("Use stdin for either text or a single source selection. Supply the other inputs as files.".into());
    }
    let mut selected = Vec::new();
    for path in paths {
        let selection = if path == Path::new("-") {
            serde_json::from_reader(std::io::stdin().lock())?
        } else {
            serde_json::from_reader(
                fs::File::open(&path)
                    .map_err(|e| format!("Cannot read sources {}: {e}", path.display()))?,
            )?
        };
        let records = parse_selection(selection)?;
        if records.is_empty() {
            return Err(format!("No sources selected in {}.", path.display()).into());
        }
        for source in records {
            if !selected.contains(&source) {
                selected.push(source);
            }
        }
    }
    Ok(selected)
}

fn parse_selection(selection: Value) -> Result<Vec<ResearchMessageSourceInput>> {
    let Some(items) = selection.get("items") else {
        return Ok(serde_json::from_value(selection)?);
    };
    let items = items
        .as_array()
        .ok_or("Expected a list of Knowledge or Universe results.")?;
    items
        .iter()
        .map(|item| {
            let mut source = serde_json::json!({"ref": item["ref"], "scope": item["scope"]});
            if let Some(location) = item.get("excerpt_location") {
                source["location"] = location.clone();
            }
            serde_json::from_value(source).map_err(Into::into)
        })
        .collect()
}

fn collect(path: &Path, base: &Path, files: &mut BTreeMap<String, PathBuf>) -> Result<()> {
    let kind = path
        .symlink_metadata()
        .map_err(|e| format!("Cannot read briefing material {}: {e}", path.display()))?
        .file_type();
    if kind.is_dir() {
        for entry in fs::read_dir(path)? {
            collect(&entry?.path(), base, files)?;
        }
    } else if kind.is_file() {
        let name = path
            .strip_prefix(base)?
            .to_str()
            .ok_or("Use UTF-8 briefing filenames.")?;
        let name = name.replace(std::path::MAIN_SEPARATOR, "/");
        if name.contains('\\') {
            return Err(format!("Invalid briefing filename: {name}").into());
        }
        if let Some(previous) = files.insert(name.clone(), path.to_owned()) {
            return Err(format!(
                "{} and {} both map to briefing/{name}.",
                previous.display(),
                path.display()
            )
            .into());
        }
    } else {
        return Err(format!(
            "Expected a regular file or directory at {}.",
            path.display()
        )
        .into());
    }
    Ok(())
}

pub(super) struct Materials(BTreeMap<String, PathBuf>);

impl Materials {
    pub(super) fn attach(&self, body: &mut Value) {
        if !self.0.is_empty() {
            body["briefing_files"] = self.0.keys().map(String::as_str).collect::<Vec<_>>().into();
        }
    }

    pub(super) fn upload(&self, api: &ResearchApi, session: &Value) -> Result<()> {
        // A repeated create command may return a study that is already running.
        if self.0.is_empty() || !session["current_loop"].is_null() {
            return Ok(());
        }
        let (url, root) = if let Some(route) = &api.shared {
            let mut route = route.clone();
            route.session = Some(field(session, "id").into());
            route.area = Some("workspace".into());
            (
                route.files(&api.base, &["files", "content"])?,
                "briefing".to_owned(),
            )
        } else {
            let cwd = session["working_directory"]
                .as_str()
                .ok_or("Missing session workspace.")?;
            (
                endpoint(&api.base, &["v1", "files", "content"])?,
                format!("{cwd}/briefing"),
            )
        };
        for (name, source) in &self.0 {
            let file = fs::File::open(source).map_err(|e| format!("{}: {e}", source.display()))?;
            let response = api
                .client
                .put(url.clone())
                .query(&[("path", format!("{root}/{name}"))])
                .header("content-type", "application/octet-stream")
                .body(file)
                .send()?;
            checked(response).map_err(|e| format!("Could not upload {name}: {e}"))?;
        }
        Ok(())
    }
}
