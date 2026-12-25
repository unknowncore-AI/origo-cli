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
    legacy: Option<PathBuf>,
}

#[derive(Serialize, Deserialize)]
struct Entry {
    created_ms: u128,
    request: Pending,
}

impl Entry {
    fn read(path: &Path) -> Result<Option<Self>> {
        match fs::read(path) {
            Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    fn check(&self, request: &Pending) -> Result<()> {
        if self.request == *request {
            Ok(())
        } else {
            Err("Retained command identity has different input".into())
        }
    }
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
        Self::for_user(api, session, state, identity)
    }

    fn for_user(api: &ResearchApi, session: &Value, state: &Path, identity: Value) -> Result<Self> {
        let route = api.shared.as_ref().map(|r| (&r.owner, &r.project));
        let mut address = api.base.clone();
        if address.path().ends_with("/api/") {
            address.set_path(&format!("{}/", address.path().trim_end_matches("/api/")));
        }
        let directory = |host: Value| -> Result<PathBuf> {
            let key = serde_json::to_vec(&(
                host,
                &identity,
                &session["scope"]["user_id"],
                &session["scope"]["workspace_id"],
                &session["id"],
                route,
            ))?;
            Ok(state
                .join("pending")
                .join(format!("{:x}", Sha256::digest(key))))
        };
        // Managed ports can change; state already belongs to the selected library.
        // Untagged records from older clients are only attributable at the same URL.
        let root = directory(if api.managed.is_some() {
            Value::from("local")
        } else {
            serde_json::json!(["url", address.as_str()])
        })?;
        let old = directory(Value::from(address.as_str()))?;
        let legacy = old.try_exists()?.then_some(old);
        fs::create_dir_all(&root)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
        }
        Ok(Self { root, legacy })
    }

    fn roots(&self) -> impl Iterator<Item = &PathBuf> {
        std::iter::once(&self.root).chain(&self.legacy)
    }

    fn file_name(request: &Pending) -> Result<String> {
        let id = request.body["command_id"]
            .as_str()
            .ok_or("Missing command identity")?;
        let id = uuid::Uuid::parse_str(id)?;
        Ok(format!("{id}.json"))
    }

    pub fn retain(&self, request: &Pending) -> Result<()> {
        let name = Self::file_name(request)?;
        for root in self.roots() {
            if let Some(saved) = Entry::read(&root.join(&name))? {
                return saved.check(request);
            }
        }
        let target = self.root.join(name);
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
                saved.check(request)
            }
            Err(error) => Err(error.error.into()),
        }
    }

    pub fn acknowledge(&self, request: &Pending) -> Result<()> {
        let name = Self::file_name(request)?;
        for root in self.roots() {
            match fs::remove_file(root.join(&name)) {
                Ok(()) => return Ok(()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    pub fn pending(&self) -> Result<Vec<Pending>> {
        let mut entries = Vec::new();
        for root in self.roots() {
            let files = match fs::read_dir(root) {
                Err(e) if root != &self.root && e.kind() == io::ErrorKind::NotFound => continue,
                result => result?,
            };
            for file in files {
                let path = file?.path();
                if path.extension().is_some_and(|ext| ext == "json") {
                    if let Some(entry) = Entry::read(&path)? {
                        entries.push(entry);
                    }
                }
            }
        }
        entries.sort_by_key(|entry| entry.created_ms);
        Ok(entries.into_iter().map(|entry| entry.request).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn managed_reconnect_finds_original_send_only_in_its_library_and_account() -> Result<()> {
        let root = tempfile::tempdir()?;
        let session = json!({"id":"S101","scope":{"user_id":"owner","workspace_id":"lab"}});
        let mut api = ResearchApi::new(
            &reqwest::blocking::Client::new(),
            &"http://127.0.0.1:41001/".parse()?,
        );
        let original = root.path().join("A");
        let open = |api: &ResearchApi, library: &Path, user: &str| {
            Outbox::for_user(api, &session, &library.join("client"), json!(user))
        };
        api.managed = Some(original.clone());
        let sent = Pending::new(&["decisions", "d", "resolve"], json!({"answer":"ir-2"}));
        let first = open(&api, &original, "member")?;
        first.retain(&sent)?;
        api.base = "http://127.0.0.1:41002/".parse()?;
        let reopened = open(&api, &original, "member")?;
        assert!(reopened.pending()? == std::slice::from_ref(&sent));
        assert!(open(&api, &original, "other")?.pending()?.is_empty());
        api.shared = Some(crate::research::SharedProjectRoute {
            owner: "owner".into(),
            project: "lab".into(),
            session: None,
            area: None,
        });
        assert!(open(&api, &original, "member")?.pending()?.is_empty());
        api.shared = None;
        let second = root.path().join("B");
        api.managed = Some(second.clone());
        assert!(open(&api, &second, "member")?.pending()?.is_empty());
        api.managed = None;
        assert!(open(&api, &original, "member")?.pending()?.is_empty());
        reopened.acknowledge(&sent)?;
        assert!(first.pending()?.is_empty());
        Ok(())
    }

    #[test]
    fn old_url_records_are_shared_only_at_the_original_address_and_identity() -> Result<()> {
        let state = tempfile::tempdir()?;
        let session = json!({"id":"S101","scope":{"user_id":"owner","workspace_id":"lab"}});
        let key = br#"["http://127.0.0.1:41001/","member","owner","lab","S101",null]"#;
        let old = state
            .path()
            .join("pending")
            .join(format!("{:x}", Sha256::digest(key)));
        fs::create_dir_all(&old)?;
        let sent = Pending::new(&["decisions", "d", "resolve"], json!({"answer":"ir-2"}));
        let file = old.join(Outbox::file_name(&sent)?);
        let record = serde_json::to_vec(&json!({"created_ms":1, "request":sent}))?;
        fs::write(&file, &record)?;

        let mut api = ResearchApi::new(
            &reqwest::blocking::Client::new(),
            &"http://127.0.0.1:41001/api/".parse()?,
        );
        let open = |api: &ResearchApi, user: &str| {
            Outbox::for_user(api, &session, state.path(), json!(user))
        };
        let explicit = open(&api, "member")?;
        assert!(explicit.pending()? == std::slice::from_ref(&sent));
        let new = Pending::new(&["messages"], json!({"text":"follow up"}));
        explicit.retain(&new)?;
        api.managed = Some(state.path().to_owned());
        api.base = "http://127.0.0.1:41001/".parse()?;
        let local = open(&api, "member")?;
        local.retain(&sent)?;
        assert!(local.pending()? == std::slice::from_ref(&sent));
        assert_eq!(fs::read(&file)?, record);
        assert!(open(&api, "other")?.pending()?.is_empty());
        api.base = "http://127.0.0.1:41002/".parse()?;
        assert!(open(&api, "member")?.pending()?.is_empty());
        api.managed = None;
        assert!(open(&api, "member")?.pending()?.is_empty());
        local.acknowledge(&sent)?;
        assert!(!file.exists());
        assert!(explicit.pending()? == [new]);
        Ok(())
    }
}
