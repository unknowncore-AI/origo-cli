use crate::{checked, endpoint, print_response};
use aros_protocol::FileChunk;
use clap::{Args, Subcommand};
use reqwest::blocking::Body;
use std::{
    error::Error,
    fs::File,
    io::{self, Write},
    path::{Path, PathBuf},
};

#[derive(Args)]
pub struct FileVersion {
    #[arg(
        long,
        value_name = "ID",
        help = "Read from a snapshot. For a published file, use the matching snapshot_path as PATH."
    )]
    snapshot_id: Option<String>,
}

impl FileVersion {
    fn url(self, mut url: reqwest::Url, path: &str) -> reqwest::Url {
        url.query_pairs_mut().append_pair("path", path);
        if let Some(id) = self.snapshot_id {
            url.query_pairs_mut().append_pair("snapshot_id", &id);
        }
        url
    }
}

fn relative_path(path: &str) -> Result<String, &'static str> {
    if path.starts_with("workspace://") {
        return Err("Expected a workspace-relative path, not a URI. Use the file's path with spaces unescaped.");
    }
    Ok(path.to_owned())
}

#[derive(Subcommand)]
pub enum FilesCommand {
    /// Find files and directories by a literal substring of their relative path.
    Find {
        query: String,
        #[arg(long, default_value = ".", value_parser = relative_path)]
        path: String,
        #[arg(long, default_value_t = 100)]
        max_results: u32,
        #[arg(long)]
        case_sensitive: bool,
        #[arg(long)]
        hidden: bool,
        #[arg(long)]
        no_ignore: bool,
    },
    /// Create a directory tree in the connected user workspace.
    Mkdir {
        #[arg(value_parser = relative_path)]
        path: String,
    },
    /// Rename or move one entry. The destination must not exist.
    #[command(alias = "rename", alias = "mv")]
    Move {
        #[arg(value_parser = relative_path)]
        source: String,
        #[arg(value_parser = relative_path)]
        destination: String,
        #[arg(long)]
        expected_sha256: Option<String>,
        /// Reuse the returned command ID to recover a lost response.
        #[arg(long)]
        command_id: Option<String>,
    },
    /// Permanently delete one file/link, empty directory, or explicit tree.
    #[command(alias = "rm")]
    Delete {
        #[arg(value_parser = relative_path)]
        path: String,
        #[arg(long)]
        recursive: bool,
        #[arg(long)]
        expected_sha256: Option<String>,
        #[arg(long)]
        command_id: Option<String>,
    },
    /// Identify original binary/text bytes by MIME type, digest and workspace URI.
    Asset {
        #[arg(value_parser = relative_path)]
        path: String,
    },
    /// Read Word, slides, spreadsheets, EPUB, HTML or text with pinned pagination.
    #[command(alias = "doc")]
    Document {
        #[arg(required_unless_present_any = ["source_id", "cursor"], value_parser = relative_path)]
        path: Option<String>,
        #[arg(long, conflicts_with_all = ["path", "cursor"])]
        source_id: Option<String>,
        #[arg(long, conflicts_with_all = ["path", "source_id"])]
        cursor: Option<String>,
        #[arg(long, default_value_t = 0)]
        offset: u64,
        #[arg(long, default_value_t = 65536)]
        limit: u64,
        #[arg(long, conflicts_with = "raw")]
        json: bool,
        /// Write only the returned UTF-8 text to stdout.
        #[arg(long)]
        raw: bool,
    },
    /// Read selected PDF pages with image/text coverage and a pinned continuation.
    Pdf {
        #[arg(required_unless_present = "source_id", value_parser = relative_path)]
        path: Option<String>,
        #[arg(long, conflicts_with = "path", required_unless_present = "path")]
        source_id: Option<String>,
        #[arg(long, default_value_t = 1)]
        start_page: u64,
        #[arg(long = "pages", default_value_t = 4)]
        page_count: u64,
        #[arg(long)]
        expected_sha256: Option<String>,
        /// Print the complete wire response, including page image data URIs.
        #[arg(long)]
        json: bool,
    },
    List {
        #[arg(default_value = ".", value_parser = relative_path)]
        path: String,
        #[command(flatten)]
        version: FileVersion,
        #[arg(long, default_value_t = 1000)]
        max_entries: usize,
    },
    /// Read one byte range (64 KiB by default). Use the files download subcommand for the full file.
    Read {
        #[arg(value_parser = relative_path)]
        path: String,
        #[command(flatten)]
        version: FileVersion,
        #[arg(long, default_value_t = 0)]
        offset: u64,
        #[arg(long, default_value_t = 65536)]
        max_bytes: usize,
        /// Write only the selected bytes, even if the range ends inside a character.
        #[arg(long)]
        raw: bool,
    },
    /// Atomically upload bytes from a local file, or '-' for standard input.
    Write {
        /// Destination relative to the service workspace.
        #[arg(value_parser = relative_path)]
        path: String,
        /// Local file to upload, or '-' to read stdin.
        source: PathBuf,
        #[arg(long)]
        expected_sha256: Option<String>,
        #[arg(long, conflicts_with = "expected_sha256")]
        create_only: bool,
    },
    #[command(about = "Replace a local file after a complete download, or stream bytes to '-'")]
    Download {
        /// Source relative to the service workspace.
        #[arg(value_parser = relative_path)]
        path: String,
        /// Local output path, or '-' to stream to stdout.
        destination: PathBuf,
        #[command(flatten)]
        version: FileVersion,
    },
    /// Print a preview/download URL for the selected workspace file.
    Url {
        #[arg(value_parser = relative_path)]
        path: String,
        #[command(flatten)]
        version: FileVersion,
        #[arg(long)]
        download: bool,
    },
}

