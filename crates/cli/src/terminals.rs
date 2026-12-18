use crate::execution_args::{ResourceArgs, RunArgs};
use crate::{endpoint, print_response};
use aros_protocol::*;
use clap::Subcommand;
use futures_util::{SinkExt, StreamExt};
use reqwest::blocking::Client;
use std::{
    error::Error,
    fs::File,
    io::{self, IsTerminal, Read, Write},
    path::PathBuf,
    time::Duration,
};
use tokio_tungstenite::tungstenite::{
    client::IntoClientRequest, handshake::client::Request, Message,
};
use uuid::Uuid;

#[derive(Subcommand)]
pub enum TerminalCommand {
    Create {
        request: PathBuf,
        #[command(flatten)]
        resources: ResourceArgs,
    },
    /// Start a persistent PTY using explicit program/argv after --.
    Run {
        #[command(flatten)]
        execution: RunArgs,
        #[arg(long, default_value_t = 24)]
        rows: u16,
        #[arg(long, default_value_t = 80)]
        cols: u16,
    },
    Show {
        terminal_id: String,
        #[arg(long, default_value_t = 0)]
        cursor: u64,
        #[arg(long, default_value_t = 65536)]
        max_bytes: usize,
    },
    Input {
        terminal_id: String,
        text: String,
        #[arg(long)]
        input_id: Option<String>,
    },
    Resize {
        terminal_id: String,
        rows: u16,
        cols: u16,
    },
    Close {
        terminal_id: String,
    },
    /// Attach to a terminal. Ctrl-] detaches without stopping its process.
    Attach {
        terminal_id: String,
        #[arg(long, default_value_t = 0)]
        cursor: u64,
        #[arg(long)]
        read_only: bool,
    },
}

pub fn run(
    client: &Client,
    base: &reqwest::Url,
    command: TerminalCommand,
    headers: &reqwest::header::HeaderMap,
) -> Result<(), Box<dyn Error>> {
    match command {
        TerminalCommand::Create { request, resources } => {
            let mut request: TerminalRequest = serde_json::from_reader(File::open(request)?)?;
            resources.apply(&mut request.execution);
            print_response(
                client
                    .post(endpoint(base, &["v1", "terminals"])?)
                    .json(&request)
                    .send()?,
            )
        }
        TerminalCommand::Run {
            execution,
            rows,
            cols,
        } => {
            let request = TerminalRequest {
                execution: execution.request(),
                size: TerminalSize {
                    rows,
                    cols,
                    ..Default::default()
                },
            };
            print_response(
                client
                    .post(endpoint(base, &["v1", "terminals"])?)
                    .json(&request)
                    .send()?,
            )
        }
        TerminalCommand::Show {
            terminal_id,
            cursor,
            max_bytes,
        } => print_response(
            client
                .get(endpoint(base, &["v1", "terminals", &terminal_id])?)
                .query(&[
                    ("cursor", cursor.to_string()),
                    ("max_bytes", max_bytes.to_string()),
                ])
                .send()?,
        ),
        TerminalCommand::Input {
            terminal_id,
            text,
            input_id,
        } => print_response(
            client
                .post(endpoint(base, &["v1", "terminals", &terminal_id, "input"])?)
                .json(&TerminalInputRequest {
                    input_id: input_id.unwrap_or_else(|| Uuid::new_v4().to_string()),
                    data: text.into_bytes(),
                })
                .send()?,
        ),
        TerminalCommand::Resize {
            terminal_id,
            rows,
            cols,
        } => print_response(
            client
                .post(endpoint(
                    base,
                    &["v1", "terminals", &terminal_id, "resize"],
                )?)
                .json(&TerminalSize {
                    rows,
                    cols,
                    ..Default::default()
                })
                .send()?,
        ),
        TerminalCommand::Close { terminal_id } => print_response(
            client
                .post(endpoint(base, &["v1", "terminals", &terminal_id, "close"])?)
                .send()?,
        ),
        TerminalCommand::Attach {
            terminal_id,
            cursor,
            read_only,
        } => {
            let mut url = endpoint(base, &["v1", "terminals", &terminal_id, "ws"])?;
            let scheme = if url.scheme() == "https" { "wss" } else { "ws" };
            url.set_scheme(scheme)
                .map_err(|_| "invalid websocket URL")?;
            url.query_pairs_mut()
                .append_pair("cursor", &cursor.to_string());
            let mut request = url.as_str().into_client_request()?;
            for (name, value) in headers {
                request.headers_mut().insert(name, value.clone());
            }
            tokio::runtime::Runtime::new()?.block_on(attach(request, cursor, read_only))
        }
    }
}

