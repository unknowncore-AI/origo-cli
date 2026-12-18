//! Model setup over the same provider catalogue and saved connections as Web.
mod catalog;
mod input;
use crate::{checked, endpoint};
use aros_protocol::{
    ConfigureResearchModelDefaultsInput, ModelConfig, ModelConnection, ModelConnectionWrite,
    ModelDiscoveryRequest, ModelProviderCatalog,
};
use clap::{Args, Subcommand};
use reqwest::blocking::{Client, Response};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    error::Error,
    io::{self, IsTerminal},
    path::PathBuf,
    time::Duration,
};
type Result<T> = std::result::Result<T, Box<dyn Error>>;

#[derive(Subcommand)]
pub enum ModelsCommand {
    /// Read saved model connections as JSON.
    List,
    /// Read the Host's current provider catalogue.
    Providers {
        #[arg(long)]
        json: bool,
    },
    /// Save a provider account, optionally choosing its default model.
    Connect(ConnectArgs),
    /// Save an explicit ModelConnectionWrite JSON file.
    Save {
        #[arg(long)]
        file: PathBuf,
    },
    /// Remove one saved model service and its stored key, retaining research records.
    Remove { connection: String },
    /// Read user-wide research model defaults, or save a complete configuration file.
    Defaults {
        #[arg(long, env = "ORIGO_USER_ID")]
        user: Option<String>,
        /// ConfigureResearchModelDefaultsInput JSON with command_id and expected_revision.
        #[arg(long)]
        file: Option<PathBuf>,
    },
}

#[derive(Args, Default)]
pub struct ConnectArgs {
    /// Provider ID from `models providers`, or `custom` for a gateway.
    provider: Option<String>,
    /// Gateway, local server or cloud deployment endpoint.
    #[arg(long)]
    base_url: Option<String>,
    /// Native adapter for a custom endpoint; defaults to openai_compatible.
    #[arg(long)]
    protocol: Option<String>,
    /// Model or deployment ID. Otherwise choose from the discovered directory.
    #[arg(long)]
    model: Option<String>,
    /// Save the service account without choosing a default model.
    #[arg(long, conflicts_with = "model")]
    account_only: bool,
    /// Read the API key from standard input; never from command-line arguments.
    #[arg(long, conflicts_with_all=["key_file", "key_env"])]
    key_stdin: bool,
    #[arg(long, conflicts_with = "key_env")]
    key_file: Option<PathBuf>,
    /// Read this process's environment variable and save its value at the Host.
    #[arg(long)]
    key_env: Option<String>,
    /// Reuse this saved connection identity, or create a new one when omitted.
    #[arg(long)]
    connection: Option<String>,
    #[arg(long)]
    label: Option<String>,
    /// Adapter option such as region=us-east-1 or auth=iam; repeat as needed.
    #[arg(long="option", value_parser=parse_option)]
    options: Vec<(String, Value)>,
    #[arg(long)]
    json: bool,
}

fn parse_option(value: &str) -> std::result::Result<(String, Value), String> {
    let (name, raw) = value.split_once('=').ok_or("Use --option name=value")?;
    if name.is_empty() {
        return Err("An adapter option requires a name".into());
    }
    Ok((
        name.into(),
        serde_json::from_str(raw).unwrap_or_else(|_| Value::String(raw.into())),
    ))
}

