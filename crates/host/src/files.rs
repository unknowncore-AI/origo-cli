use crate::request_json::RequestJson;
use crate::{
    error::{execution_blocking, execution_json, ApiError},
    Host,
};
use aros_execution::{FileWriteReceipt, Workspace};
use aros_protocol::{FileEditRequest, FileWriteRequest};
use axum::{
    body::Body,
    extract::{Extension, Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use futures_util::TryStreamExt;
use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use serde::Deserialize;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

// Only Rust callers can inject this extension. Public HTTP input cannot select
// a filesystem root. Shared project routes reuse these same file operations.
pub(crate) fn selected_workspace(host: &Host, scope: Option<Extension<Workspace>>) -> Workspace {
    scope
        .map(|Extension(workspace)| workspace)
        .unwrap_or_else(|| host.executor.workspace().clone())
}

pub const MAX_BODY_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_CHUNK_BYTES: usize = 1024 * 1024;

#[derive(Deserialize)]
pub struct ResolveQuery {
    path: String,
}

pub async fn resolve(
    State(host): State<Host>,
    scope: Option<Extension<Workspace>>,
    Query(query): Query<ResolveQuery>,
) -> Result<Response, ApiError> {
    execution_json(move || {
        let workspace = selected_workspace(&host, scope);
        let path = host
            .executor
            .execution_host_path(&Default::default(), &query.path)?;
        let relative = if path.is_absolute() {
            workspace.root_relative(&path)?
        } else {
            &path
        };
        let path = workspace.research_relative_path(&relative.to_string_lossy())?;
        Ok(serde_json::json!({"path":path.to_string_lossy().replace('\\', "/")}))
    })
    .await
}

pub async fn extract(
    State(host): State<Host>,
    scope: Option<Extension<Workspace>>,
    RequestJson(request): RequestJson<aros_protocol::ArchiveExtractRequest>,
) -> Result<Response, ApiError> {
    execution_json(move || selected_workspace(&host, scope).extract_archive(&request.path, &request.directory)).await
}

#[derive(Deserialize)]
pub struct StatQuery {
    path: String,
    snapshot_id: Option<String>,
}

pub async fn stat(
    State(host): State<Host>,
    scope: Option<Extension<Workspace>>,
    Query(query): Query<StatQuery>,
) -> Result<Response, ApiError> {
    execution_json(move || {
        let workspace = selected_workspace(&host, scope);
        match query.snapshot_id.as_deref() {
            Some(id) => host
                .executor
                .snapshot_view(id, &workspace)?
                .stat(&query.path),
            None => workspace.stat(&query.path),
        }
    })
    .await
}

pub async fn observations(
    State(host): State<Host>,
    scope: Option<Extension<Workspace>>,
    RequestJson(request): RequestJson<aros_protocol::FileObservationRequest>,
) -> Result<Response, ApiError> {
    execution_json(move || {
        if request.paths.len() > 256 {
            return Err(aros_execution::ExecutionError::InvalidPath(
                "Observe at most 256 paths per request".into(),
            ));
        }
        let workspace = selected_workspace(&host, scope);
        Ok(aros_protocol::FileObservationPage {
            items: request
                .paths
                .iter()
                .map(|path| workspace.observe_file(path))
                .collect(),
        })
    })
    .await
}

#[derive(Deserialize)]
pub struct ListQuery {
    path: Option<String>,
    snapshot_id: Option<String>,
    max_entries: Option<usize>,
}

pub async fn list(
    State(host): State<Host>,
    scope: Option<Extension<Workspace>>,
    Query(query): Query<ListQuery>,
) -> Result<Response, ApiError> {
    execution_json(move || {
        let workspace = selected_workspace(&host, scope);
        let path = query.path.as_deref().unwrap_or(".");
        let limit = query.max_entries.unwrap_or(1000).min(10_000);
        match query.snapshot_id.as_deref() {
            Some(id) => host
                .executor
                .snapshot_view(id, &workspace)?
                .list(path, limit),
            None => workspace.list(path, limit),
        }
    })
    .await
}

#[derive(Deserialize)]
pub struct ReadQuery {
    path: String,
    snapshot_id: Option<String>,
    offset: Option<u64>,
    max_bytes: Option<usize>,
}

pub async fn read(
    State(host): State<Host>,
    scope: Option<Extension<Workspace>>,
    Query(query): Query<ReadQuery>,
) -> Result<Response, ApiError> {
    let limit = chunk_limit(query.max_bytes)?;
    execution_json(move || {
        let file = open_read(
            &host,
            &selected_workspace(&host, scope),
            query.snapshot_id.as_deref(),
            &query.path,
        )?;
        aros_execution::read_file(file, &query.path, query.offset.unwrap_or(0), limit)
    })
    .await
}

pub async fn write(
    State(host): State<Host>,
    scope: Option<Extension<Workspace>>,
    RequestJson(request): RequestJson<FileWriteRequest>,
) -> Result<Json<FileWriteReceipt>, ApiError> {
    execution_blocking(move || {
        selected_workspace(&host, scope).write(
            &request.path,
            &request.data,
            request.expected_sha256.as_deref(),
        )
    })
    .await
    .map(Json)
}

#[derive(Deserialize)]
pub struct ImageQuery {
    path: String,
    max_dimension: Option<u32>,
    max_bytes: Option<usize>,
}
pub async fn image(
    State(host): State<Host>,
    scope: Option<Extension<Workspace>>,
    Query(query): Query<ImageQuery>,
) -> Result<Response, ApiError> {
    execution_json(move || {
        selected_workspace(&host, scope).read_image(
            &query.path,
            query.max_dimension.unwrap_or(1600).min(4096),
            query
                .max_bytes
                .unwrap_or(2 * 1024 * 1024)
                .min(8 * 1024 * 1024),
        )
    })
    .await
}

#[derive(Deserialize)]
pub struct PageQuery {
    path: Option<String>,
    snapshot_id: Option<String>,
    cursor: Option<String>,
    max_entries: Option<usize>,
}

pub async fn page(
    State(host): State<Host>,
    scope: Option<Extension<Workspace>>,
    Query(query): Query<PageQuery>,
) -> Result<Response, ApiError> {
    execution_json(move || {
        let workspace = selected_workspace(&host, scope);
        let path = query.path.as_deref().unwrap_or(".");
        let limit = query.max_entries.unwrap_or(200).min(1_000);
        match query.snapshot_id.as_deref() {
            Some(id) => host.executor.snapshot_view(id, &workspace)?.list_page(
                path,
                query.cursor.as_deref(),
                limit,
            ),
            None => workspace.list_page(path, query.cursor.as_deref(), limit),
        }
    })
    .await
}

pub async fn text(
    State(host): State<Host>,
    scope: Option<Extension<Workspace>>,
    Query(query): Query<ReadQuery>,
) -> Result<Response, ApiError> {
    let limit = chunk_limit(query.max_bytes)?;
    execution_json(move || {
        let file = open_read(
            &host,
            &selected_workspace(&host, scope),
            query.snapshot_id.as_deref(),
            &query.path,
        )?;
        aros_execution::read_text_file(file, &query.path, query.offset.unwrap_or(0), limit)
    })
    .await
}

pub async fn edit(
    State(host): State<Host>,
    scope: Option<Extension<Workspace>>,
    RequestJson(request): RequestJson<FileEditRequest>,
) -> Result<Json<FileWriteReceipt>, ApiError> {
    execution_blocking(move || {
        selected_workspace(&host, scope).edit(
            &request.path,
            &request.old,
            &request.new,
            request.expected_sha256.as_deref(),
        )
    })
    .await
    .map(Json)
}

#[derive(Deserialize)]
pub struct UploadQuery {
    path: String,
    expected_sha256: Option<String>,
}

pub async fn upload(
    State(host): State<Host>,
    scope: Option<Extension<Workspace>>,
    Query(mut query): Query<UploadQuery>,
    headers: HeaderMap,
    body: Body,
) -> Result<Json<FileWriteReceipt>, ApiError> {
    if let Some(value) = headers.get(header::IF_NONE_MATCH) {
        if value != "*"
            || query
                .expected_sha256
                .as_ref()
                .is_some_and(|value| !value.is_empty())
        {
            return Err(ApiError::invalid(
                "If-None-Match must be '*' and cannot be combined with a nonempty expected_sha256",
            ));
        }
        query.expected_sha256 = Some(String::new());
    }
    let stream = body.into_data_stream().map_err(std::io::Error::other);
    let mut reader = tokio_util::io::StreamReader::new(stream);
    let mut upload = execution_blocking(move || {
        selected_workspace(&host, scope).begin_upload(&query.path, query.expected_sha256.as_deref())
    })
    .await?;
    // Waiting for the network occupies no blocking thread. File I/O and hashing
    // use bounded chunks off the async workers; no whole-file allocation occurs.
    // Raw Body extraction bypasses the body limit used for JSON requests.
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let count = reader
            .read(&mut buffer)
            .await
            .map_err(aros_execution::ExecutionError::from)?;
        if count == 0 {
            break;
        }
        (upload, buffer) = execution_blocking(move || {
            upload.write_chunk(&buffer[..count])?;
            Ok((upload, buffer))
        })
        .await?;
    }
    execution_blocking(move || upload.finish()).await.map(Json)
}

#[derive(Deserialize)]
pub struct ContentQuery {
    path: String,
    snapshot_id: Option<String>,
    #[serde(default)]
    download: bool,
}

pub async fn content(
    State(host): State<Host>,
    scope: Option<Extension<Workspace>>,
    Query(query): Query<ContentQuery>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let workspace = selected_workspace(&host, scope);
    let path = query.path.clone();
    let file = execution_blocking(move || {
        open_read(&host, &workspace, query.snapshot_id.as_deref(), &path)
    })
    .await?;
    stream_open_file(file, query.path, query.download, headers).await
}

fn open_read(
    host: &Host,
    workspace: &Workspace,
    snapshot: Option<&str>,
    path: &str,
) -> aros_execution::Result<std::fs::File> {
    match snapshot {
        Some(id) => host.executor.snapshot_view(id, workspace)?.open_read(path),
        None => workspace.open_read(path),
    }
}

pub(crate) async fn stream_open_file(
    file: std::fs::File,
    path: String,
    download: bool,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let mut file = tokio::fs::File::from_std(file);
    let size = file
        .metadata()
        .await
        .map_err(aros_execution::ExecutionError::from)?
        .len();
    let range = match byte_range(&headers, size) {
        Ok(range) => range,
        Err(error) => {
            let mut response = error.into_response();
            response.headers_mut().insert(
                header::CONTENT_RANGE,
                format!("bytes */{size}").parse().unwrap(),
            );
            return Ok(response);
        }
    };
    let (offset, length, status) = match range {
        Some((start, end)) => (start, end - start + 1, StatusCode::PARTIAL_CONTENT),
        None => (0, size, StatusCode::OK),
    };
    file.seek(std::io::SeekFrom::Start(offset))
        .await
        .map_err(aros_execution::ExecutionError::from)?;
    let body = Body::from_stream(tokio_util::io::ReaderStream::new(file.take(length)));
    let mime = mime_guess::from_path(&path).first_or_octet_stream();
    let filename = std::path::Path::new(&path)
        .file_name()
        .unwrap_or_default()
        .to_string_lossy();
    let disposition = if download { "attachment" } else { "inline" };
    let mut response = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, mime.as_ref())
        .header(header::CONTENT_LENGTH, length)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(
            header::CONTENT_DISPOSITION,
            format!(
                "{disposition}; filename*=UTF-8''{}",
                utf8_percent_encode(&filename, NON_ALPHANUMERIC)
            ),
        )
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        // Research HTML/SVG must not acquire the same-origin control API's authority.
        .header(header::CONTENT_SECURITY_POLICY, "sandbox")
        .body(body)
        .expect("validated file response headers");
    if let Some((start, end)) = range {
        response.headers_mut().insert(
            header::CONTENT_RANGE,
            format!("bytes {start}-{end}/{size}").parse().unwrap(),
        );
    }
    Ok(response)
}

