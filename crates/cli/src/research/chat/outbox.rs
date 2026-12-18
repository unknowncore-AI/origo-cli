//! Unconfirmed client commands retain their original identities across CLI exits.
use super::{Pending, ResearchApi, Result, Value};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[derive(Clone)]
pub(super) struct Outbox {
    root: PathBuf,
}

#[derive(Serialize, Deserialize)]
struct Entry {
    created_ms: u128,
    request: Pending,
}

impl Outbox {
    pub fn open(api: &ResearchApi, session: &Value, state: &Path) -> Result<Self> {
        // Hosted collaborators have separate local delivery records, even when
        // they read the same owner's Session. A bare personal Host has no auth API.
        let response = api
            .client
            .get(crate::endpoint(&api.base, &["auth", "session"])?)
            .timeout(Duration::from_secs(30))
            .send()?;
        let identity = if response.status() == reqwest::StatusCode::NOT_FOUND {
            session["scope"]["user_id"].clone()
        } else {
            let auth: Value = crate::checked(response)?.json()?;
            let user = auth["user"]["id"]
                .as_str()
                .ok_or("The server did not identify the signed-in account")?;
            Value::String(user.into())
        };
        let route = api.shared.as_ref().map(|r| (&r.owner, &r.project));
        let mut address = api.base.clone();
        if address.path().ends_with("/api/") {
            address.set_path(&format!("{}/", address.path().trim_end_matches("/api/")));
        }
        let key = serde_json::to_vec(&(
            address.as_str(),
            identity,
            &session["scope"]["user_id"],
            &session["scope"]["workspace_id"],
            &session["id"],
            route,
        ))?;
        let root = state
            .join("pending")
            .join(format!("{:x}", Sha256::digest(key)));
        fs::create_dir_all(&root)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
        }
        Ok(Self { root })
    }

    fn path(&self, request: &Pending) -> Result<PathBuf> {
        let id = request.body["command_id"]
            .as_str()
            .ok_or("Missing command identity")?;
        let id = uuid::Uuid::parse_str(id)?;
        Ok(self.root.join(format!("{id}.json")))
    }

    pub fn retain(&self, request: &Pending) -> Result<()> {
        let target = self.path(request)?;
        match fs::read(&target) {
            Ok(bytes) => {
                let saved: Entry = serde_json::from_slice(&bytes)?;
                return if saved.request == *request {
                    Ok(())
                } else {
                    Err("Retained command identity has different input".into())
                };
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(error.into()),
        }
        let mut file = tempfile::NamedTempFile::new_in(&self.root)?;
        serde_json::to_writer(
            &mut file,
            &Entry {
                created_ms: SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis(),
                request: request.clone(),
            },
        )?;
        file.flush()?;
        file.as_file().sync_all()?;
        match file.persist_noclobber(&target) {
            Ok(_) => Ok(()),
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
                let saved: Entry = serde_json::from_slice(&fs::read(target)?)?;
                if saved.request == *request {
                    Ok(())
                } else {
                    Err("Retained command identity has different input".into())
                }
            }
            Err(error) => Err(error.error.into()),
        }
    }

    pub fn acknowledge(&self, request: &Pending) -> Result<()> {
        match fs::remove_file(self.path(request)?) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    pub fn pending(&self) -> Result<Vec<Pending>> {
        let mut entries = Vec::new();
        for file in fs::read_dir(&self.root)? {
            let path = file?.path();
            if path
                .extension()
                .is_some_and(|extension| extension == "json")
            {
                match fs::read(path) {
                    Ok(bytes) => entries.push(serde_json::from_slice::<Entry>(&bytes)?),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(error.into()),
                }
            }
        }
        entries.sort_by_key(|entry| entry.created_ms);
        Ok(entries.into_iter().map(|entry| entry.request).collect())
    }
}
