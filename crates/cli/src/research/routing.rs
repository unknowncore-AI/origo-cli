//! Shared selection changes the destination, never the authenticated human.
use super::{endpoint, ResearchApi, Result};
use clap::Args;

#[derive(Args, Default)]
pub struct RouteArgs {
    /// Owner of the shared project.
    #[arg(long, global = true, hide_short_help = true)]
    pub project_owner: Option<String>,
    /// Project ID for research and file commands.
    #[arg(long, global = true, hide_short_help = true)]
    pub shared_project: Option<String>,
    /// Select a session directory within the shared project.
    #[arg(long, global = true, hide_short_help = true)]
    pub shared_session: Option<String>,
    /// Resolve paths relative to this session area.
    #[arg(long, global = true, hide_short_help = true,
          value_parser = ["workspace", "deliverables", "trace", "memory", "scaling"])]
    pub shared_area: Option<String>,
}

#[derive(Clone)]
pub struct SharedProjectRoute {
    pub owner: String,
    pub project: String,
    pub session: Option<String>,
    pub area: Option<String>,
}

impl RouteArgs {
    pub fn resolve(&self) -> Result<Option<SharedProjectRoute>> {
        if self.shared_session.as_deref() == Some("")
            || (self.shared_area.is_some() && self.shared_session.is_none())
        {
            return Err("Select a session with --shared-session SESSION".into());
        }
        match (&self.project_owner, &self.shared_project) {
            (None, None) if self.shared_session.is_none() => Ok(None),
            (Some(owner), Some(project)) if !owner.is_empty() && !project.is_empty() => {
                Ok(Some(SharedProjectRoute {
                    owner: owner.clone(),
                    project: project.clone(),
                    session: self.shared_session.clone(),
                    area: self.shared_area.clone(),
                }))
            }
            _ => Err("Select both --project-owner OWNER and --shared-project PROJECT".into()),
        }
    }
}

impl ResearchApi {
    pub(crate) fn command_prefix(&self) -> String {
        if let Some(root) = &self.managed {
            // A loopback port may belong to a different installation after restart.
            return format!(
                "{} --host local --data-dir={}",
                project_prefix(self.shared.as_ref()),
                shell_arg(&root.to_string_lossy())
            );
        }
        command_prefix(&self.base, self.shared.as_ref())
    }

    pub(super) fn start_hint(&self) -> String {
        if let Some(route) = &self.shared {
            format!(
                "To start research in {}/{}, use --model-file with the owner's model configuration.",
                route.owner, route.project
            )
        } else {
            format!("Run {} to start research.", self.command_prefix())
        }
    }

    pub(super) fn resume_command(&self, session: &str, data_dir: Option<&std::path::Path>) -> String {
        let mut prefix = self.command_prefix();
        // Unconfirmed sends live in the selected client directory, not on the server.
        if let Some(path) = data_dir.filter(|_| self.managed.is_none()) {
            prefix.push_str(&format!(" --data-dir={}", shell_arg(&path.to_string_lossy())));
        }
        format!(
            "{prefix} resume --session={}",
            shell_arg(&super::display::plain(session))
        )
    }
}

impl SharedProjectRoute {
    pub fn endpoint(&self, base: &reqwest::Url, tail: &[&str]) -> Result<reqwest::Url> {
        let mut path = vec!["v1", "shared-projects", &self.owner, &self.project];
        path.extend_from_slice(tail);
        endpoint(base, &path)
    }
    pub fn files(&self, base: &reqwest::Url, tail: &[&str]) -> Result<reqwest::Url> {
        let mut url = self.endpoint(base, tail)?;
        if let Some(session) = &self.session {
            url.query_pairs_mut().append_pair("session_id", session);
        }
        if let Some(area) = &self.area {
            url.query_pairs_mut().append_pair("area", area);
        }
        Ok(url)
    }
    pub fn check_project(&self, project: Option<&str>) -> Result<()> {
        if project.is_some_and(|project| project != self.project) {
            return Err("The command's project differs from --shared-project".into());
        }
        Ok(())
    }
}

