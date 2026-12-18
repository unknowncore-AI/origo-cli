use super::desktop_unreachable;
use crate::error::{execution_blocking, ApiError};
use aros_execution::LocalExecutor;
use std::{io, pin::Pin, process::Stdio, sync::Arc, task::{Context, Poll}, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncWrite, BufReader, Join, ReadBuf},
    process::{ChildStdin, ChildStdout, Command},
    sync::oneshot,
};

pub(super) struct DesktopPipe {
    pipe: Join<ChildStdout, ChildStdin>,
    _closed: oneshot::Sender<()>,
}

impl AsyncRead for DesktopPipe {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buffer: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.pipe).poll_read(cx, buffer)
    }
}

impl AsyncWrite for DesktopPipe {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, bytes: &[u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.pipe).poll_write(cx, bytes)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.pipe).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.pipe).poll_shutdown(cx)
    }
}

pub(super) async fn open(executor: Arc<LocalExecutor>, id: &str) -> Result<BufReader<DesktopPipe>, ApiError> {
    let identity = id.to_owned();
    let command = execution_blocking(move || executor.connection_browser_transport(&identity)).await?;
    let mut child = Command::from(command).kill_on_drop(true)
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit()).spawn()
        .map_err(|error| {
            tracing::warn!(connection = %id, %error, "Connection desktop transport could not start");
            desktop_unreachable(false)
        })?;
    let input = child.stdin.take().expect("piped desktop transport input");
    let output = child.stdout.take().expect("piped desktop transport output");
    let (closed, on_close) = oneshot::channel();
    let identity = id.to_owned();
    tokio::spawn(async move {
        tokio::select! {
            result = child.wait() => {
                if let Err(error) = result {
                    tracing::warn!(connection = %identity, %error, "Connection desktop transport could not be reaped");
                }
            },
            _ = on_close => {
                let _ = child.start_kill();
                if let Err(error) = child.wait().await {
                    tracing::warn!(connection = %identity, %error, "Connection desktop transport could not be reaped");
                }
            },
        }
    });
    let mut stream = BufReader::new(DesktopPipe { pipe: tokio::io::join(output, input), _closed: closed });
    let mut reply = String::new();
    tokio::time::timeout(Duration::from_secs(10), stream.read_line(&mut reply)).await
        .map_err(|error| {
            tracing::warn!(connection = %id, %error, "Connection desktop transport timed out");
            desktop_unreachable(true)
        })?
        .map_err(|error| {
            tracing::warn!(connection = %id, %error, "Connection desktop transport failed");
            desktop_unreachable(false)
        })?;
    let reply: serde_json::Value = serde_json::from_str(&reply).map_err(|error| {
        tracing::warn!(connection = %id, %error, "Connection desktop transport ended before opening the desktop");
        desktop_unreachable(false)
    })?;
    if reply["ready"] != true {
        tracing::warn!(connection = %id, error = ?reply.get("error"), "Connection desktop loopback connection failed");
        return Err(desktop_unreachable(reply["timeout"] == true));
    }
    Ok(stream)
}

pub(super) struct ConnectionTask(pub tokio::task::JoinHandle<()>);

impl Drop for ConnectionTask {
    fn drop(&mut self) { self.0.abort(); }
}