fn stream_stdout(mut source: impl io::Read) -> Result<(), Box<dyn Error>> {
    let mut output = io::stdout().lock();
    io::copy(&mut source, &mut output)?;
    output.flush()?;
    Ok(())
}

fn save_download(mut source: impl io::Read, mut target: PathBuf) -> io::Result<()> {
    if target.is_symlink() {
        target = target.canonicalize()?;
    }
    let permissions = match target.symlink_metadata() {
        Ok(metadata) if metadata.is_file() => {
            File::options().write(true).open(&target)?;
            Some(metadata.permissions())
        }
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Download destination must be a regular file",
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    let parent = target.parent().unwrap_or(Path::new("."));
    let mut staged = tempfile::NamedTempFile::new_in(parent)?;
    io::copy(&mut source, &mut staged)?;
    if let Some(permissions) = permissions {
        staged.as_file().set_permissions(permissions)?;
    }
    staged.as_file().sync_all()?;
    staged.persist(target)?;
    Ok(())
}

pub fn run_scoped(
    api: &crate::research::ResearchApi,
    command: FilesCommand,
) -> Result<(), Box<dyn Error>> {
    let client = &api.client;
    let base = &api.base;
    let route = api.shared.as_ref();
    let file_url = |tail: &[&str]| {
        if let Some(route) = route {
            route.files(base, tail)
        } else {
            let mut path = vec!["v1"];
            path.extend_from_slice(tail);
            endpoint(base, &path)
        }
    };
    match command {
        FilesCommand::Find {
            query,
            path,
            max_results,
            case_sensitive,
            hidden,
            no_ignore,
        } => print_response(
            client
                .post(file_url(&["files", "find"])?)
                .json(&aros_protocol::FileFindRequest {
                    query,
                    path,
                    max_results,
                    case_sensitive,
                    include_hidden: hidden,
                    respect_ignore: !no_ignore,
                })
                .send()?,
        ),
        FilesCommand::Document {
            path,
            source_id,
            cursor,
            offset,
            limit,
            json,
            raw,
        } => {
            let response = client
                .post(file_url(&["files", "document"])?)
                .json(&aros_protocol::DocumentReadRequest {
                    path,
                    source_id,
                    cursor,
                    offset,
                    limit,
                    ..Default::default()
                })
                .send()?;
            if json {
                return print_response(response);
            }
            let value: aros_protocol::DocumentReadResult = checked(response)?.json()?;
            if !matches!(value.status.as_str(), "ready" | "partial" | "empty") {
                return Err(value
                    .error
                    .map(|e| e.message)
                    .unwrap_or(value.status)
                    .into());
            }
            if raw {
                return stream_stdout(value.text.as_bytes());
            }
            println!(
                "{} ({})\n",
                value.path.as_deref().unwrap_or("Document"),
                value.status
            );
            println!("{}", value.text);
            if value.coverage.get("representation_complete")
                == Some(&serde_json::Value::Bool(false))
            {
                println!("\nThe extracted text covers part of the document; --json includes coverage details.");
            }
            if let Some(cursor) = value.next_cursor {
                let command_prefix = api.command_prefix();
                println!("\nContinue: {command_prefix} files document --cursor {cursor}");
            }
            Ok(())
        }
        FilesCommand::Pdf {
            path,
            source_id,
            start_page,
            page_count,
            expected_sha256,
            json,
        } => {
            let response = client
                .post(file_url(&["files", "pdf"])?)
                .json(&aros_protocol::PdfReadRequest {
                    path,
                    source_id,
                    start_page,
                    page_count,
                    expected_sha256,
                    ..Default::default()
                })
                .send()?;
            if json {
                return print_response(response);
            }
            let value: aros_protocol::PdfReadResult = checked(response)?.json()?;
            if value.pages.is_empty() {
                return Err(value
                    .error
                    .map(|e| e.message)
                    .unwrap_or(value.status)
                    .into());
            }
            println!(
                "{} — {} pages",
                value.path.as_deref().unwrap_or("PDF"),
                value.total_pages.unwrap_or(0)
            );
            for page in value.pages {
                println!("\nPage {} ({})", page.page_number, page.status);
                if let Some(image) = page.image {
                    println!(
                        "Image: {} × {}, {} bytes",
                        page.width.unwrap_or(0),
                        page.height.unwrap_or(0),
                        image.size_bytes.unwrap_or(0)
                    );
                }
                if !page.text.is_empty() {
                    println!("{}", page.text);
                } else {
                    println!("Text: {}", page.text_status);
                }
                for error in page.errors {
                    println!("{}", error.message);
                }
            }
            if let Some(source) = value.source_id {
                if let Some(page) = value.next_page {
                    let command_prefix = api.command_prefix();
                    println!("\nContinue: {command_prefix} files pdf --source-id {source} --start-page {page}");
                } else {
                    println!("\nSource: {source}");
                }
            }
            Ok(())
        }
        FilesCommand::Mkdir { path } => print_response(
            client
                .post(file_url(&["files", "directory"])?)
                .json(&aros_protocol::DirectoryCreateRequest { path })
                .send()?,
        ),
        FilesCommand::Move {
            source,
            destination,
            expected_sha256,
            command_id,
        } => print_response(
            client
                .post(file_url(&["files", "move"])?)
                .json(&aros_protocol::FileMoveRequest {
                    source,
                    destination,
                    expected_sha256,
                    command_id: Some(
                        command_id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
                    ),
                })
                .send()?,
        ),
        FilesCommand::Delete {
            path,
            recursive,
            expected_sha256,
            command_id,
        } => print_response(
            client
                .post(file_url(&["files", "delete"])?)
                .json(&aros_protocol::FileDeleteRequest {
                    path,
                    recursive,
                    expected_sha256,
                    command_id: Some(
                        command_id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
                    ),
                })
                .send()?,
        ),
        FilesCommand::Asset { path } => print_response(
            client
                .get(file_url(&["files", "asset"])?)
                .query(&[("path", path)])
                .send()?,
        ),
        FilesCommand::List {
            path,
            version,
            max_entries,
        } => print_response(
            client
                .get(version.url(file_url(&["files"])?, &path))
                .query(&[("max_entries", max_entries)])
                .send()?,
        ),
        FilesCommand::Read {
            path,
            version,
            offset,
            max_bytes,
            raw,
        } => {
            let response = client
                .get(version.url(file_url(&["files", "read"])?, &path))
                .query(&[
                    ("offset", offset.to_string()),
                    ("max_bytes", max_bytes.to_string()),
                ])
                .send()?;
            if raw {
                let chunk: FileChunk = checked(response)?.json()?;
                stream_stdout(chunk.data.as_slice())
            } else {
                print_response(response)
            }
        }
        FilesCommand::Write {
            path,
            source,
            expected_sha256,
            create_only,
        } => {
            let body = if source.as_os_str() == "-" {
                Body::new(io::stdin())
            } else {
                Body::from(File::open(source)?)
            };
            let mut request = client
                .put(file_url(&["files", "content"])?)
                .query(&[("path", path)])
                .header("content-type", "application/octet-stream")
                .body(body);
            if let Some(digest) = expected_sha256 {
                request = request.query(&[("expected_sha256", digest)]);
            }
            if create_only {
                request = request.header("If-None-Match", "*");
            }
            print_response(request.send()?)
        }
        FilesCommand::Download {
            path,
            destination,
            version,
        } => {
            let response = checked(
                client
                    .get(version.url(file_url(&["files", "content"])?, &path))
                    .query(&[("download", true)])
                    .send()?,
            )?;
            if response.status() != reqwest::StatusCode::OK {
                return Err(
                    format!("Expected a complete file, got HTTP {}", response.status()).into(),
                );
            }
            if destination.as_os_str() == "-" {
                return stream_stdout(response);
            }
            save_download(response, destination)?;
            Ok(())
        }
        FilesCommand::Url {
            path,
            version,
            download,
        } => {
            let mut url = version.url(file_url(&["files", "content"])?, &path);
            url.query_pairs_mut()
                .append_pair("download", if download { "true" } else { "false" });
            println!("{url}");
            Ok(())
        }
    }
}
