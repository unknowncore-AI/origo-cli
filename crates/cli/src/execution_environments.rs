use crate::{endpoint, print_response};
use aros_protocol::{
    EnvironmentConfig, EnvironmentPrepareRequest, ExecutionEnvironmentQuery,
    ExecutionEnvironmentRef,
};
use clap::{Args, Subcommand};
use reqwest::{blocking::Client, Url};
use serde::Serialize;
use serde_json::json;
use std::{error::Error, fs::File, path::PathBuf};

#[derive(Subcommand)]
pub enum EnvironmentCommand {
    /// List installed exact versions, their availability and disabled state.
    List {
        /// Refresh filesystem observations of existing local software under usr/.
        #[arg(long)]
        refresh: bool,
    },
    /// Prepare a real venv as a durable execution; register its output after success.
    Prepare {
        #[arg(long)]
        request_file: PathBuf,
    },
    /// Verify and register EnvironmentConfig emitted by an environment preparation job.
    Register {
        /// Local JSON file containing the generated EnvironmentConfig definition.
        #[arg(long)]
        definition: PathBuf,
    },
    /// Stop selecting this exact version for future jobs; existing jobs continue.
    Disable {
        #[arg(long)]
        reference: PathBuf,
    },
    /// Re-verify installed materials and allow future jobs to select this version.
    Enable {
        #[arg(long)]
        reference: PathBuf,
    },
    #[command(
        name = "seedenv",
        about = "Find, prepare and reuse research software through SeedEnv"
    )]
    SeedEnv {
        #[command(subcommand)]
        command: SeedEnvCommand,
    },
}

#[derive(Subcommand)]
pub enum SeedEnvCommand {
    #[command(about = "Read the installed SeedEnv catalogue and latest preparation")]
    Catalog,
    #[command(about = "Plan the selected modules without installing software")]
    Plan {
        #[arg(required = true, num_args = 1..)]
        selections: Vec<String>,
        #[arg(long)]
        command_id: Option<String>,
        #[command(flatten)]
        options: SeedEnvOptions,
    },
    #[command(about = "Prepare selected modules as a durable execution")]
    Prepare {
        #[arg(required = true, num_args = 1..)]
        selections: Vec<String>,
        #[arg(long)]
        command_id: String,
        #[command(flatten)]
        options: SeedEnvOptions,
    },
    #[command(about = "Read preparation status, results and registered environments")]
    Status { execution_id: String },
}

#[derive(Args, Serialize)]
pub struct SeedEnvOptions {
    #[arg(long)]
    offline: bool,
    #[arg(long)]
    find_links: Vec<String>,
}

pub fn run(
    client: &Client,
    base: &Url,
    command: Option<EnvironmentCommand>,
) -> Result<(), Box<dyn Error>> {
    match command.unwrap_or(EnvironmentCommand::List { refresh: false }) {
        EnvironmentCommand::List { refresh } => print_response(
            client
                .get(endpoint(base, &["v1", "execution-environments"])?)
                .query(&ExecutionEnvironmentQuery { refresh })
                .send()?,
        ),
        EnvironmentCommand::Prepare { request_file } => {
            let request: EnvironmentPrepareRequest =
                serde_json::from_reader(File::open(request_file)?)?;
            print_response(
                client
                    .post(endpoint(
                        base,
                        &["v1", "execution-environments", "prepare"],
                    )?)
                    .json(&request)
                    .send()?,
            )
        }
        EnvironmentCommand::Register { definition } => {
            let definition: EnvironmentConfig = serde_json::from_reader(File::open(definition)?)?;
            print_response(
                client
                    .post(endpoint(base, &["v1", "execution-environments"])?)
                    .json(&definition)
                    .send()?,
            )
        }
        EnvironmentCommand::Disable { reference } => switch(client, base, "disable", reference),
        EnvironmentCommand::Enable { reference } => switch(client, base, "enable", reference),
        EnvironmentCommand::SeedEnv { command } => seedenv(client, base, command),
    }
}

fn seedenv(client: &Client, base: &Url, command: SeedEnvCommand) -> Result<(), Box<dyn Error>> {
    let url = endpoint(base, &["v1", "research", "seedenv"])?;
    let (action, selections, command_id, options) = match command {
        SeedEnvCommand::Catalog => return print_response(client.get(url).send()?),
        SeedEnvCommand::Status { execution_id } => {
            return print_response(
                client
                    .get(url)
                    .query(&[("execution_id", execution_id)])
                    .send()?,
            )
        }
        SeedEnvCommand::Plan {
            selections,
            command_id,
            options,
        } => ("plan", selections, crate::id(command_id), options),
        SeedEnvCommand::Prepare {
            selections,
            command_id,
            options,
        } => ("prepare", selections, command_id, options),
    };
    let send = || -> Result<(), Box<dyn Error>> {
        print_response(client.post(url).json(&json!({
            "action": action, "selections": selections, "command_id": command_id, "options": options,
        })).send()?)
    };
    send().map_err(|error| {
        format!("{error}\nCommand identity: {command_id}; retain it when retrying the same input.")
            .into()
    })
}

fn switch(
    client: &Client,
    base: &Url,
    operation: &str,
    path: PathBuf,
) -> Result<(), Box<dyn Error>> {
    let reference: ExecutionEnvironmentRef = serde_json::from_reader(File::open(path)?)?;
    print_response(
        client
            .post(endpoint(
                base,
                &["v1", "execution-environments", operation],
            )?)
            .json(&reference)
            .send()?,
    )
}
