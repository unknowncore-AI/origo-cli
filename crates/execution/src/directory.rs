//! Incremental native directory enumeration. A cursor owns an iterator in this
//! Workspace handle family, rather than rescanning a whole directory per page.
use crate::{filesystem::directory_entry, DirectoryEntry, DirectoryPage, Result, Workspace};
use std::collections::{HashMap, HashSet};
use cap_std::fs;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const MAX_SESSIONS: usize = 32;
const MAX_PAGE: usize = 1000;
const IDLE: Duration = Duration::from_secs(5 * 60);
static NEXT_SESSION: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Default)]
pub(crate) struct DirectoryCache {
    sessions: HashMap<String, CachedListing>,
    reaper_running: bool,
}

#[derive(Debug)]
struct CachedListing {
    listing: Arc<Mutex<Listing>>,
    touched: Instant,
}

#[derive(Debug)]
struct Listing {
    root: std::path::PathBuf,
    path: String,
    directory: std::path::PathBuf,
    iterator: Option<fs::ReadDir>,
    pending: Option<DirectoryEntry>,
    page: u64,
    previous: Option<DirectoryPage>,
    aliases: HashSet<std::path::PathBuf>,
}

impl Workspace {
    /// Native enumeration order, without whole-directory sorting or rescanning.
    /// Clones share cursors; reopened handles do not. A repeated latest cursor
    /// returns its original page. Older/evicted cursors explicitly expire.
    pub fn list_page(
        &self,
        path: &str,
        cursor: Option<&str>,
        max_entries: usize,
    ) -> Result<DirectoryPage> {
        if max_entries == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "directory page size must be positive",
            )
            .into());
        }
        let limit = max_entries.min(MAX_PAGE);
        let (id, requested, listing) = if let Some(cursor) = cursor {
            let (id, page) = cursor.rsplit_once('.').ok_or_else(expired)?;
            let requested = page.parse::<u64>().map_err(|_| expired())?;
            let mut cache = self.listings.lock().unwrap();
            cache.expire();
            let entry = cache.sessions.get_mut(id).ok_or_else(expired)?;
            entry.touched = Instant::now();
            (id.to_string(), requested, entry.listing.clone())
        } else {
            // Resolving and opening a slow directory must not lock listings
            // belonging to other Sessions in the same user workspace.
            let directory = self.resolve_existing(path)?;
            let iterator = self.open_directory(&directory)?.entries()?;
            let id = format!(
                "{:x}-{:x}",
                std::process::id(),
                NEXT_SESSION.fetch_add(1, Ordering::Relaxed)
            );
            (
                id,
                0,
                Arc::new(Mutex::new(Listing {
                    root: self.root.clone(),
                    path: path.into(),
                    directory,
                    iterator: Some(iterator),
                    pending: None,
                    page: 0,
                    previous: None,
                    aliases: crate::filesystem::research_aliases(&self.root)?,
                })),
            )
        };
        let mut current = listing.lock().unwrap();
        if current.root != self.root || current.path != path {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "directory cursor belongs to a different workspace or path",
            )
            .into());
        }
        if cursor.is_some() {
            if requested == current.page {
                return current.previous.clone().ok_or_else(|| expired().into());
            }
            if requested != current.page + 1 || current.iterator.is_none() {
                return Err(expired().into());
            }
        }
        let page = match current.read_page(&self.root, &id, requested, limit) {
            Ok(page) => page,
            Err(error) => {
                // Native iteration cannot rewind an incompletely read page.
                // Expire it rather than silently skip consumed entries on retry.
                current.iterator = None;
                current.pending = None;
                current.previous = None;
                drop(current);
                self.listings.lock().unwrap().sessions.remove(&id);
                return Err(error);
            }
        };
        drop(current);
        let mut cache = self.listings.lock().unwrap();
        if requested != 0 || page.next_cursor.is_some() {
            cache.sessions.insert(
                id,
                CachedListing {
                    listing,
                    touched: Instant::now(),
                },
            );
            cache.expire();
            cache.trim();
        }
        if !cache.sessions.is_empty() && !cache.reaper_running {
            let weak = Arc::downgrade(&self.listings);
            cache.reaper_running = true;
            // One cleanup thread owns only a Weak reference while asleep.
            if let Err(error) = thread::Builder::new()
                .name("directory-cursors".into())
                .spawn(move || {
                    let mut delay = IDLE;
                    loop {
                        thread::sleep(delay);
                        let Some(cache) = weak.upgrade() else {
                            break;
                        };
                        let mut cache = cache.lock().unwrap();
                        cache.expire();
                        cache.trim();
                        if cache.sessions.is_empty() {
                            cache.reaper_running = false;
                            break;
                        }
                        delay = cache
                            .sessions
                            .values()
                            .filter(|entry| Arc::strong_count(&entry.listing) == 1)
                            .map(|entry| IDLE.saturating_sub(entry.touched.elapsed()))
                            .min()
                            .unwrap_or(IDLE);
                    }
                })
            {
                cache.reaper_running = false;
                return Err(error.into());
            }
        }
        Ok(page)
    }
}

