use crate::{storage::FileTarget, Result, Workspace};
use cap_std::fs::{Dir, Metadata, ReadDir};
use ignore::{
    gitignore::{Gitignore, GitignoreBuilder},
    Match,
};
use std::{
    io::{self, BufRead, BufReader},
    path::{Path, PathBuf},
    sync::Arc,
};

pub(super) struct Entry {
    pub path: PathBuf,
    pub metadata: Metadata,
    pub target: Option<FileTarget>,
    pub ignore_error: bool,
}

pub(super) struct WalkError {
    pub path: PathBuf,
}

pub(super) struct Walk<'a> {
    workspace: &'a Workspace,
    selected: PathBuf,
    include_hidden: bool,
    respect_ignore: bool,
    root: Option<Entry>,
    frames: Vec<Frame>,
}

struct Frame {
    directory: Arc<Dir>,
    path: PathBuf,
    entries: ReadDir,
    rules: Arc<Rules>,
}

struct Rules {
    parent: Option<Arc<Rules>>,
    matchers: [Gitignore; 3],
}

impl Rules {
    fn load(
        workspace: &Workspace,
        path: &Path,
        parent: Option<Arc<Self>>,
        enabled: bool,
    ) -> (Arc<Self>, bool) {
        let mut failed = false;
        let matchers = [".ignore", ".gitignore", ".git/info/exclude"].map(|name| {
            if !enabled || workspace.is_private_path(&path.join(name)) {
                return Gitignore::empty();
            }
            let mut builder = GitignoreBuilder::new(path);
            let selected = path.join(name);
            let relative = selected
                .strip_prefix(workspace.root())
                .expect("workspace ignore file");
            let source = match workspace.open_read(&relative.to_string_lossy()) {
                Ok(file) => file,
                Err(crate::ExecutionError::Io(error))
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                    ) =>
                {
                    return Gitignore::empty()
                }
                Err(_) => {
                    failed = true;
                    return Gitignore::empty();
                }
            };
            for (index, line) in BufReader::new(source).lines().enumerate() {
                let Ok(line) = line else {
                    failed = true;
                    break;
                };
                let line = if index == 0 {
                    line.trim_start_matches('\u{feff}')
                } else {
                    &line
                };
                if builder.add_line(Some(path.join(name)), line).is_err() {
                    failed = true;
                }
            }
            builder.build().unwrap_or_else(|_| {
                failed = true;
                Gitignore::empty()
            })
        });
        (Arc::new(Self { parent, matchers }), failed)
    }

    fn matched(&self, path: &Path, directory: bool) -> Match<()> {
        for kind in 0..3 {
            let mut rules = Some(self);
            while let Some(current) = rules {
                let matched = current.matchers[kind].matched(path, directory);
                if !matched.is_none() {
                    return matched.map(|_| ());
                }
                rules = current.parent.as_deref();
            }
        }
        Match::None
    }
}

impl<'a> Walk<'a> {
    pub fn new(
        workspace: &'a Workspace,
        selected: PathBuf,
        include_hidden: bool,
        respect_ignore: bool,
    ) -> Result<Self> {
        let directory = workspace.root_directory.clone();
        let (rules, ignore_error) = Rules::load(workspace, workspace.root(), None, respect_ignore);
        let root = Entry {
            path: workspace.root().to_owned(),
            metadata: directory.dir_metadata()?,
            target: None,
            ignore_error,
        };
        let frame = Frame {
            entries: directory.entries()?,
            directory,
            path: root.path.clone(),
            rules,
        };
        Ok(Self {
            workspace,
            selected,
            include_hidden,
            respect_ignore,
            root: Some(root),
            frames: vec![frame],
        })
    }
}

impl Iterator for Walk<'_> {
    type Item = std::result::Result<Entry, WalkError>;

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(root) = self.root.take() {
            if root.path.starts_with(&self.selected) {
                return Some(Ok(root));
            }
            if root.ignore_error {
                return Some(Err(WalkError { path: root.path }));
            }
        }
        loop {
            let frame = self.frames.last_mut()?;
            let entry = match frame.entries.next() {
                None => {
                    self.frames.pop();
                    continue;
                }
                Some(Err(_)) => {
                    return Some(Err(WalkError {
                        path: frame.path.clone(),
                    }))
                }
                Some(Ok(entry)) => entry,
            };
            let path = frame.path.join(entry.file_name());
            if !(path.starts_with(&self.selected) || self.selected.starts_with(&path))
                || self.workspace.is_private_path(&path)
            {
                continue;
            }
            let metadata = match entry.metadata() {
                Ok(value) => value,
                Err(_) => return Some(Err(WalkError { path })),
            };
            let matched = frame.rules.matched(&path, metadata.is_dir());
            if matched.is_ignore()
                || (!self.include_hidden && matched.is_none() && hidden(&path, &metadata))
            {
                continue;
            }
            let target = FileTarget {
                directory: frame.directory.clone(),
                name: entry.file_name(),
                path: path.clone(),
            };
            let mut ignore_error = false;
            if metadata.is_dir() {
                let directory = match entry.open_dir() {
                    Ok(value) => Arc::new(value),
                    Err(_) => return Some(Err(WalkError { path })),
                };
                let (rules, failed) = Rules::load(
                    self.workspace,
                    &path,
                    Some(frame.rules.clone()),
                    self.respect_ignore,
                );
                ignore_error = failed;
                let entries = match directory.entries() {
                    Ok(value) => value,
                    Err(_) => return Some(Err(WalkError { path })),
                };
                self.frames.push(Frame {
                    directory,
                    path: path.clone(),
                    entries,
                    rules,
                });
            }
            if path.starts_with(&self.selected) {
                return Some(Ok(Entry {
                    path,
                    metadata,
                    target: Some(target),
                    ignore_error,
                }));
            }
            if ignore_error {
                return Some(Err(WalkError { path }));
            }
        }
    }
}

fn hidden(path: &Path, metadata: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use cap_std::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_HIDDEN;
        if metadata.file_attributes() & FILE_ATTRIBUTE_HIDDEN != 0 {
            return true;
        }
    }
    #[cfg(not(windows))]
    let _ = metadata;
    path.file_name()
        .is_some_and(|name| name.as_encoded_bytes().starts_with(b"."))
}