struct RawMode(bool);
impl Drop for RawMode {
    fn drop(&mut self) {
        if self.0 {
            let _ = crossterm::terminal::disable_raw_mode();
        }
    }
}

async fn attach(request: Request, mut cursor: u64, read_only: bool) -> Result<(), Box<dyn Error>> {
    let (socket, _) = tokio::time::timeout(
        Duration::from_secs(10),
        tokio_tungstenite::connect_async(request),
    )
    .await??;
    let (mut send, mut receive) = socket.split();
    let interactive = !read_only && io::stdin().is_terminal();
    if interactive {
        crossterm::terminal::enable_raw_mode()?;
    }
    let _raw = RawMode(interactive);
    let (input_tx, mut input_rx) = tokio::sync::mpsc::channel::<io::Result<Vec<u8>>>(16);
    if !read_only {
        std::thread::spawn(move || {
            let mut input = io::stdin().lock();
            let mut buffer = [0u8; 4096];
            loop {
                match input.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(count) => {
                        if input_tx
                            .blocking_send(Ok(buffer[..count].to_vec()))
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(error) => {
                        let _ = input_tx.blocking_send(Err(error));
                        break;
                    }
                }
            }
        });
    } else {
        drop(input_tx);
    }
    let mut stdin_open = !read_only;
    let mut writable = false;
    let mut resize = tokio::time::interval(Duration::from_millis(500));
    let mut previous_size = None;
    loop {
        tokio::select! {
            next = receive.next() => {
                let message = match next {
                    Some(Ok(Message::Text(text))) => serde_json::from_str::<TerminalServerMessage>(&text)?,
                    Some(Ok(Message::Close(_))) | None => {
                        eprintln!("\r\nTerminal connection closed at byte cursor {cursor}.");
                        break;
                    },
                    Some(Ok(Message::Ping(data))) => { send.send(Message::Pong(data)).await?; continue; },
                    Some(Ok(_)) => continue,
                    Some(Err(error)) => return Err(format!("terminal disconnected at byte cursor {cursor}: {error}").into()),
                };
                let mut input_unavailable = None;
                let output = match message {
                    TerminalServerMessage::Attached { attachment } => {
                        writable = attachment.writable;
                        if !writable {
                            if let Some(error) = attachment.receipt.error {
                                if read_only { eprintln!("\r\n{error}"); }
                                else { input_unavailable = Some(error); }
                            }
                        }
                        Some(attachment.output)
                    },
                    TerminalServerMessage::Output { output } => Some(output),
                    TerminalServerMessage::InputAck { receipt } => {
                        if let Some(error) = receipt.error {
                            return Err(format!("terminal input {}: {error} (cursor {cursor})", receipt.input_id).into());
                        }
                        None
                    },
                    TerminalServerMessage::Error { error } => return Err(format!("{}: {} (cursor {cursor})", error.code, error.message).into()),
                    _ => None,
                };
                if let Some(output) = output {
                    if output.gap { eprintln!("\r\nOutput before byte {} is no longer retained.", output.oldest_cursor); }
                    io::stdout().lock().write_all(&output.data)?; io::stdout().flush()?;
                    cursor = output.next_cursor;
                    if output.eof { break; }
                }
                if let Some(error) = input_unavailable {
                    // Leaving this UI restores raw mode and never stops the
                    // native execution. Its receipt/output/cancel remain usable.
                    return Err(format!("terminal input unavailable at byte cursor {cursor}: {error}").into());
                }
            },
            input = input_rx.recv(), if stdin_open && writable => {
                match input {
                    Some(Ok(data)) => {
                        if interactive && data.contains(&0x1d) { eprintln!("\r\nDetached at byte cursor {cursor}."); break; }
                        let input = TerminalClientMessage::Input { input: TerminalInputRequest { input_id: Uuid::new_v4().to_string(), data } };
                        send.send(Message::Text(serde_json::to_string(&input)?.into())).await?;
                    },
                    Some(Err(error)) => return Err(error.into()),
                    None => stdin_open = false,
                }
            },
            _ = resize.tick(), if interactive && writable => {
                if let Ok((cols, rows)) = crossterm::terminal::size() {
                    if previous_size != Some((cols, rows)) {
                        let message = TerminalClientMessage::Resize { size: TerminalSize { rows, cols, ..Default::default() } };
                        send.send(Message::Text(serde_json::to_string(&message)?.into())).await?;
                        previous_size = Some((cols, rows));
                    }
                }
            },
        }
    }
    let _ = send.send(Message::Close(None)).await;
    Ok(())
}
