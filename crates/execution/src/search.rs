//! Workspace name discovery and line-oriented content search.
mod find;
mod walk;
use walk::Walk;
use crate::{
    Result, Workspace, WorkspaceSearchIssue, WorkspaceSearchMatch, WorkspaceSearchRequest,
    WorkspaceSearchResult,
};
use grep_regex::RegexMatcherBuilder;
use grep_searcher::{BinaryDetection, MmapChoice, Searcher, SearcherBuilder, Sink, SinkMatch};
use ignore::overrides::OverrideBuilder;
use std::{
    fs::File,
    io::{self, Read},
    path::Path,
};

const MAX_RESULTS: usize = 1000;
const MAX_LINE_BYTES: usize = 16 * 1024;
const MAX_TEXT_BYTES: usize = 4 * 1024 * 1024;
const MAX_ISSUES: usize = 64;

impl Workspace {
    /// Search regular files with literal or Rust-regex line matching. Paths in
    /// results are relative to this workspace; line numbers start at one and
    /// byte offsets refer to the original file, with no encoding conversion.
    ///
    /// `glob` uses ignore's override syntax against workspace-relative paths,
    /// but does not override ignore/hidden filtering. Ignore rules outside the
    /// workspace and global Git configuration are deliberately not consulted.
    /// Symlinks encountered during traversal are counted and not followed.
    ///
    /// Results cap at 1000 lines, 16 KiB per display line, 4 MiB of display text,
    /// and 64 issues. Display truncation does not affect matching of a full line.
    /// The streaming reader grows to fit a complete input line, independent of
    /// the display budget. Binary detection uses NUL bytes; detected binary
    /// files produce no matches. No claim is made about unvisited file suffixes.
    pub fn search(&self, request: &WorkspaceSearchRequest) -> Result<WorkspaceSearchResult> {
        self.search_with_cancel(request, || false)
    }

    /// Check cancellation between directory entries and before every buffered
    /// file read. Cancellation returns collected matches with `incomplete` and
    /// a `cancelled` issue. The caller owns scheduling and durable tool state.
    pub fn search_with_cancel<F: Fn() -> bool>(
        &self,
        request: &WorkspaceSearchRequest,
        is_cancelled: F,
    ) -> Result<WorkspaceSearchResult> {
        if request.pattern.is_empty() {
            return Err(invalid("search pattern must not be empty"));
        }
        if request.pattern.contains(['\n', '\r']) {
            return Err(invalid("search patterns must match within one line"));
        }
        if request.max_results == 0 || request.max_line_bytes == 0 {
            return Err(invalid(
                "search result and display-line limits must be positive",
            ));
        }
        let limit = (request.max_results as usize).min(MAX_RESULTS);
        let line_limit = (request.max_line_bytes as usize).min(MAX_LINE_BYTES);
        let matcher = RegexMatcherBuilder::new()
            .fixed_strings(!request.regex)
            .case_insensitive(!request.case_sensitive)
            .multi_line(true)
            .crlf(true)
            .line_terminator(Some(b'\n'))
            .size_limit(8 * 1024 * 1024)
            .dfa_size_limit(4 * 1024 * 1024)
            .build(&request.pattern)
            .map_err(|error| invalid(&format!("invalid search pattern: {error}")))?;
        let selected = self.resolve_existing(&request.path)?;
        if !selected.is_dir() && !selected.is_file() {
            return Err(invalid("search path must be a regular file or directory"));
        }
        let mut glob = OverrideBuilder::new(self.root());
        if let Some(pattern) = &request.glob {
            if pattern.is_empty() {
                return Err(invalid("search glob must not be empty"));
            }
            glob.add(pattern)
                .map_err(|error| invalid(&format!("invalid search glob: {error}")))?;
        }
        let glob = glob
            .build()
            .map_err(|error| invalid(&format!("invalid search glob: {error}")))?;
        let walker = Walk::new(
            self,
            selected,
            request.include_hidden,
            request.respect_ignore,
        )?;
        let mut searcher = SearcherBuilder::new()
            .line_number(true)
            .multi_line(false)
            .memory_map(MmapChoice::never())
            .bom_sniffing(false)
            .binary_detection(BinaryDetection::quit(b'\0'))
            .build();
        let mut result = WorkspaceSearchResult::default();
        let mut text_bytes = 0;
        for entry in walker {
            if is_cancelled() {
                cancel(&mut result, &request.path);
                break;
            }
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    result.files_failed += 1;
                    result.incomplete = true;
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
            let Some(path) = relative(self.root(), &entry.path) else {
                result.files_failed += 1;
                result.incomplete = true;
                issue(
                    &mut result,
                    request.path.clone(),
                    "non_utf8_path",
                    "An entry has a path that the UTF-8 file API cannot represent".into(),
                );
                continue;
            };
            if entry.ignore_error {
                result.incomplete = true;
                issue(
                    &mut result,
                    path.clone(),
                    "ignore_rules",
                    "Some ignore rules could not be read or parsed; valid rules still apply".into(),
                );
            }
            let kind = entry.metadata.file_type();
            if kind.is_dir() {
                continue;
            }
            if glob.matched(&entry.path, false).is_ignore() {
                continue;
            }
            if kind.is_symlink() {
                result.files_skipped_symlink += 1;
                result.incomplete = true;
                continue;
            }
            if !kind.is_file() {
                result.files_failed += 1;
                result.incomplete = true;
                issue(
                    &mut result,
                    path,
                    "unsupported_file",
                    "Search skips non-regular files".into(),
                );
                continue;
            }
            let file = match entry.target.as_ref().expect("file target").open() {
                Ok(file) => file,
                Err(error) => {
                    result.files_failed += 1;
                    result.incomplete = true;
                    issue(
                        &mut result,
                        path,
                        "open_error",
                        match error {
                            crate::ExecutionError::Io(error) => {
                                format!("File could not be opened: {}", error.kind())
                            }
                            _ => "File no longer resolves to a regular workspace file".into(),
                        },
                    );
                    continue;
                }
            };
            let mut reader = CancellableReader {
                file,
                is_cancelled: &is_cancelled,
                cancelled: false,
            };
            let mut sink = Matches {
                path: &path,
                limit: limit - result.matches.len(),
                line_limit,
                byte_limit: MAX_TEXT_BYTES - text_bytes,
                matches: Vec::new(),
                bytes: 0,
                limit_reached: false,
                binary: false,
                invalid_utf8: false,
            };
            result.files_searched += 1;
            let searched = searcher.search_reader(&matcher, &mut reader, &mut sink);
            if sink.binary {
                result.files_skipped_binary += 1;
                result.incomplete = true;
                continue; // discard any matches preceding the detected binary byte
            }
            if sink.invalid_utf8 {
                result.files_failed += 1;
                result.incomplete = true;
                issue(
                    &mut result,
                    path.clone(),
                    "non_utf8_text",
                    "A matching line is not UTF-8; this file's matches were omitted".into(),
                );
            } else {
                text_bytes += sink.bytes;
                result.truncated |= sink.matches.iter().any(|matched| matched.text_truncated);
                result.matches.append(&mut sink.matches);
            }
            if reader.cancelled {
                cancel(&mut result, &path);
                break;
            }
            if let Err(error) = searched {
                result.files_failed += 1;
                result.incomplete = true;
                issue(
                    &mut result,
                    path,
                    "search_error",
                    format!("File search did not finish: {error}"),
                );
                continue;
            }
            if sink.limit_reached {
                result.truncated = true;
                result.incomplete = true;
                break;
            }
        }
        Ok(result)
    }
}