pub(crate) fn chunk_limit(requested: Option<usize>) -> Result<usize, ApiError> {
    let limit = requested.unwrap_or(64 * 1024).min(MAX_CHUNK_BYTES);
    if limit == 0 {
        return Err(ApiError::invalid("max_bytes must be positive"));
    }
    Ok(limit)
}

fn byte_range(headers: &HeaderMap, size: u64) -> Result<Option<(u64, u64)>, ApiError> {
    let Some(value) = headers.get(header::RANGE) else {
        return Ok(None);
    };
    let invalid = || {
        ApiError(
            StatusCode::RANGE_NOT_SATISFIABLE,
            aros_protocol::ErrorInfo {
                code: "invalid_range".into(),
                message: "A single satisfiable bytes range is required".into(),
                ..Default::default()
            },
        )
    };
    let value = value.to_str().map_err(|_| invalid())?;
    let value = value.strip_prefix("bytes=").ok_or_else(invalid)?;
    if value.contains(',') || size == 0 {
        return Err(invalid());
    }
    let (start, end) = value.split_once('-').ok_or_else(invalid)?;
    if start.is_empty() {
        let count = end.parse::<u64>().map_err(|_| invalid())?;
        if count == 0 {
            return Err(invalid());
        }
        return Ok(Some((size.saturating_sub(count), size - 1)));
    }
    let start = start.parse::<u64>().map_err(|_| invalid())?;
    let end = if end.is_empty() {
        size - 1
    } else {
        end.parse::<u64>().map_err(|_| invalid())?.min(size - 1)
    };
    if start >= size || start > end {
        return Err(invalid());
    }
    Ok(Some((start, end)))
}

