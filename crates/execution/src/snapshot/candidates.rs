use super::{valid_digest, Manifest};
use crate::storage;
use std::{
    collections::{HashMap, HashSet},
    fs,
    io::Read,
    path::{Path, PathBuf},
};

pub(super) struct Candidates {
    hint: PathBuf,
    blobs: PathBuf,
    entries: HashMap<String, (String, u64)>,
}

impl Candidates {
    pub(super) fn load(store: &Path, current: &Manifest) -> Self {
        let hint = hint_path(store, &current.relative_path);
        let previous = (|| {
            let id: String = serde_json::from_slice(&fs::read(&hint).ok()?).ok()?;
            if !valid_digest(&id) {
                return None;
            }
            let manifest: Manifest = serde_json::from_slice(
                &fs::read(store.join("manifests").join(format!("{id}.json"))).ok()?,
            )
            .ok()?;
            if !matches!(manifest.version, 1 | 2)
                || manifest.source_root != current.source_root
                || manifest.relative_path != current.relative_path
            {
                return None;
            }
            Some(
                manifest
                    .entries
                    .into_iter()
                    .filter_map(|entry| {
                        let digest = entry.digest.filter(|value| valid_digest(value))?;
                        (entry.kind == "file").then_some((entry.path, (digest, entry.bytes)))
                    })
                    .collect(),
            )
        })();
        Self {
            hint,
            blobs: store.join("blobs"),
            entries: previous.unwrap_or_default(),
        }
    }

    pub(super) fn open(
        &self,
        path: &str,
        bytes: u64,
        verified: &HashSet<String>,
    ) -> Option<Candidate> {
        let (digest, prior_bytes) = self.entries.get(path)?;
        if *prior_bytes != bytes || verified.contains(digest) {
            return None;
        }
        let file = storage::open_regular(&self.blobs.join(digest)).ok()?;
        Some(Candidate {
            digest: digest.clone(),
            file: Some(file),
        })
    }

    pub(super) fn remember(&self, id: &str) {
        if fs::create_dir_all(self.hint.parent().unwrap()).is_ok() {
            let _ = storage::write_json(&self.hint, &id);
        }
    }
}

fn hint_path(store: &Path, relative_path: &str) -> PathBuf {
    store.join("recent").join(format!(
        "{}.json",
        storage::sha256(relative_path.as_bytes())
    ))
}

pub(super) fn forget(
    store: &Path,
    relative_path: &str,
    selected: &std::collections::BTreeSet<&str>,
) -> crate::Result<()> {
    let hint = hint_path(store, relative_path);
    let saved = fs::read(&hint)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<String>(&bytes).ok());
    if saved.as_deref().is_some_and(|id| selected.contains(id)) {
        match fs::remove_file(hint) {
            Ok(()) => (),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

pub(super) struct Candidate {
    digest: String,
    file: Option<fs::File>,
}

impl Candidate {
    pub(super) fn compare(&mut self, expected: &[u8]) {
        let Some(file) = self.file.as_mut() else {
            return;
        };
        if !matches_prefix(file, expected).unwrap_or(false) {
            self.file = None;
        }
    }

    pub(super) fn matches(self, digest: &str) -> bool {
        self.digest == digest
            && self
                .file
                .is_some_and(|mut file| file.read(&mut [0]).is_ok_and(|count| count == 0))
    }
}

pub(super) fn matches_prefix(file: &mut impl Read, expected: &[u8]) -> std::io::Result<bool> {
    let mut buffer = [0; 64 * 1024];
    for mut remaining in expected.chunks(buffer.len()) {
        while !remaining.is_empty() {
            let count = file.read(&mut buffer[..remaining.len()])?;
            if count == 0 || buffer[..count] != remaining[..count] {
                return Ok(false);
            }
            remaining = &remaining[count..];
        }
    }
    Ok(true)
}