// Starting at the workspace root preserves ancestor ignore rules for a scoped
// query. Prune unrelated branches and return only the requested subtree.
struct CancellableReader<'a, F> {
    file: File,
    is_cancelled: &'a F,
    cancelled: bool,
}

impl<F: Fn() -> bool> Read for CancellableReader<'_, F> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        if (self.is_cancelled)() {
            self.cancelled = true;
            // Interrupted is retried by many buffered readers; use a distinct
            // failure and let the owner return an explicit partial result.
            return Err(io::Error::other("search cancelled"));
        }
        self.file.read(bytes)
    }
}

struct Matches<'a> {
    path: &'a str,
    limit: usize,
    line_limit: usize,
    byte_limit: usize,
    matches: Vec<WorkspaceSearchMatch>,
    bytes: usize,
    limit_reached: bool,
    binary: bool,
    invalid_utf8: bool,
}

impl Sink for Matches<'_> {
    type Error = io::Error;

    fn matched(&mut self, _: &Searcher, matched: &SinkMatch<'_>) -> io::Result<bool> {
        if self.matches.len() >= self.limit || self.bytes >= self.byte_limit {
            self.limit_reached = true;
            return Ok(false);
        }
        let bytes = matched.bytes();
        let bytes = bytes.strip_suffix(b"\n").unwrap_or(bytes);
        let bytes = bytes.strip_suffix(b"\r").unwrap_or(bytes);
        let Ok(text) = std::str::from_utf8(bytes) else {
            self.invalid_utf8 = true;
            return Ok(false);
        };
        let mut end = text
            .len()
            .min(self.line_limit)
            .min(self.byte_limit - self.bytes);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        self.bytes += end;
        self.matches.push(WorkspaceSearchMatch {
            path: self.path.into(),
            line_number: matched.line_number().expect("line numbers enabled"),
            byte_offset: matched.absolute_byte_offset(),
            text: text[..end].into(),
            text_truncated: end < text.len(),
        });
        Ok(true)
    }

    fn binary_data(&mut self, _: &Searcher, _: u64) -> io::Result<bool> {
        self.binary = true;
        Ok(false)
    }
}

fn invalid(message: &str) -> crate::ExecutionError {
    io::Error::new(io::ErrorKind::InvalidInput, message).into()
}

fn relative(root: &Path, path: &Path) -> Option<String> {
    let parts = path
        .strip_prefix(root)
        .ok()?
        .iter()
        .map(|part| part.to_str())
        .collect::<Option<Vec<_>>>()?;
    Some(if parts.is_empty() {
        ".".into()
    } else {
        parts.join("/")
    })
}

fn cancel(result: &mut WorkspaceSearchResult, path: &str) {
    result.incomplete = true;
    issue(
        result,
        path.into(),
        "cancelled",
        "Search was cancelled before all selected text was scanned".into(),
    );
}

fn issue(result: &mut WorkspaceSearchResult, path: String, kind: &str, message: String) {
    add_issue(
        &mut result.issues,
        &mut result.truncated,
        path,
        kind,
        message,
    );
}

fn add_issue(
    issues: &mut Vec<WorkspaceSearchIssue>,
    truncated: &mut bool,
    path: String,
    kind: &str,
    message: String,
) {
    let item = WorkspaceSearchIssue {
        path,
        kind: kind.into(),
        message,
    };
    if issues.len() < MAX_ISSUES {
        issues.push(item);
    } else {
        *truncated = true;
        issues[MAX_ISSUES - 1] = if kind == "cancelled" {
            item
        } else {
            WorkspaceSearchIssue {
                path: ".".into(),
                kind: "issues_truncated".into(),
                message: "Additional search issues were omitted".into(),
            }
        };
    }
}