pub fn run(client: &Client, base: &reqwest::Url, command: ModelsCommand) -> Result<()> {
    match command {
        ModelsCommand::List => {
            print_json(&checked(client.get(endpoint(base, &["v1", "models"])?).send()?)?.json()?)
        }
        ModelsCommand::Save { file } => {
            let request: ModelConnectionWrite =
                serde_json::from_reader(std::fs::File::open(file)?)?;
            print_json(
                &checked(
                    client
                        .put(endpoint(base, &["v1", "models"])?)
                        .json(&request)
                        .send()?,
                )?
                .json()?,
            )
        }
        ModelsCommand::Remove { connection } => {
            checked(
                client
                    .delete(endpoint(base, &["v1", "models", &connection])?)
                    .send()?,
            )?;
            print_json(&json!({"connection_id": connection, "removed": true}))
        }
        ModelsCommand::Defaults { user, file } => {
            let scope = crate::research::model_defaults_scope(client, base, user)?;
            let url = endpoint(base, &["v1", "research", "model-defaults"])?;
            let request = if let Some(file) = file {
                let input: ConfigureResearchModelDefaultsInput =
                    serde_json::from_reader(std::fs::File::open(file)?)?;
                if input.user_id != scope.user_id {
                    return Err("Model defaults must belong to the current research user".into());
                }
                client.post(url).json(&input)
            } else {
                client.get(url).query(&[("user_id", &scope.user_id)])
            };
            print_json(&checked(request.send()?)?.json()?)
        }
        ModelsCommand::Providers { json } => {
            let providers = providers(client, base)?;
            if json {
                return print_json(&serde_json::to_value(providers)?);
            }
            for item in providers.profiles {
                println!(
                    "{:<18} {}{}",
                    item.id,
                    item.label,
                    item.base_url
                        .map(|url| format!(" · {url}"))
                        .unwrap_or_default()
                );
            }
            println!("custom             Your gateway or compatible model server");
            Ok(())
        }
        ModelsCommand::Connect(args) => connect(client, base, args),
    }
}

fn providers(client: &Client, base: &reqwest::Url) -> Result<ModelProviderCatalog> {
    Ok(checked(
        client
            .get(endpoint(base, &["v1", "models", "providers"])?)
            .send()?,
    )?
    .json()?)
}

pub(crate) fn setup(client: &Client, base: &reqwest::Url) -> Result<()> {
    let saved: Vec<ModelConnection> =
        checked(client.get(endpoint(base, &["v1", "models"])?).send()?)?.json()?;
    if !saved.iter().any(|item| item.configured) {
        connect(client, base, ConnectArgs::default())?;
    }
    Ok(())
}

