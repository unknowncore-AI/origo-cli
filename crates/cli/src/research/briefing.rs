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
    /// Attach a Knowledge or Universe selection, or an array of source references.
    #[arg(long, value_name = "FILE")]
    sources_file: Option<PathBuf>,
    /// Copy a local file or directory tree into the session's briefing/ directory.
    #[arg(long, value_name = "PATH")]
    briefing: Option<PathBuf>,
}

impl GoalInput {
    pub fn specified(&self) -> bool {
        self.has_goal()
            || self.briefing.is_some()
            || self.sources_file.is_some()
            || !self.reference.is_empty()
    }

    pub(super) fn has_goal(&self) -> bool {
        self.goal.is_some() || self.goal_file.is_some()
    }

    pub(super) fn read(self) -> Result<(String, Materials, Vec<ResearchMessageSourceInput>)> {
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
        let selected = self
            .sources_file
            .map(sources)
            .transpose()?
            .unwrap_or_default();
        let mut files = BTreeMap::new();
        if let Some(path) = self.briefing {
            let base = if path.is_dir() {
                &path
            } else {
                path.parent().unwrap_or(Path::new(""))
            };
            collect(&path, base, &mut files)?;
            if files.is_empty() {
                return Err(format!("No research materials found in {}.", path.display()).into());
            }
        }
        Ok((goal, Materials(files), selected))
    }
}

pub(super) fn sources(path: PathBuf) -> Result<Vec<ResearchMessageSourceInput>> {
    let selection: Value = serde_json::from_reader(
        fs::File::open(&path)
            .map_err(|e| format!("Cannot read sources {}: {e}", path.display()))?,
    )?;
    let Some(items) = selection.get("items") else {
        return Ok(serde_json::from_value(selection)?);
    };
    let items = items
        .as_array()
        .ok_or("Expected a list of Knowledge or Universe results.")?;
    if items.is_empty() {
        return Err(format!("No sources selected in {}.", path.display()).into());
    }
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
        files.insert(name, path.to_owned());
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
