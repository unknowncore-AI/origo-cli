//! Local, bounded Git projections. Git remains the source of repository state.
//!
//! Uses the documented porcelain v2 NUL format and fixed pretty placeholders:
//! https://git-scm.com/docs/git-status#_porcelain_format_version_2
//! https://git-scm.com/docs/pretty-formats

use crate::{platform, process, ExecutionError, Result, Workspace};
use aros_protocol::{GitDiff, GitLog, GitLogEntry, GitStatus, GitStatusEntry};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub const MAX_GIT_STATUS_ENTRIES: usize = 10_000;
pub const MAX_GIT_LOG_ENTRIES: usize = 1_000;
pub const MAX_GIT_DIFF_BYTES: usize = 4 * 1024 * 1024;
const MAX_RECORD_BYTES: usize = 8 * 1024 * 1024;
const MAX_METADATA_BYTES: usize = 64 * 1024;
const QUERY_TIMEOUT: Duration = Duration::from_secs(30);

impl Workspace {
    /// Read local branch/HEAD and index/worktree state. Paths are relative to
    /// this workspace, including when cwd is a repository subdirectory.
    /// max_entries must be 1..=MAX_GIT_STATUS_ENTRIES. Entries are parsed while
    /// streaming; an additional 8 MiB raw-output budget bounds large records.
    /// Non-repositories return repository_root=None. Bare repositories and
    /// repositories rooted outside this workspace are rejected.
    ///
    /// Queries disable optional index writes, fsmonitor, and external content
    /// filters. Filtered files therefore use their raw working-tree content.
    /// Each Git subprocess has a 30-second timeout and cannot fetch objects.
    /// This synchronous API should run on a blocking worker in async callers.
    pub fn git_status(&self, cwd: &str, max_entries: usize) -> Result<GitStatus> {
        check_limit("max_entries", max_entries, MAX_GIT_STATUS_ENTRIES)?;
        let Some(repo) = self.git_repository(cwd)? else {
            return Ok(GitStatus::default());
        };
        let mut command = self.git_command(&repo.root)?;
        self.disable_content_filters(&repo, &mut command)?;
        command.args([
            "status",
            "--porcelain=v2",
            "-z",
            "--branch",
            "--ahead-behind",
            "--untracked-files=all",
            "--ignored=no",
            "--renames",
        ]);
        let mut result = GitStatus {
            repository_root: Some(repo.relative.clone()),
            ..GitStatus::default()
        };
        let mut rename: Option<GitStatusEntry> = None;
        result.truncated = read_records(command, "status", |record| {
            if let Some(mut entry) = rename.take() {
                entry.original_path = Some(repo.entry_path(record)?);
                result.entries.push(entry);
                return Ok(true);
            }
            if record.starts_with(b"# ") {
                parse_header(record, &mut result)?;
                return Ok(true);
            }
            if result.entries.len() == max_entries {
                return Ok(false);
            }
            let (entry, is_rename) = parse_status_entry(record, &repo)?;
            if is_rename {
                rename = Some(entry);
            } else {
                result.entries.push(entry);
            }
            Ok(true)
        })?;
        if rename.is_some() && !result.truncated {
            return Err(invalid_data(
                "Git rename record is missing its original path",
            ));
        }
        Ok(result)
    }