fn connect(client: &Client, base: &reqwest::Url, args: ConnectArgs) -> Result<()> {
    let profiles = providers(client, base)?;
    let interactive = io::stdin().is_terminal();
    let provider = match args.provider {
        Some(id) => id,
        None if interactive => {
            for item in &profiles.profiles {
                eprintln!("{:<18} {}", item.id, item.label);
            }
            eprintln!("custom             Your gateway or model server");
            input::line("Provider: ")?
        }
        None => {
            return Err(
                "Specify a provider ID; `origo models providers` lists available providers.".into(),
            )
        }
    };
    let profile = profiles.profiles.iter().find(|p| p.id == provider);
    if profile.is_none() && provider != "custom" {
        return Err(format!(
            "Unknown provider {provider:?}. Use `models providers`, or `custom --base-url URL`."
        )
        .into());
    }
    let protocol = args.protocol.unwrap_or_else(|| {
        profile
            .map(|p| p.protocol.clone())
            .unwrap_or_else(|| "openai_compatible".into())
    });
    let base_url = match args
        .base_url
        .or_else(|| profile.and_then(|p| p.base_url.clone()))
    {
        Some(value) => value,
        None if interactive => input::line("Model service URL: ")?,
        None => return Err("This provider requires --base-url URL.".into()),
    };
    let mut options: BTreeMap<String, Value> = args.options.into_iter().collect();
    if let Some(profile) = profile {
        if let Some(url) = &profile.catalog_url {
            options.entry("catalog_url".into()).or_insert(json!(url));
        }
        for field in &profile.required_fields {
            if matches!(field.as_str(), "base_url" | "model") || options.contains_key(field) {
                continue;
            }
            if !interactive {
                return Err(format!(
                    "{} requires --option {field}=VALUE. {}",
                    profile.label,
                    profile.notes.as_deref().unwrap_or("")
                )
                .into());
            }
            options.insert(field.clone(), json!(input::line(&format!("{field}: "))?));
        }
    }
    let api_key = if args.key_stdin {
        Some(input::stdin_key()?)
    } else if let Some(file) = args.key_file {
        Some(std::fs::read_to_string(file)?.trim().to_owned())
    } else if let Some(name) = args.key_env {
        Some(
            std::env::var(&name)
                .map_err(|_| format!("Environment variable {name} is not set"))?
                .trim()
                .to_owned(),
        )
    } else if profile.is_none_or(|p| p.key_required) {
        if !interactive {
            return Err(
                "Supply the API key through --key-stdin, --key-file PATH or --key-env NAME.".into(),
            );
        }
        Some(input::secret("API key: ")?)
    } else {
        None
    };
    if api_key.as_deref().is_some_and(str::is_empty) {
        return Err("The API key is empty.".into());
    }
    let manual = profile.is_some_and(|p| p.catalog_support == "manual_deployment");
    let no_directory = profile.is_some_and(|p| {
        matches!(
            p.catalog_support.as_str(),
            "manual_deployment" | "unavailable"
        )
    }) && !options.contains_key("catalog_url");
    let catalog = if no_directory || args.account_only || args.model.is_some() {
        json!({})
    } else {
        eprintln!("Reading available models…");
        read_directory(
            client
                .post(endpoint(base, &["v1", "models", "discover"])?)
                .timeout(Duration::from_secs(130))
                .json(&ModelDiscoveryRequest {
                    provider: protocol.clone(),
                    base_url: base_url.clone(),
                    api_key: api_key.clone(),
                    provider_options: options.clone(),
                    ..Default::default()
                })
                .send()?,
        )?
    };
    let choices = catalog::choices(&catalog);
    let model_id = match args.model {
        None if args.account_only => String::new(),
        Some(value) => value.trim().to_owned(),
        None if choices.len() == 1 => choices[0].0.clone(),
        None if interactive => {
            for (i, (id, label)) in choices.iter().enumerate() {
                eprintln!(
                    "{:>3}. {}{}",
                    i + 1,
                    id,
                    label
                        .as_ref()
                        .map(|s| format!(" · {s}"))
                        .unwrap_or_default()
                );
            }
            let chosen = input::line(if manual {
                "Deployed model name: "
            } else {
                "Model (number or ID): "
            })?;
            chosen
                .parse::<usize>()
                .ok()
                .and_then(|i| i.checked_sub(1))
                .and_then(|i| choices.get(i))
                .map(|(id, _)| id.clone())
                .unwrap_or(chosen)
        }
        None => {
            for (id, label) in &choices {
                eprintln!(
                    "{id}{}",
                    label
                        .as_ref()
                        .map(|s| format!(" · {s}"))
                        .unwrap_or_default()
                );
            }
            return Err(if no_directory || choices.is_empty() {
                "Enter --model ID supported by this service, or use --account-only to choose a model later."
            } else {
                "Choose --model ID from this directory, or run `models connect` in a terminal."
            }.into());
        }
    };
    if model_id.trim().is_empty() && !args.account_only {
        return Err("A model or deployment ID is required.".into());
    }
    let mut model = ModelConfig {
        provider: protocol,
        base_url,
        model: model_id,
        provider_options: options,
        ..Default::default()
    };
    if !model.model.is_empty() {
        enrich_model(client, base, &mut model, &catalog)?;
    }
    let account_label = profile
        .map(|p| p.label.clone())
        .unwrap_or_else(|| model.base_url.clone());
    let connection_id = args.connection.unwrap_or_else(|| {
        format!(
            "{}-{}",
            provider,
            &uuid::Uuid::new_v4().simple().to_string()[..8]
        )
    });
    let connection: ModelConnection = checked(
        client
            .put(endpoint(base, &["v1", "models"])?)
            .json(&ModelConnectionWrite {
                connection_id,
                label: args.label.unwrap_or(account_label),
                model,
                api_key,
            })
            .send()?,
    )?
    .json()?;
    if args.json {
        return print_json(&serde_json::to_value(connection)?);
    }
    println!("Saved account {}", connection.label);
    println!(
        "Start research: origo run \"Your research question\" --connection {}",
        if connection.model.model.is_empty() {
            format!("{} --model MODEL_ID", connection.connection_id)
        } else {
            connection.connection_id
        }
    );
    Ok(())
}

