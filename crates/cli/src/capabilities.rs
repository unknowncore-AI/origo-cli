//! Programmatic control surfaces reuse the same durable operations as Web.
use crate::{endpoint, id};
use clap::Subcommand;
use reqwest::{
    blocking::{Client, Response},
    Url,
};
use serde_json::{json, Value};
use std::{error::Error, fs::File, io, path::PathBuf};
type Result<T> = std::result::Result<T, Box<dyn Error>>;

fn document(path: PathBuf) -> Result<Value> {
    Ok(if path.as_os_str() == "-" {
        serde_json::from_reader(io::stdin().lock())?
    } else {
        serde_json::from_reader(File::open(path)?)?
    })
}

#[derive(Subcommand)]
pub enum McpCommand {
    Servers,
    /// Inspect, start or clear authorization for a configured MCP connection.
    Auth {
        server_id: String,
        #[command(subcommand)]
        command: McpAuthCommand,
    },
    /// Manage execution registrations for an exact installed package version.
    Packages {
        #[command(subcommand)]
        command: McpPackageCommand,
    },
    Save {
        file: PathBuf,
    },
    Discover {
        server_id: String,
    },
    /// Submit an MCP method and JSON parameters; invocation-id makes retries repeatable.
    Call {
        server_id: String,
        method: String,
        #[arg(long)]
        params: Option<PathBuf>,
        #[arg(long)]
        invocation_id: Option<String>,
    },
    Invocations {
        #[arg(long)]
        server_id: Option<String>,
        #[arg(long, default_value_t = 100)]
        limit: usize,
    },
    Show {
        invocation_id: String,
    },
    Poll {
        invocation_id: String,
    },
    Cancel {
        invocation_id: String,
    },
    /// JSON document contains input_responses for the pending server task.
    Input {
        invocation_id: String,
        file: PathBuf,
    },
}

#[derive(Subcommand)]
pub enum McpAuthCommand {
    Status,
    /// Return a one-use launch_url to open in a browser; no client secret is printed.
    Authorize,
    Clear,
}

#[derive(Subcommand)]
pub enum McpPackageCommand {
    List,
    Activate {
        kind: String,
        name: String,
        revision: String,
    },
    Disable {
        kind: String,
        name: String,
        revision: String,
    },
    Unregister {
        kind: String,
        name: String,
        revision: String,
    },
}