    /// Read a raw, uncolored patch for the index (staged=true) or working tree.
    /// path, when supplied, is a literal workspace-relative file/directory,
    /// including deleted paths. It is never interpreted as a Git pathspec.
    /// max_bytes must be 1..=MAX_GIT_DIFF_BYTES. UTF-8 characters cut by the
    /// budget are omitted; invalid UTF-8 inside the patch is an explicit error.
    /// External diff/textconv/clean/process commands are disabled.
    pub fn git_diff(
        &self,
        cwd: &str,
        staged: bool,
        path: Option<&str>,
        max_bytes: usize,
    ) -> Result<GitDiff> {
        check_limit("max_bytes", max_bytes, MAX_GIT_DIFF_BYTES)?;
        // Validate the logical path even when there is no repository.
        let path = path.map(relative_path).transpose()?;
        let Some(repo) = self.git_repository(cwd)? else {
            return Ok(GitDiff::default());
        };
        let mut command = self.git_command(&repo.root)?;
        self.disable_content_filters(&repo, &mut command)?;
        command.args(["diff", "--no-ext-diff", "--no-textconv", "--no-color"]);
        if staged {
            command.arg("--cached");
        }
        command.arg("--");
        if let Some(path) = path {
            let absolute = self.root.join(path);
            let selected = absolute.strip_prefix(&repo.root).map_err(|_| {
                invalid_input("Git diff path must belong to the selected repository")
            })?;
            command.arg(if selected.as_os_str().is_empty() {
                Path::new(".")
            } else {
                selected
            });
        }
        let output = capture(command, max_bytes)?;
        output.check("diff")?;
        let mut bytes = output.bytes;
        match std::str::from_utf8(&bytes) {
            Ok(_) => (),
            Err(error) if output.stopped && error.error_len().is_none() => {
                bytes.truncate(error.valid_up_to());
            }
            Err(_) => return Err(invalid_data(
                "Git diff contains non-UTF-8 content; use shell or binary file reads for this patch",
            )),
        }
        Ok(GitDiff {
            repository_root: Some(repo.relative),
            text: String::from_utf8(bytes).expect("validated UTF-8"),
            truncated: output.stopped,
        })
    }

    /// Read recent HEAD commits without fetching, signature verification or
    /// external tools. max_entries must be 1..=MAX_GIT_LOG_ENTRIES. The same
    /// 8 MiB streaming budget as status bounds unusually large commit fields.
    /// An unborn branch returns an empty list with its repository_root present.
    pub fn git_log(&self, cwd: &str, max_entries: usize) -> Result<GitLog> {
        check_limit("max_entries", max_entries, MAX_GIT_LOG_ENTRIES)?;
        let Some(repo) = self.git_repository(cwd)? else {
            return Ok(GitLog::default());
        };
        let mut result = GitLog {
            repository_root: Some(repo.relative),
            ..GitLog::default()
        };
        let mut head = self.git_command(&repo.root)?;
        head.args(["rev-parse", "--verify", "--quiet", "HEAD"]);
        let head = capture(head, MAX_METADATA_BYTES)?;
        if head.code == Some(1) && !head.stopped && head.stderr.is_empty() {
            return Ok(result);
        }
        head.check_complete("resolve HEAD")?;
        let mut command = self.git_command(&repo.root)?;
        command.args([
            "log",
            "-z",
            "--no-decorate",
            "--no-show-signature",
            "--no-notes",
            "--no-patch",
            "--no-color",
            "--encoding=UTF-8",
            "--format=%H%x00%an%x00%ae%x00%aI%x00%s",
        ]);
        command
            .arg(format!("--max-count={}", max_entries + 1))
            .arg("HEAD")
            .arg("--");
        let mut fields = Vec::with_capacity(5);
        result.truncated = read_records(command, "log", |record| {
            if result.entries.len() == max_entries {
                return Ok(false);
            }
            fields.push(utf8(record)?.to_owned());
            if fields.len() == 5 {
                let mut fields = std::mem::take(&mut fields).into_iter();
                result.entries.push(GitLogEntry {
                    commit_id: fields.next().unwrap(),
                    author_name: fields.next().unwrap(),
                    author_email: fields.next().unwrap(),
                    authored_at: fields.next().unwrap(),
                    subject: fields.next().unwrap(),
                });
            }
            Ok(true)
        })?;
        if !result.truncated && !fields.is_empty() {
            return Err(invalid_data("Git log ended within a commit record"));
        }
        Ok(result)
    }

