use crate::{
    error::{execution_blocking, ApiError},
    files::selected_workspace,
    Host,
};
use aros_execution::{DirectoryCapture, SnapshotView, Workspace};
use axum::{
    body::{Body, Bytes},
    extract::{Extension, Query, State},
    http::header,
    response::Response,
};
use serde::Deserialize;
use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use std::{
    io::{self, Write},
    time::{Duration, Instant},
};

#[derive(Deserialize)]
pub(crate) struct CaptureQuery {
    path: String,
    snapshot_id: Option<String>,
    max_bytes: Option<u64>,
    max_entries: Option<usize>,
    timeout: Option<f64>,
    #[serde(default)]
    download: bool,
}

pub(crate) async fn capture(
    State(host): State<Host>,
    scope: Option<Extension<Workspace>>,
    Query(query): Query<CaptureQuery>,
) -> Result<Response, ApiError> {
    let timeout = query
        .timeout
        .map(Duration::try_from_secs_f64)
        .transpose()
        .map_err(|_| ApiError::invalid("timeout must be finite and positive"))?;
    if timeout.is_some_and(|value| value.is_zero())
        || query.max_bytes == Some(0)
        || query.max_entries == Some(0)
    {
        return Err(ApiError::invalid("Capture limits must be positive"));
    }
    let workspace = selected_workspace(&host, scope);
    let disposition = query.download.then(|| {
        let path = query.path.replace('\\', "/");
        let name = path.trim_end_matches('/').rsplit('/').next()
            .filter(|name| !matches!(*name, "" | "." | ".."))
            .unwrap_or("research");
        format!("attachment; filename*=UTF-8''{}", utf8_percent_encode(&format!("{name}.tar"), NON_ALPHANUMERIC))
    });
    let capture = execution_blocking(move || match query.snapshot_id {
        Some(id) => host
            .executor
            .snapshot_view(&id, &workspace)
            .map(|view| Capture::Snapshot(view, query.path)),
        None => workspace
            .capture_directory(&query.path)
            .map(Capture::Directory),
    })
    .await?;
    let (sender, mut receiver) = tokio::sync::mpsc::channel(2);
    let producer = tokio::task::spawn_blocking(move || {
        let output = CaptureOutput {
            sender,
            deadline: timeout.and_then(|value| Instant::now().checked_add(value)),
        };
        match capture {
            Capture::Directory(directory) => {
                directory.write_tar_with_source_metadata(
                    output, query.max_bytes, query.max_entries, !query.download,
                )
            }
            Capture::Snapshot(view, path) => {
                view.write_tar_with_source_metadata(
                    &path, output, query.max_bytes, query.max_entries, !query.download,
                )
            }
        }
    });
    let stream = async_stream::stream! {
        while let Some(bytes) = receiver.recv().await {
            yield Ok::<_, io::Error>(bytes);
        }
        match producer.await {
            Ok(Ok(())) => {},
            Ok(Err(error)) => yield Err(io::Error::other(error.to_string())),
            Err(error) => yield Err(io::Error::other(error)),
        }
    };
    let mut response = Response::builder()
        .header(header::CONTENT_TYPE, "application/x-tar")
        .header(header::CACHE_CONTROL, "no-store");
    if let Some(disposition) = disposition {
        response = response.header(header::CONTENT_DISPOSITION, disposition);
    }
    Ok(response
        .body(Body::from_stream(stream))
        .expect("constant capture response headers"))
}

enum Capture {
    Directory(DirectoryCapture),
    Snapshot(SnapshotView, String),
}

struct CaptureOutput {
    sender: tokio::sync::mpsc::Sender<Bytes>,
    deadline: Option<Instant>,
}

impl Write for CaptureOutput {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.flush()?;
        let length = bytes.len().min(64 * 1024);
        let bytes = Bytes::copy_from_slice(&bytes[..length]);
        let sent = match self.deadline {
            Some(deadline) => tokio::runtime::Handle::current().block_on(async {
                tokio::time::timeout_at(
                    tokio::time::Instant::from_std(deadline),
                    self.sender.send(bytes),
                )
                .await
            }).map_err(|_| capture_timeout())?,
            None => self.sender.blocking_send(bytes),
        };
        sent.map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))?;
        Ok(length)
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.sender.is_closed() {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        if self
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            return Err(capture_timeout());
        }
        Ok(())
    }
}

fn capture_timeout() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "Directory capture exceeded its time limit")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn capture_deadline_releases_a_writer_waiting_for_the_client() {
        let (sender, receiver) = tokio::sync::mpsc::channel(1);
        sender.try_send(Bytes::from_static(b"accepted")).unwrap();
        let mut producer = tokio::task::spawn_blocking(move || {
            CaptureOutput {
                sender,
                deadline: Some(Instant::now() + Duration::from_millis(50)),
            }
            .write_all(b"waiting")
        });
        let outcome = tokio::time::timeout(Duration::from_secs(2), &mut producer).await;
        drop(receiver);
        let outcome = match outcome {
            Ok(outcome) => outcome,
            Err(_) => {
                let _ = producer.await;
                panic!("The capture deadline must release the writer before the client disconnects");
            }
        };
        assert_eq!(outcome.unwrap().unwrap_err().kind(), io::ErrorKind::TimedOut);
    }

    #[tokio::test]
    async fn disconnect_releases_a_writer_without_a_deadline() {
        let (sender, receiver) = tokio::sync::mpsc::channel(1);
        sender.try_send(Bytes::from_static(b"accepted")).unwrap();
        let producer = tokio::task::spawn_blocking(move || {
            CaptureOutput {
                sender,
                deadline: None,
            }
            .write_all(b"waiting")
        });
        drop(receiver);
        let outcome = tokio::time::timeout(Duration::from_secs(2), producer)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(outcome.unwrap_err().kind(), io::ErrorKind::BrokenPipe);
    }
}
