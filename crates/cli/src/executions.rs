use crate::execution_args::{BatchArgs, ResourceArgs};
use crate::{checked, endpoint, print_response};
use aros_protocol::{ExecutionRequest, OutputChunk};
use clap::Subcommand;
use reqwest::blocking::Client;
use serde_json::Value;
use std::{
    error::Error,
    fs::File,
    io::{self, BufRead, BufReader, Write},
    path::PathBuf,
};

#[derive(Subcommand)]
pub enum ExecutionCommand {
    Backends,
    /// List exact, configured scientific environment versions and availability.
    Environments {
        #[command(subcommand)]
        command: Option<crate::execution_environments::EnvironmentCommand>,
    },
    /// Show shared local capacity, default reservations, usage and queue count.
    Resources,
    /// Start explicit program/argv without preparing a request file.
    Run(BatchArgs),
    List {
        #[arg(long)]
        run_id: Option<String>,
        #[arg(long)]
        after: Option<String>,
        #[arg(long, default_value_t = 100)]
        limit: usize,
    },
    Start {
        request: PathBuf,
        #[command(flatten)]
        resources: ResourceArgs,
    },
    Show {
        execution_id: String,
    },
    Cancel {
        execution_id: String,
    },
    Output {
        execution_id: String,
        #[arg(long, default_value = "stdout", value_parser = ["stdout", "stderr"])]
        stream: String,
        #[arg(long, default_value_t = 0)]
        offset: u64,
        #[arg(long, default_value_t = 65536)]
        max_bytes: usize,
        #[arg(long)]
        follow: bool,
        /// Print captured bytes instead of JSON observations.
        #[arg(long)]
        raw: bool,
    },
}

pub fn run(
    client: &Client,
    base: &reqwest::Url,
    command: ExecutionCommand,
) -> Result<(), Box<dyn Error>> {
    match command {
        ExecutionCommand::Backends => print_response(
            client
                .get(endpoint(base, &["v1", "execution-backends"])?)
                .send()?,
        ),
        ExecutionCommand::Environments { command } => {
            crate::execution_environments::run(client, base, command)
        }
        ExecutionCommand::Resources => print_response(
            client
                .get(endpoint(base, &["v1", "execution", "resources"])?)
                .send()?,
        ),
        ExecutionCommand::Run(args) => launch(client, base, args),
        ExecutionCommand::List {
            run_id,
            after,
            limit,
        } => {
            let mut query = vec![("limit", limit.to_string())];
            if let Some(id) = run_id {
                query.push(("run_id", id));
            }
            if let Some(id) = after {
                query.push(("after", id));
            }
            print_response(
                client
                    .get(endpoint(base, &["v1", "executions"])?)
                    .query(&query)
                    .send()?,
            )
        }
        ExecutionCommand::Start { request, resources } => {
            let mut request: ExecutionRequest = serde_json::from_reader(File::open(request)?)?;
            resources.apply(&mut request);
            print_response(
                client
                    .post(endpoint(base, &["v1", "executions"])?)
                    .json(&request)
                    .send()?,
            )
        }
        ExecutionCommand::Show { execution_id } => print_response(
            client
                .get(endpoint(base, &["v1", "executions", &execution_id])?)
                .send()?,
        ),
        ExecutionCommand::Cancel { execution_id } => print_response(
            client
                .post(endpoint(
                    base,
                    &["v1", "executions", &execution_id, "cancel"],
                )?)
                .send()?,
        ),
        ExecutionCommand::Output {
            execution_id,
            stream,
            offset,
            max_bytes,
            follow,
            raw,
        } => {
            let mut path = vec!["v1", "executions", &execution_id, "output"];
            if follow {
                path.push("stream");
            }
            let response = checked(
                client
                    .get(endpoint(base, &path)?)
                    .query(&[
                        ("stream", stream),
                        ("offset", offset.to_string()),
                        ("max_bytes", max_bytes.to_string()),
                        ("follow", follow.to_string()),
                    ])
                    .send()?,
            )?;
            if !follow {
                if raw {
                    let chunk: OutputChunk = response.json()?;
                    io::stdout().lock().write_all(&chunk.data)?;
                    return Ok(());
                }
                return print_response(response);
            }
            let mut event = String::new();
            let mut data = Vec::new();
            let mut output = io::stdout().lock();
            let mut cursor = offset;
            let mut finished = false;
            for line in BufReader::new(response).lines() {
                let line = line.map_err(|error| {
                    format!("execution output disconnected at byte offset {cursor}: {error}")
                })?;
                if let Some(value) = line.strip_prefix("event:") {
                    event = value.trim().to_owned();
                }
                if let Some(value) = line.strip_prefix("data:") {
                    data.push(value.strip_prefix(' ').unwrap_or(value).to_owned());
                }
                if line.is_empty() && !data.is_empty() {
                    let value: Value = serde_json::from_str(&data.join("\n"))?;
                    if event == "stream_error" {
                        return Err(format!("execution output stream: {value}").into());
                    }
                    if event == "output" {
                        let chunk: OutputChunk = serde_json::from_value(value.clone())?;
                        if raw {
                            output.write_all(&chunk.data)?;
                        }
                        cursor = chunk.next_offset;
                    }
                    if event == "receipt" {
                        finished = true;
                    }
                    if !raw {
                        writeln!(output, "{value}")?;
                    }
                    output.flush()?;
                    data.clear();
                    event.clear();
                }
            }
            if !finished {
                return Err(format!("execution output disconnected at byte offset {cursor} before its final receipt").into());
            }
            Ok(())
        }
    }
}

pub fn launch(client: &Client, base: &reqwest::Url, args: BatchArgs) -> Result<(), Box<dyn Error>> {
    let request = args.request()?;
    print_response(
        client
            .post(endpoint(base, &["v1", "executions"])?)
            .json(&request)
            .send()
            .map_err(|error| format!("{error}\nExecution identity: {}. Reuse --execution-id {} with the same command and input to recover its result.", request.execution_id, request.execution_id))?,
    )
}