    fn git_repository(&self, cwd: &str) -> Result<Option<Repository>> {
        let cwd = self.resolve_existing(cwd)?;
        if !cwd.is_dir() {
            return Err(invalid_input("Git cwd must be a workspace directory"));
        }
        let mut command = self.git_command(&cwd)?;
        command.args(["rev-parse", "--is-bare-repository"]);
        let output = capture(command, MAX_METADATA_BYTES)?;
        if !output.success && output.stderr.starts_with("fatal: not a git repository") {
            return Ok(None);
        }
        output.check_complete("discover repository")?;
        if output.bytes == b"true\n" {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "bare Git repositories have no workspace; select a working-tree repository",
            )
            .into());
        }
        let mut command = self.git_command(&cwd)?;
        command.args(["rev-parse", "--show-toplevel"]);
        let output = capture(command, MAX_METADATA_BYTES)?;
        output.check_complete("locate working tree")?;
        let root = utf8(output.bytes.strip_suffix(b"\n").unwrap_or(&output.bytes))?;
        let root = std::fs::canonicalize(root)?;
        let relative = root.strip_prefix(&self.root).map_err(|_| {
            invalid_input(
                "Git repository root is outside this workspace; select a repository inside it",
            )
        })?;
        let relative = portable_path(relative)?;
        Ok(Some(Repository { root, relative }))
    }

    fn git_command(&self, cwd: &Path) -> Result<Command> {
        // These projections never need filesystem writes. A fully read-only
        // process view also avoids inspecting every writable asset for shared
        // hard links on each status/log/diff subprocess.
        let mut query_workspace = self.clone();
        if query_workspace.write_roots.is_some() {
            query_workspace.write_roots = Some(Vec::new());
        }
        let argv = query_workspace.scoped_argv(&["git".into()], false)?;
        let mut command = Command::new(&argv[0]);
        command.args(&argv[1..]);
        command
            .current_dir(cwd)
            .env_clear()
            .envs(process::base_environment(&self.root));
        // Prevent host Git routing, lazy partial-clone fetches and credential
        // prompts. Explicitly block transports for older Git as well.
        command
            .env("LC_ALL", "C")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_ALLOW_PROTOCOL", "")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env(
                "GIT_CONFIG_GLOBAL",
                if cfg!(windows) { "NUL" } else { "/dev/null" },
            );
        command.args([
            "--no-pager",
            "--no-optional-locks",
            "--literal-pathspecs",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.quotePath=false",
        ]);
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        Ok(command)
    }

    fn disable_content_filters(&self, repo: &Repository, command: &mut Command) -> Result<()> {
        let mut config = self.git_command(&repo.root)?;
        config.args([
            "config",
            "--null",
            "--name-only",
            "--get-regexp",
            r"^filter\..*\.(clean|process|required)$",
        ]);
        // Configuration values are neither executed nor exposed. This smaller
        // limit also keeps command lines within Windows' native argv budget.
        let output = capture(config, 8 * 1024)?;
        if output.code == Some(1) && !output.stopped && output.stderr.is_empty() {
            return Ok(());
        }
        output.check_complete("inspect content filters")?;
        for key in output
            .bytes
            .split(|byte| *byte == 0)
            .filter(|key| !key.is_empty())
        {
            let key = utf8(key)?;
            command.arg("-c").arg(format!(
                "{key}={}",
                if key.ends_with(".required") {
                    "false"
                } else {
                    ""
                }
            ));
        }
        Ok(())
    }
}

struct Repository {
    root: PathBuf,
    relative: String,
}

impl Repository {
    fn entry_path(&self, record: &[u8]) -> Result<String> {
        let path = utf8(record)?;
        // Porcelain paths are rooted at the repository. Do not canonicalize:
        // removed paths and the names of tracked symlinks must remain visible.
        let path = relative_path(path)?;
        let root = if self.relative == "." {
            Path::new("")
        } else {
            Path::new(&self.relative)
        };
        portable_path(&root.join(path))
    }
}