impl Listing {
    fn read_page(
        &mut self,
        root: &std::path::Path,
        id: &str,
        requested: u64,
        limit: usize,
    ) -> Result<DirectoryPage> {
        let mut entries = Vec::with_capacity(limit);
        if let Some(entry) = self.pending.take() {
            entries.push(entry);
        }
        let iterator = self.iterator.as_mut().expect("active listing");
        while entries.len() < limit {
            match next_entry(root, &self.directory, iterator, &self.aliases)? {
                Some(entry) => entries.push(entry),
                None => break,
            }
        }
        self.pending = next_entry(root, &self.directory, iterator, &self.aliases)?;
        let next_cursor = if self.pending.is_some() {
            Some(format!("{id}.{}", requested + 1))
        } else {
            // Release the OS directory handle immediately. One last page
            // remains cached so a lost final response can be retrieved.
            self.iterator = None;
            None
        };
        let page = DirectoryPage {
            path: self.path.clone(),
            entries,
            next_cursor,
        };
        self.page = requested;
        self.previous = Some(page.clone());
        Ok(page)
    }
}

impl DirectoryCache {
    fn expire(&mut self) {
        self.sessions.retain(|_, entry| {
            Arc::strong_count(&entry.listing) > 1 || entry.touched.elapsed() < IDLE
        });
    }

    fn trim(&mut self) {
        // An in-flight page retains its iterator even when many other Sessions
        // start listing. Idle cursors remain bounded; no disk IO holds this map.
        while self.sessions.len() > MAX_SESSIONS {
            let oldest = self
                .sessions
                .iter()
                .filter(|(_, entry)| Arc::strong_count(&entry.listing) == 1)
                .min_by_key(|(_, entry)| entry.touched)
                .map(|(id, _)| id.clone());
            let Some(oldest) = oldest else {
                break;
            };
            self.sessions.remove(&oldest);
        }
    }
}

fn next_entry(
    root: &std::path::Path,
    parent: &std::path::Path,
    iterator: &mut fs::ReadDir,
    aliases: &HashSet<std::path::PathBuf>,
) -> Result<Option<DirectoryEntry>> {
    loop {
        let Some(item) = iterator.next() else {
            return Ok(None);
        };
        if item.as_ref().is_ok_and(|entry| aliases.contains(&parent.join(entry.file_name()))) { continue; }
        match item.and_then(|item| {
            directory_entry(root, parent, item).map_err(|error| match error {
                crate::ExecutionError::Io(error) => error,
                error => io::Error::other(error.to_string()),
            })
        }) {
            Ok(entry) => return Ok(Some(entry)),
            // Files may disappear during a long live enumeration. A directory
            // listing is not a versioned filesystem snapshot.
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        }
    }
}

fn expired() -> io::Error {
    io::Error::new(
        io::ErrorKind::NotFound,
        "directory cursor expired; restart listing without a cursor",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn a_busy_cursor_does_not_block_another_directory_or_expire_in_flight() {
        let temporary = tempfile::tempdir().unwrap();
        let workspace = Workspace::open(temporary.path()).unwrap();
        for id in 0..4 {
            workspace.write(&format!("slow/{id}"), b"x", None).unwrap();
        }
        workspace.write("fast/result.txt", b"ready", None).unwrap();
        let cursor = workspace
            .list_page("slow", None, 1)
            .unwrap()
            .next_cursor
            .unwrap();
        let id = cursor.rsplit_once('.').unwrap().0.to_owned();
        let listing = workspace.listings.lock().unwrap().sessions[&id]
            .listing
            .clone();
        // Hold the iterator as a directory worker would while waiting on IO.
        let reading = listing.lock().unwrap();
        let (started, observed) = mpsc::channel();
        let reader = workspace.clone();
        let slow = thread::spawn(move || {
            started.send(()).unwrap();
            reader.list_page("slow", Some(&cursor), 1)
        });
        observed.recv().unwrap();
        let (sender, completed) = mpsc::channel();
        let reader = workspace.clone();
        let fast = thread::spawn(move || sender.send(reader.list_page("fast", None, 1)).unwrap());
        let result = completed.recv_timeout(Duration::from_secs(2));
        // Idle-cursor pressure also cannot remove the in-flight iterator.
        for _ in 0..MAX_SESSIONS + 1 {
            workspace.list_page("slow", None, 1).unwrap();
        }
        assert!(workspace
            .listings
            .lock()
            .unwrap()
            .sessions
            .contains_key(&id));
        drop(reading);
        assert!(slow.join().unwrap().is_ok());
        fast.join().unwrap();
        assert_eq!(result.unwrap().unwrap().entries[0].path, "fast/result.txt");
    }
}