pub fn mcp(client: &Client, base: &Url, command: McpCommand) -> Result<Response> {
    let path = |parts: &[&str]| {
        let mut all = vec!["v1", "mcp"];
        all.extend_from_slice(parts);
        endpoint(base, &all)
    };
    Ok(match command {
        McpCommand::Auth { server_id, command } => match command {
            McpAuthCommand::Status => client
                .get(path(&["servers", &server_id, "oauth"])?)
                .send()?,
            McpAuthCommand::Authorize => client
                .post(path(&["servers", &server_id, "oauth", "authorize"])?)
                .json(&aros_protocol::McpOAuthAuthorizeRequest::default())
                .send()?,
            McpAuthCommand::Clear => client
                .delete(path(&["servers", &server_id, "oauth"])?)
                .send()?,
        },
        McpCommand::Packages { command } => match command {
            McpPackageCommand::List => client.get(path(&["packages"])?).send()?,
            McpPackageCommand::Activate {
                kind,
                name,
                revision,
            } => client
                .post(path(&["packages", "activate"])?)
                .json(&aros_protocol::McpPackageRequest {
                    kind,
                    name,
                    revision,
                    command_id: None,
                })
                .send()?,
            McpPackageCommand::Disable {
                kind,
                name,
                revision,
            } => client
                .post(path(&["packages", "disable"])?)
                .json(&aros_protocol::McpPackageRequest {
                    kind,
                    name,
                    revision,
                    command_id: None,
                })
                .send()?,
            McpPackageCommand::Unregister {
                kind,
                name,
                revision,
            } => client
                .post(path(&["packages", "unregister"])?)
                .json(&aros_protocol::McpPackageRequest {
                    kind,
                    name,
                    revision,
                    command_id: None,
                })
                .send()?,
        },
        McpCommand::Servers => client.get(path(&["servers"])?).send()?,
        McpCommand::Save { file } => {
            let config: aros_protocol::McpServerConfig = serde_json::from_value(document(file)?)?;
            client.put(path(&["servers"])?).json(&config).send()?
        }
        McpCommand::Discover { server_id } => client
            .post(path(&["servers", &server_id, "discover"])?)
            .send()?,
        McpCommand::Call {
            server_id,
            method,
            params,
            invocation_id,
        } => {
            let params = params.map(document).transpose()?.unwrap_or(json!({}));
            let request: aros_protocol::McpRequest = serde_json::from_value(
                json!({"invocation_id":id(invocation_id),"method":method,"params":params}),
            )?;
            client
                .post(path(&["servers", &server_id, "requests"])?)
                .json(&request)
                .send()?
        }
        McpCommand::Invocations { server_id, limit } => {
            let mut url = path(&["invocations"])?;
            url.query_pairs_mut()
                .append_pair("limit", &limit.to_string());
            if let Some(server) = server_id {
                url.query_pairs_mut().append_pair("server_id", &server);
            }
            client.get(url).send()?
        }
        McpCommand::Show { invocation_id } => {
            client.get(path(&["invocations", &invocation_id])?).send()?
        }
        McpCommand::Poll { invocation_id } => client
            .post(path(&["invocations", &invocation_id, "poll"])?)
            .send()?,
        McpCommand::Cancel { invocation_id } => client
            .post(path(&["invocations", &invocation_id, "cancel"])?)
            .send()?,
        McpCommand::Input {
            invocation_id,
            file,
        } => {
            let input: aros_protocol::McpTaskInput = serde_json::from_value(document(file)?)?;
            client
                .post(path(&["invocations", &invocation_id, "input"])?)
                .json(&input)
                .send()?
        }
    })
}

#[derive(Subcommand)]
pub enum ScheduleCommand {
    List {
        #[arg(long)]
        project_id: Option<String>,
        #[arg(long)]
        session_id: Option<String>,
        #[arg(long)]
        after: Option<String>,
        #[arg(long, default_value_t = 100)]
        limit: usize,
    },
    Show {
        id: String,
    },
    /// JSON document contains command_id, spec and optional expected_revision.
    Put {
        file: PathBuf,
    },
    Enable {
        id: String,
        #[arg(long)]
        command_id: Option<String>,
        #[arg(long)]
        revision: Option<u64>,
    },
    Disable {
        id: String,
        #[arg(long)]
        command_id: Option<String>,
        #[arg(long)]
        revision: Option<u64>,
    },
    /// Remove future executions without deleting earlier research results.
    Delete {
        id: String,
        #[arg(long)]
        command_id: Option<String>,
        #[arg(long)]
        revision: Option<u64>,
    },
    History {
        id: String,
        #[arg(long)]
        before_sequence: Option<u64>,
        #[arg(long, default_value_t = 100)]
        limit: usize,
    },
}
pub fn schedule(client: &Client, base: &Url, command: ScheduleCommand) -> Result<Response> {
    let revision_for = |ident: &str, selected: Option<u64>| -> Result<u64> {
        match selected {
            Some(revision) => Ok(revision),
            None => crate::checked(
                client
                    .get(endpoint(base, &["v1", "schedules", ident])?)
                    .send()?,
            )?
            .json::<Value>()?["revision"]
                .as_u64()
                .ok_or_else(|| "Schedule response has no revision".into()),
        }
    };
    Ok(match command {
        ScheduleCommand::List {
            project_id,
            session_id,
            after,
            limit,
        } => {
            let mut url = endpoint(base, &["v1", "schedules"])?;
            for (key, value) in [
                ("project_id", project_id),
                ("session_id", session_id),
                ("after", after),
                ("limit", Some(limit.to_string())),
            ] {
                if let Some(value) = value {
                    url.query_pairs_mut().append_pair(key, &value);
                }
            }
            client.get(url).send()?
        }
        ScheduleCommand::Show { id } => client
            .get(endpoint(base, &["v1", "schedules", &id])?)
            .send()?,
        ScheduleCommand::Put { file } => client
            .post(endpoint(base, &["v1", "schedules"])?)
            .json(&document(file)?)
            .send()?,
        ScheduleCommand::Enable {
            id: ident,
            command_id,
            revision,
        } => client
            .post(endpoint(base, &["v1", "schedules", &ident, "enabled"])?)
            .json(&json!({"command_id":id(command_id),"enabled":true,"expected_revision":revision_for(&ident,revision)?}))
            .send()?,
        ScheduleCommand::Disable {
            id: ident,
            command_id,
            revision,
        } => client
            .post(endpoint(base, &["v1", "schedules", &ident, "enabled"])?)
            .json(
                &json!({"command_id":id(command_id),"enabled":false,"expected_revision":revision_for(&ident,revision)?}),
            )
            .send()?,
        ScheduleCommand::Delete {
            id: ident,
            command_id,
            revision,
        } => client
            .post(endpoint(base, &["v1", "schedules", &ident, "delete"])?)
            .json(&json!({"command_id":id(command_id),"expected_revision":revision_for(&ident,revision)?}))
            .send()?,
        ScheduleCommand::History {
            id,
            before_sequence,
            limit,
        } => {
            let mut url = endpoint(base, &["v1", "schedules", &id, "history"])?;
            url.query_pairs_mut()
                .append_pair("limit", &limit.to_string());
            if let Some(before) = before_sequence {
                url.query_pairs_mut()
                    .append_pair("before_seq", &before.to_string());
            }
            client.get(url).send()?
        }
    })
}