fn parse_header(record: &[u8], result: &mut GitStatus) -> Result<()> {
    let header = utf8(record)?;
    if let Some(head) = header.strip_prefix("# branch.oid ") {
        result.head = (head != "(initial)").then(|| head.to_owned());
    } else if let Some(branch) = header.strip_prefix("# branch.head ") {
        result.branch = (branch != "(detached)").then(|| branch.to_owned());
    } else if let Some(upstream) = header.strip_prefix("# branch.upstream ") {
        result.upstream = Some(upstream.to_owned());
    } else if let Some(counts) = header.strip_prefix("# branch.ab +") {
        let (ahead, behind) = counts
            .split_once(" -")
            .ok_or_else(|| invalid_data("invalid Git ahead/behind header"))?;
        result.ahead = Some(
            ahead
                .parse()
                .map_err(|_| invalid_data("invalid Git ahead count"))?,
        );
        result.behind = Some(
            behind
                .parse()
                .map_err(|_| invalid_data("invalid Git behind count"))?,
        );
    }
    Ok(())
}

fn parse_status_entry(record: &[u8], repo: &Repository) -> Result<(GitStatusEntry, bool)> {
    if let Some(path) = record.strip_prefix(b"? ") {
        return Ok((
            GitStatusEntry {
                path: repo.entry_path(path)?,
                staged: ".".into(),
                unstaged: ".".into(),
                untracked: true,
                ..GitStatusEntry::default()
            },
            false,
        ));
    }
    let field_count = match record.first() {
        Some(b'1') => 9,
        Some(b'2') => 10,
        Some(b'u') => 11,
        _ => return Err(invalid_data("unrecognized Git porcelain v2 record")),
    };
    let fields: Vec<_> = record.splitn(field_count, |byte| *byte == b' ').collect();
    if fields.len() != field_count || fields[1].len() != 2 {
        return Err(invalid_data("incomplete Git porcelain v2 record"));
    }
    let xy = utf8(fields[1])?;
    if !xy.is_ascii() {
        return Err(invalid_data("non-ASCII Git status code"));
    }
    Ok((
        GitStatusEntry {
            path: repo.entry_path(fields[field_count - 1])?,
            original_path: None,
            staged: xy[..1].into(),
            unstaged: xy[1..].into(),
            untracked: false,
            conflicted: record[0] == b'u',
        },
        record[0] == b'2',
    ))
}

fn relative_path(path: &str) -> Result<PathBuf> {
    let mut relative = PathBuf::new();
    for part in Path::new(path).components() {
        match part {
            Component::CurDir => (),
            Component::Normal(name) => relative.push(name),
            _ => return Err(ExecutionError::InvalidPath(path.into())),
        }
    }
    Ok(relative)
}

fn portable_path(path: &Path) -> Result<String> {
    let parts: Result<Vec<_>> = path
        .components()
        .map(|part| {
            part.as_os_str()
                .to_str()
                .ok_or_else(|| invalid_data("Git path is not UTF-8"))
        })
        .collect();
    let path = parts?.join("/");
    Ok(if path.is_empty() { ".".into() } else { path })
}

fn utf8(bytes: &[u8]) -> Result<&str> {
    std::str::from_utf8(bytes).map_err(|_| invalid_data("Git output is not UTF-8"))
}

fn check_limit(name: &str, value: usize, maximum: usize) -> Result<()> {
    if value == 0 || value > maximum {
        return Err(invalid_input(format!(
            "{name} must be between 1 and {maximum}"
        )));
    }
    Ok(())
}

fn invalid_input(message: impl Into<String>) -> ExecutionError {
    io::Error::new(io::ErrorKind::InvalidInput, message.into()).into()
}

fn invalid_data(message: impl Into<String>) -> ExecutionError {
    io::Error::new(io::ErrorKind::InvalidData, message.into()).into()
}

struct Output {
    bytes: Vec<u8>,
    stderr: String,
    success: bool,
    code: Option<i32>,
    stopped: bool,
}

impl Output {
    fn check(&self, operation: &str) -> Result<()> {
        if self.success || self.stopped {
            return Ok(());
        }
        Err(io::Error::other(format!(
            "Git {operation} failed (exit {:?}): {}",
            self.code,
            self.stderr.trim()
        ))
        .into())
    }

