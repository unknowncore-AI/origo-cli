//! The account inbox and its delivery receipts use the Research-owned API.
use crate::{endpoint, print_response};
use aros_protocol::{NotificationChannelWrite, NotificationReadRequest, NotificationRetryRequest};
use clap::Subcommand;
use reqwest::blocking::Client;
use std::{error::Error, fs::File, path::PathBuf};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

#[derive(Subcommand)]
pub enum NotificationCommand {
    /// Read the newest inbox page; --before continues at next_before.
    List {
        #[arg(long)]
        before: Option<u64>,
        #[arg(long, default_value_t = 50)]
        limit: u64,
        #[arg(long)]
        unread: bool,
    },
    /// Mark one item read without answering or resuming its research.
    Read { id: String },
    /// Read external delivery outcomes for an inbox item.
    Deliveries { id: String },
    /// List the account's configured channels; no channel is enabled implicitly.
    Channels,
    /// Save a NotificationChannelWrite JSON file at its expected revision.
    Channel { id: String, request: PathBuf },
    /// Retry one failed delivery, preserving its delivery identity.
    Retry {
        id: String,
        /// Accept that the previous delivery may already have reached its recipient.
        #[arg(long)]
        allow_uncertain: bool,
    },
}

pub fn run(client: &Client, base: &reqwest::Url, command: NotificationCommand) -> Result<()> {
    let route = |suffix: &[&str]| {
        let mut parts = vec!["v1", "research"];
        parts.extend_from_slice(suffix);
        endpoint(base, &parts)
    };
    let response = match command {
        NotificationCommand::List {
            before,
            limit,
            unread,
        } => {
            let mut url = route(&["notifications"])?;
            {
                let mut query = url.query_pairs_mut();
                query.append_pair("limit", &limit.to_string());
                query.append_pair("unread", if unread { "true" } else { "false" });
                if let Some(before) = before {
                    query.append_pair("before", &before.to_string());
                }
            }
            client.get(url).send()?
        }
        NotificationCommand::Read { id } => client
            .post(route(&["notifications", &id, "read"])?)
            .json(&NotificationReadRequest::default())
            .send()?,
        NotificationCommand::Deliveries { id } => client
            .get(route(&["notifications", &id, "deliveries"])?)
            .send()?,
        NotificationCommand::Channels => client.get(route(&["notification-channels"])?).send()?,
        NotificationCommand::Channel { id, request } => {
            let request: NotificationChannelWrite = serde_json::from_reader(File::open(request)?)?;
            client
                .put(route(&["notification-channels", &id])?)
                .json(&request)
                .send()?
        }
        NotificationCommand::Retry {
            id,
            allow_uncertain,
        } => client
            .post(route(&["notification-deliveries", &id, "retry"])?)
            .json(&NotificationRetryRequest { allow_uncertain })
            .send()?,
    };
    print_response(response)
}