struct CancelSearch(std::sync::Arc<std::sync::atomic::AtomicBool>);
impl Drop for CancelSearch {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::Release);
    }
}

pub async fn search(
    State(host): State<Host>,
    scope: Option<Extension<Workspace>>,
    Json(request): Json<aros_protocol::WorkspaceSearchRequest>,
) -> Result<Response, ApiError> {
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    let signal = Arc::new(AtomicBool::new(false));
    let _cancel = CancelSearch(signal.clone());
    execution_json(move || {
        selected_workspace(&host, scope)
            .search_with_cancel(&request, || signal.load(Ordering::Acquire))
    })
    .await
}

pub async fn find(
    State(host): State<Host>,
    scope: Option<Extension<Workspace>>,
    Json(request): Json<aros_protocol::FileFindRequest>,
) -> Result<Response, ApiError> {
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    let signal = Arc::new(AtomicBool::new(false));
    let _cancel = CancelSearch(signal.clone());
    execution_json(move || {
        selected_workspace(&host, scope)
            .find_with_cancel(&request, || signal.load(Ordering::Acquire))
    })
    .await
}

pub async fn directory(
    State(host): State<Host>,
    scope: Option<Extension<Workspace>>,
    Json(request): Json<aros_protocol::DirectoryCreateRequest>,
) -> Result<Json<aros_protocol::DirectoryEntry>, ApiError> {
    execution_blocking(move || {
        let workspace = selected_workspace(&host, scope);
        let path = workspace.ensure_directory(&request.path)?;
        let relative = path
            .strip_prefix(workspace.root())
            .expect("ensure_directory stays inside workspace");
        let name = relative.to_string_lossy().replace('\\', "/");
        Ok(aros_protocol::DirectoryEntry {
            path: if name.is_empty() { ".".into() } else { name },
            kind: aros_protocol::EntryKind::Directory,
            size_bytes: std::fs::metadata(path)?.len(),
        })
    })
    .await
    .map(Json)
}