    fn check_complete(&self, operation: &str) -> Result<()> {
        self.check(operation)?;
        if self.stopped {
            return Err(invalid_data(format!(
                "Git {operation} exceeded its metadata budget"
            )));
        }
        Ok(())
    }
}

fn capture(command: Command, limit: usize) -> Result<Output> {
    let mut bytes = Vec::new();
    let mut output = run(command, |chunk| {
        let keep = chunk.len().min(limit - bytes.len());
        bytes.extend_from_slice(&chunk[..keep]);
        Ok(keep == chunk.len())
    })?;
    output.bytes = bytes;
    Ok(output)
}

fn read_records(
    command: Command,
    operation: &str,
    mut consume: impl FnMut(&[u8]) -> Result<bool>,
) -> Result<bool> {
    let mut pending = Vec::new();
    let mut total = 0;
    let output = run(command, |chunk| {
        let scanned = pending.len();
        let keep = chunk.len().min(MAX_RECORD_BYTES - total);
        pending.extend_from_slice(&chunk[..keep]);
        total += keep;
        let mut consumed = 0;
        for end in scanned..pending.len() {
            if pending[end] == 0 {
                if !consume(&pending[consumed..end])? {
                    return Ok(false);
                }
                consumed = end + 1;
            }
        }
        pending.drain(..consumed);
        Ok(keep == chunk.len())
    })?;
    output.check(operation)?;
    if !output.stopped && !pending.is_empty() {
        return Err(invalid_data(format!(
            "Git {operation} ended within a NUL-delimited field"
        )));
    }
    Ok(output.stopped)
}

/// The same native process-tree mechanisms as LocalExecutor, without durable
/// jobs for these short read-only queries. Both pipes are drained concurrently.
fn run(mut command: Command, mut consume: impl FnMut(&[u8]) -> Result<bool>) -> Result<Output> {
    let mut child = platform::ChildProcess::spawn(&mut command)?;
    let mut stdout = child.take_stdout()?;
    let mut stderr = child.take_stderr()?;
    let mut errors = Vec::new();
    let mut stdout_eof = false;
    let mut stderr_eof = false;
    let mut stopped = false;
    let mut status = None;
    let started = Instant::now();
    loop {
        if !drain(&mut stdout, &mut stdout_eof, &mut consume)? {
            stopped = true;
            break;
        }
        drain(&mut stderr, &mut stderr_eof, &mut |chunk| {
            let keep = chunk
                .len()
                .min((16 * 1024usize).saturating_sub(errors.len()));
            errors.extend_from_slice(&chunk[..keep]);
            Ok(true)
        })?;
        if status.is_none() && child.exited()? {
            child.terminate(true)?;
            status = Some(child.wait()?);
        }
        if status.is_some() && stdout_eof && stderr_eof {
            break;
        }
        if started.elapsed() >= QUERY_TIMEOUT {
            return Err(
                io::Error::new(io::ErrorKind::TimedOut, "Git query exceeded 30 seconds").into(),
            );
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    let status = match status {
        Some(status) => status,
        None => {
            child.terminate(true)?;
            child.wait()?
        }
    };
    Ok(Output {
        bytes: Vec::new(),
        stderr: String::from_utf8_lossy(&errors).into_owned(),
        success: status.success(),
        code: status.code(),
        stopped,
    })
}

fn drain(
    reader: &mut impl Read,
    eof: &mut bool,
    consume: &mut impl FnMut(&[u8]) -> Result<bool>,
) -> Result<bool> {
    if *eof {
        return Ok(true);
    }
    let mut buffer = [0u8; 8192];
    // Keep stderr, process exit and timeout observation responsive even when
    // one pipe is continuously writable.
    for _ in 0..32 {
        match reader.read(&mut buffer) {
            Ok(0) => {
                *eof = true;
                break;
            }
            Ok(count) => {
                if !consume(&buffer[..count])? {
                    return Ok(false);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        }
    }
    Ok(true)
}