fn project_prefix(route: Option<&SharedProjectRoute>) -> String {
    let mut prefix = crate::command_name().to_owned();
    if let Some(route) = route {
        prefix.push_str(&format!(
            " --project-owner={} --shared-project={}",
            shell_arg(&route.owner),
            shell_arg(&route.project)
        ));
        if let Some(session) = &route.session {
            prefix.push_str(&format!(" --shared-session={}", shell_arg(session)));
        }
        if let Some(area) = &route.area {
            prefix.push_str(&format!(" --shared-area={}", shell_arg(area)));
        }
    }
    prefix
}

pub(crate) fn command_prefix(base: &reqwest::Url, route: Option<&SharedProjectRoute>) -> String {
    // Keep the explicit service path without URL credentials.
    let host = format!(
        "{}{}",
        base.origin().ascii_serialization(),
        base.path().trim_end_matches('/')
    );
    format!("{} --host {}", project_prefix(route), shell_arg(&host))
}

pub(super) fn shell_arg(value: &str) -> String {
    if !value.is_empty()
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-.:/".contains(&b))
    {
        value.to_owned()
    } else {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn shared_download_resolves_options_on_both_sides_of_the_command() {
        let args = crate::Args::try_parse_from([
            "qiushi",
            "--project-owner=member",
            "--shared-project=group",
            "--shared-session=study",
            "files",
            "download",
            "result.csv",
            "copy",
            "--shared-area=deliverables",
            "--snapshot-id=published",
        ])
        .unwrap();
        let route = args.route.resolve().unwrap().unwrap();
        let base = "https://example.test/team/".parse().unwrap();
        let url = route.files(&base, &["files", "content"]).unwrap();
        assert_eq!(
            url.as_str(),
            "https://example.test/team/v1/shared-projects/member/group/files/content?session_id=study&area=deliverables"
        );
    }

    #[test]
    fn incomplete_shared_options_never_resolve_to_personal_files() {
        for flags in [
            &["--project-owner=member"][..],
            &["--shared-project=group"],
            &["--shared-session=study"],
            &["--shared-area=workspace"],
            &["--project-owner=member", "--shared-project=group", "--shared-session="],
            &["--project-owner=member", "--shared-project=group", "--shared-area=deliverables"],
        ] {
            let args = ["qiushi", "files", "list"]
                .into_iter()
                .chain(flags.iter().copied());
            let parsed = crate::Args::try_parse_from(args).unwrap();
            assert!(parsed.route.resolve().is_err(), "{flags:?}");
        }
    }

    #[test]
    fn managed_continuations_use_the_original_library_even_if_the_port_changes() {
        let mut api = ResearchApi::new(
            &reqwest::blocking::Client::new(),
            &"http://127.0.0.1:37123/".parse().unwrap(),
        );
        api.managed = Some("/lab/Run A".into());
        let prefix = "qiushi --host local --data-dir='/lab/Run A'";
        assert_eq!(api.command_prefix(), prefix);
        api.base.set_port(Some(37321)).unwrap();
        assert_eq!(
            api.resume_command("S101", api.managed.as_deref()),
            format!("{prefix} resume --session=S101")
        );
    }

    #[test]
    fn file_continuations_preserve_the_service_and_the_selected_area() {
        let base = "https://example.test:8800/team/".parse().unwrap();
        let route = SharedProjectRoute {
            owner: "alice".into(),
            project: "group one".into(),
            session: Some("trial 3".into()),
            area: Some("deliverables".into()),
        };
        assert_eq!(command_prefix(&base, None), "qiushi --host https://example.test:8800/team");
        assert_eq!(
            command_prefix(&base, Some(&route)),
            "qiushi --project-owner=alice --shared-project='group one' --shared-session='trial 3' \
             --shared-area=deliverables --host https://example.test:8800/team"
        );
    }
}