fn print_json(value: &Value) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

fn enrich_model(
    client: &Client,
    base: &reqwest::Url,
    model: &mut ModelConfig,
    directory: &Value,
) -> Result<()> {
    catalog::apply_metadata(model, &directory["aros_metadata"])?;
    let metadata = client
        .post(endpoint(base, &["v1", "models", "metadata"])?)
        .timeout(Duration::from_secs(15))
        .json(&json!({
            "provider": model.provider,
            "base_url": model.base_url,
            "model_ids": [model.model],
        }))
        .send()
        .and_then(Response::error_for_status)
        .and_then(Response::json::<Value>);
    match metadata {
        Ok(value) => catalog::apply_metadata(model, &value)?,
        Err(_) => eprintln!("Model metadata is unavailable. Using the selected model settings."),
    }
    Ok(())
}

fn read_directory(response: Response) -> Result<Value> {
    let status = response.status();
    let value: Value = response.json()?;
    if status.is_success() {
        return Ok(value);
    }
    let message = value["message"]
        .as_str()
        .unwrap_or("Model directory request failed");
    if value["code"] == "catalog_unavailable" {
        eprintln!("{message}");
        return Ok(json!({}));
    }
    Err(format!("HTTP {status}: {message}").into())
}

/// Choose a model through a saved account without changing that account or key.
pub(crate) fn select_account_model(
    client: &Client,
    base: &reqwest::Url,
    connection: ModelConnection,
    selected: Option<&str>,
) -> Result<ModelConfig> {
    let selected = selected.map(str::trim);
    match selected {
        Some("") => return Err("A nonempty model ID is required.".into()),
        Some(id) if id == connection.model.model => return Ok(connection.model),
        None if !connection.model.model.is_empty() => return Ok(connection.model),
        _ => (),
    }
    let directory = if selected.is_some() {
        json!({})
    } else {
        read_directory(
            client
                .get(endpoint(
                    base,
                    &["v1", "models", &connection.connection_id, "catalog"],
                )?)
                .send()?,
        )?
    };
    let choices = catalog::choices(&directory);
    let id = match selected {
        Some(id) => id.to_owned(),
        None if io::stdin().is_terminal() => {
            for (index, (id, label)) in choices.iter().enumerate() {
                eprintln!(
                    "{}. {}{}",
                    index + 1,
                    id,
                    label
                        .as_ref()
                        .map(|s| format!(" · {s}"))
                        .unwrap_or_default()
                );
            }
            let answer = input::line("Model (number or ID): ")?;
            answer
                .parse::<usize>()
                .ok()
                .and_then(|n| n.checked_sub(1))
                .and_then(|n| choices.get(n))
                .map(|item| item.0.clone())
                .unwrap_or(answer)
        }
        None => {
            if choices.is_empty() {
                return Err(
                    "Account has no default model. Select --model ID supported by this service."
                        .into(),
                );
            }
            return Err(format!(
                "Account has no default model. Select --model ID. Available models: {}",
                choices
                    .iter()
                    .map(|item| item.0.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
            .into());
        }
    };
    if id.trim().is_empty() {
        return Err("A nonempty model ID is required.".into());
    }
    let route = connection.model;
    let mut model = ModelConfig {
        provider: route.provider,
        base_url: route.base_url,
        credential_ref: route.credential_ref,
        api_key_env: route.api_key_env,
        provider_options: route.provider_options,
        request_timeout_ms: route.request_timeout_ms,
        model: id,
        ..Default::default()
    };
    enrich_model(client, base, &mut model, &directory)?;
    Ok(model)
}
