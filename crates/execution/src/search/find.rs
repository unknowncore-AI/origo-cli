use super::{add_issue, invalid, relative, Walk, MAX_RESULTS};
use crate::{DirectoryEntry, EntryKind, FileFindRequest, FileFindResult, Result, Workspace};

impl Workspace {
    /// Find workspace-relative names across every file format without opening
    /// file content. Directories and symlinks are returned, never followed.
    /// `files_examined` counts visited non-directory entries, matched or not.
    pub fn find(&self, request: &FileFindRequest) -> Result<FileFindResult> {
        self.find_with_cancel(request, || false)
    }

    /// Share content search's workspace-scoped ignore rules and traversal.
    /// Cancellation returns the discovered entries and an explicit partial flag.
    pub fn find_with_cancel<F: Fn() -> bool>(
        &self,
        request: &FileFindRequest,
        is_cancelled: F,
    ) -> Result<FileFindResult> {
        if request.query.is_empty() {
            return Err(invalid("file query must not be empty"));
        }
        if request.max_results == 0 {
            return Err(invalid("file result limit must be positive"));
        }
        let selected = self.resolve_existing(&request.path)?;
        let query = if request.case_sensitive {
            request.query.clone()
        } else {
            request.query.to_lowercase()
        };
        let limit = (request.max_results as usize).min(MAX_RESULTS);
        let mut result = FileFindResult::default();
        let walker = Walk::new(
            self,
            selected,
            request.include_hidden,
            request.respect_ignore,
        )?;
        for entry in walker {
            if is_cancelled() {
                issue(
                    &mut result,
                    request.path.clone(),
                    "cancelled",
                    "File discovery was cancelled before the selected tree was fully visited"
                        .into(),
                );
                break;
            }
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    let path = relative(self.root(), &error.path)
                        .unwrap_or_else(|| request.path.clone());
                    issue(
                        &mut result,
                        path,
                        "walk_error",
                        "A workspace entry could not be read".into(),
                    );
                    continue;
                }
            };
            let kind = entry.metadata.file_type();
            if !kind.is_dir() {
                result.files_examined += 1;
            }
            let Some(path) = relative(self.root(), &entry.path) else {
                issue(
                    &mut result,
                    request.path.clone(),
                    "non_utf8_path",
                    "An entry has a path that the UTF-8 file API cannot represent".into(),
                );
                continue;
            };
            if entry.ignore_error {
                issue(
                    &mut result,
                    path.clone(),
                    "ignore_rules",
                    "Some ignore rules could not be read or parsed; valid rules still apply".into(),
                );
            }
            if path == "." {
                continue;
            }
            let matched = if request.case_sensitive {
                path.contains(&query)
            } else {
                path.to_lowercase().contains(&query)
            };
            if !matched {
                continue;
            }
            // Inspect one additional match so an exact page-size result can
            // still report complete discovery, unlike stopping at the limit.
            if result.entries.len() == limit {
                result.truncated = true;
                result.incomplete = true;
                break;
            }
            let metadata = entry.metadata;
            let kind = if kind.is_symlink() {
                EntryKind::Symlink
            } else if kind.is_dir() {
                EntryKind::Directory
            } else if kind.is_file() {
                EntryKind::File
            } else {
                EntryKind::Other
            };
            result.entries.push(DirectoryEntry {
                path,
                kind,
                size_bytes: metadata.len(),
            });
        }
        Ok(result)
    }
}

fn issue(result: &mut FileFindResult, path: String, kind: &str, message: String) {
    result.incomplete = true;
    add_issue(
        &mut result.issues,
        &mut result.truncated,
        path,
        kind,
        message,
    );
}
