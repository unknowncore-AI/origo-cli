use super::{checked, endpoint, field, input_text, ResearchApi, Result, Value};
use aros_protocol::ResearchMessageSourceInput;
use clap::Args;
use reqwest::blocking::Body;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    io::{self, Read},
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
    pub(super) reference: Vec<String>,
    /// Attach a Knowledge or Universe selection. Repeat for more files, or use '-' for stdin.
    #[arg(long, value_name = "FILE")]
    pub(super) sources_file: Vec<PathBuf>,
    /// Copy a file or a directory's contents into briefing/. Repeat for more paths.
    #[arg(long, value_name = "PATH")]
    pub(super) briefing: Vec<PathBuf>,
}

impl GoalInput {
    pub(super) fn has_goal(&self) -> bool {
        self.goal.is_some() || self.goal_file.is_some()
    }

    pub(super) fn read(self) -> Result<(String, Materials, Vec<ResearchMessageSourceInput>)> {
        let selected = sources(self.sources_file, self.goal.as_deref() == Some("-"))?;
        let goal = match (self.goal_file, self.goal) {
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
        let mut seen = HashSet::new();
        let mut references = Vec::new();
        for location in self.reference {
            if location.trim().is_empty() || location.contains(['\0', '\r', '\n']) {
                return Err("Each --reference must be a single non-empty location.".into());
            }
            if seen.insert(location.clone()) {
                references.push(location);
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
        let files = files
            .into_iter()
            .map(|(name, path)| {
                let file = Material::read(path)
                    .map_err(|e| format!("Cannot read briefing/{name}: {e}"))?;
                Ok((name, file))
            })
            .collect::<Result<_>>()?;
        Ok((goal, Materials { files, references }, selected))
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
    let mut seen = HashSet::new();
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
            let identity = (
                &source.scope,
                &source.r#ref,
                &source.location,
                &source.anchor,
            );
            if seen.insert(serde_json::to_vec(&identity)?) {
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
            let excerpt = item
                .get("excerpt_location")
                .filter(|value| !value.is_null());
            let source = serde_json::json!({
                "ref": excerpt.map_or(&item["ref"], |location| &location["ref"]),
                "scope": item["scope"],
                "location": excerpt.unwrap_or(&item["location"]),
                "anchor": item["anchor"],
            });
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

struct Material {
    path: PathBuf,
    sha256: String,
    size: u64,
}

impl Material {
    fn read(path: PathBuf) -> io::Result<Self> {
        let mut digest = Sha256::new();
        let size = io::copy(&mut fs::File::open(&path)?, &mut digest)?;
        Ok(Self {
            path,
            size,
            sha256: format!("{:x}", digest.finalize()),
        })
    }

    fn body(&self) -> io::Result<Body> {
        let file = fs::File::open(&self.path)?;
        if file.metadata()?.len() != self.size {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Briefing file size changed",
            ));
        }
        Ok(Body::sized(
            Upload {
                file: file.take(self.size),
                digest: Sha256::new(),
                expected: self.sha256.clone(),
            },
            self.size,
        ))
    }
}

// The source can change while the session is being created. Keep the last
// bytes out of the request unless it still matches the accepted material.
struct Upload {
    file: io::Take<fs::File>,
    digest: Sha256,
    expected: String,
}

impl Read for Upload {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.file.limit() == 0 || buffer.is_empty() {
            return Ok(0);
        }
        let n = self.file.read(buffer)?;
        self.digest.update(&buffer[..n]);
        if n == 0
            || (self.file.limit() == 0
                && format!("{:x}", self.digest.finalize_reset()) != self.expected)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Briefing file changed during upload",
            ));
        }
        Ok(n)
    }
}

pub(super) struct Materials {
    files: BTreeMap<String, Material>,
    references: Vec<String>,
}

fn rejected_field(error: &dyn std::error::Error, name: &str) -> bool {
    error.to_string() == format!(
        "HTTP 400 Bad Request: ResearchService.create_session() got an unexpected keyword argument '{name}'"
    )
}