#[derive(Subcommand)]
pub enum LoopCommand {
    Profiles,
    List,
    /// JSON document contains command_id and the attachment spec (scope/profile/workspace).
    Create {
        file: PathBuf,
    },
    Show {
        id: String,
    },
    Input {
        id: String,
        text: String,
        #[arg(long)]
        command_id: Option<String>,
    },
    Inputs {
        id: String,
        #[arg(long, default_value_t = 0)]
        after_sequence: u64,
    },
    Output {
        id: String,
        input_id: String,
        #[arg(long, default_value = "stdout")]
        stream: String,
        #[arg(long, default_value_t = 0)]
        offset: u64,
        #[arg(long, default_value_t = 32768)]
        max_bytes: usize,
    },
    Cancel {
        id: String,
        #[arg(long)]
        command_id: Option<String>,
    },
}
pub fn agent_loop(client: &Client, base: &Url, command: LoopCommand) -> Result<Response> {
    let path = |parts: &[&str]| {
        let mut all = vec!["v1", "agent-loops"];
        all.extend_from_slice(parts);
        endpoint(base, &all)
    };
    Ok(match command {
        LoopCommand::Profiles => client.get(path(&["profiles"])?).send()?,
        LoopCommand::List => client.get(path(&[])?).send()?,
        LoopCommand::Create { file } => client.post(path(&[])?).json(&document(file)?).send()?,
        LoopCommand::Show { id } => client.get(path(&[&id])?).send()?,
        LoopCommand::Input {
            id: ident,
            text,
            command_id,
        } => client
            .post(path(&[&ident, "input"])?)
            .json(&json!({"text":text,"command_id":id(command_id)}))
            .send()?,
        LoopCommand::Inputs { id, after_sequence } => client
            .get(path(&[&id, "input"])?)
            .query(&[("after_sequence", after_sequence)])
            .send()?,
        LoopCommand::Output {
            id,
            input_id,
            stream,
            offset,
            max_bytes,
        } => client
            .get(path(&[&id, "output"])?)
            .query(&[
                ("input_id", input_id),
                ("stream", stream),
                ("offset", offset.to_string()),
                ("max_bytes", max_bytes.to_string()),
            ])
            .send()?,
        LoopCommand::Cancel {
            id: ident,
            command_id,
        } => client
            .post(path(&[&ident, "cancel"])?)
            .json(&json!({"command_id":id(command_id)}))
            .send()?,
    })
}
