//! Shared selection changes the destination, never the authenticated human.
use super::{endpoint, Result};
use clap::Args;

#[derive(Args, Default)]
pub struct RouteArgs {
    /// Owner of the shared project.
    #[arg(
        long,
        global = true,
        hide_short_help = true,
        requires = "shared_project"
    )]
    pub project_owner: Option<String>,
    /// Project ID for research and file commands.
    #[arg(
        long,
        global = true,
        hide_short_help = true,
        requires = "project_owner"
    )]
    pub shared_project: Option<String>,
    /// Select a session directory within the shared project.
    #[arg(long, global = true, hide_short_help = true, requires_all = ["project_owner", "shared_project"])]
    pub shared_session: Option<String>,
    /// Resolve paths relative to this session area.
    #[arg(long, global = true, hide_short_help = true, requires = "shared_session",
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
    pub fn command_prefix(&self) -> String {
        // Server identities use these shell-neutral characters. Keep ordinary
        // continuation hints usable in Windows shells as well as POSIX shells.
        let quote = |s: &str| {
            if s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-.:".contains(&b))
            {
                s.to_owned()
            } else {
                format!("'{}'", s.replace('\'', "'\\''"))
            }
        };
        let mut prefix = format!(
            "origo --project-owner={} --shared-project={}",
            quote(&self.owner),
            quote(&self.project)
        );
        if let Some(session) = &self.session {
            prefix.push_str(&format!(" --shared-session={}", quote(session)));
        }
        if let Some(area) = &self.area {
            prefix.push_str(&format!(" --shared-area={}", quote(area)));
        }
        prefix
    }
}