impl Materials {
    pub(super) fn create(&self, api: &ResearchApi, mut body: Value, id: &str) -> Result<Value> {
        if !self.files.is_empty() {
            body["briefing_files"] = self
                .files
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .into();
            body["briefing_sha256"] = self
                .files
                .iter()
                .map(|(name, file)| (name.clone(), Value::from(file.sha256.as_str())))
                .collect::<serde_json::Map<_, _>>()
                .into();
        }
        if self.references.is_empty() && self.files.is_empty() {
            return api.command(&["sessions"], body, Some(id.into()));
        }
        if !self.references.is_empty() {
            body["briefing_references"] = serde_json::to_value(&self.references)?;
        }
        body["command_id"] = id.into();
        let submit = |body: &Value| api.request(&["sessions"], &[], Some(body));
        let result = submit(&body).or_else(|error| {
            if self.references.is_empty() || !rejected_field(&*error, "briefing_references") {
                return Err(error);
            }
            let Value::Object(fields) = &mut body else {
                return Err(error);
            };
            fields.remove("briefing_references");
            body["goal"] = format!(
                "{}\n\n## Research materials\n\n- {}",
                field(&body, "goal"),
                self.references.join("\n- ")
            )
            .into();
            submit(&body)
        });
        let result = result.map_err(|error| {
            if !self.files.is_empty() && rejected_field(&*error, "briefing_sha256") {
                return "Update the Research service before using --briefing. This server cannot match retries to the original files. No files were uploaded.".into();
            }
            error
        });
        ResearchApi::command_result(result, id)
    }

    pub(super) fn upload(&self, api: &ResearchApi, session: &Value) -> Result<()> {
        // A repeated create command may return a study that is already running.
        if self.files.is_empty() || !session["current_loop"].is_null() {
            return Ok(());
        }
        let (url, asset, root) = if let Some(route) = &api.shared {
            let mut route = route.clone();
            route.session = Some(field(session, "id").into());
            route.area = Some("workspace".into());
            (
                route.files(&api.base, &["files", "content"])?,
                route.files(&api.base, &["files", "asset"])?,
                "briefing".to_owned(),
            )
        } else {
            let cwd = session["working_directory"]
                .as_str()
                .ok_or("Missing session workspace.")?;
            (
                endpoint(&api.base, &["v1", "files", "content"])?,
                endpoint(&api.base, &["v1", "files", "asset"])?,
                format!("{cwd}/briefing"),
            )
        };
        for (name, source) in &self.files {
            let query = [("path", format!("{root}/{name}"))];
            let response = api
                .client
                .put(url.clone())
                .query(&query)
                .header(reqwest::header::IF_NONE_MATCH, "*")
                .header("content-type", "application/octet-stream")
                .body(
                    source
                        .body()
                        .map_err(|e| format!("{}: {e}", source.path.display()))?,
                )
                .send()
                .map_err(|e| format!("Could not upload {name}: {e}"))?;
            if response.status() == reqwest::StatusCode::CONFLICT {
                let error: aros_protocol::ErrorInfo = response.json()?;
                if error.code != "conflict" {
                    return Err(format!("Could not upload {name}: {}", error.message).into());
                }
                let saved: Value =
                    checked(api.client.get(asset.clone()).query(&query).send()?)?.json()?;
                if saved["sha256"].as_str() == Some(source.sha256.as_str()) {
                    continue;
                }
                return Err(format!(
                    "briefing/{name} has different contents. The existing file was kept."
                )
                .into());
            }
            checked(response).map_err(|e| format!("Could not upload {name}: {e}"))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::sources;
    use serde_json::json;
    use std::fs;

    #[test]
    fn selections_keep_the_matched_version_and_each_distinct_passage_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let page = dir.path().join("query.json");
        let picked = dir.path().join("picked.json");
        let scope = json!({"user_id": "local", "workspace_id": "lab"});
        let original = json!({"origin": "lab", "object_id": "paper", "version_id": "v1"});
        let overview = json!({"origin": "lab", "object_id": "summary", "version_id": "v2"});
        let location = json!({"ref": overview, "pointer": "/overview", "offset": 714});
        let hit = json!({"ref": original, "scope": scope, "excerpt_location": location});
        let first = json!({"ref": overview, "scope": scope, "location": location});
        let mut alias = first.clone();
        alias["title"] = json!("Another label");
        let mut next = first.clone();
        next["location"]["offset"] = json!(720);
        let mut anchored = next.clone();
        anchored["anchor"] = json!("result");
        fs::write(&page, json!({"items": [hit, anchored]}).to_string()).unwrap();
        fs::write(&picked, json!([alias, next]).to_string()).unwrap();

        let selected = sources(vec![page.clone(), picked, page], false).unwrap();
        assert_eq!(
            serde_json::to_value(selected).unwrap(),
            json!([first, anchored, next])
        );
    }
}
