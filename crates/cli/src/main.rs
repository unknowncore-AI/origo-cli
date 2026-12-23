use aros_protocol::*;
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use reqwest::blocking::{Client, Response};
use serde_json::{json, Value};
use std::{
    error::Error,
    fs::File,
    io::{self, BufRead, BufReader, Write},
    path::PathBuf,
};
use uuid::Uuid;
mod capabilities;
mod execution_args;
mod execution_environments;
mod executions;
mod files;
mod models;
mod notifications;
mod research;
mod service;
use models::ModelsCommand;
mod terminals;
mod universe;

const PRODUCT: &str = "Qiushi Engine CLI";

// Keep copyable commands usable for installations that still have only the original launcher.
fn command_name() -> &'static str {
    let executable = std::env::args_os().next();
    match executable.as_deref().and_then(|s| std::path::Path::new(s).file_name()) {
        Some(name) if name == "origo" => "origo",
        _ => "qiushi",
    }
}

#[derive(Parser)]
#[command(
    name = "qiushi",
    bin_name = command_name(),
    display_name = PRODUCT,
    about = format!(r#"Start a study
  {cmd}                          Enter a research objective
  {cmd} "goal"                   Start with a quoted objective
  {cmd} --goal-file goal.md      Use a complete research brief
  {cmd} run - --jsonl < goal.md  Stream events to a script
  {cmd} demo                     Explore a double-slit experiment without an API key

Return to work
  {cmd} status                   See progress and results
  {cmd} sessions                 List recent studies
  {cmd} resume                   Open the latest study
  {cmd} resume --pick            Search and open a study

  {cmd} update                   Update the local installation
  {cmd} --help                   Show all commands and options"#, cmd = command_name()),
    long_about = env!("CARGO_PKG_DESCRIPTION"),
    override_usage = format!("{cmd} [OPTIONS] [GOAL]\n       {cmd} [OPTIONS] <COMMAND>", cmd = command_name()),
    version
)]
struct Args {
    /// Connect to an existing service instead of starting one locally.
    #[arg(long, env = "ORIGO_HOST", global = true)]
    host: Option<String>,
    /// Directory for local research data and settings.
    #[arg(long, env = "ORIGO_DATA_DIR", global = true)]
    data_dir: Option<PathBuf>,
    /// Read the service token from a file or set ORIGO_TOKEN.
    #[arg(long, env = "ORIGO_TOKEN_FILE", global = true)]
    token_file: Option<PathBuf>,
    #[command(flatten, next_help_heading = "Start research")]
    start: research::Start,
    #[command(flatten, next_help_heading = "Shared projects")]
    route: research::RouteArgs,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Show progress for the latest session or a specific session.
    Status {
        session_id: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Explore a computed double-slit pattern with scripted replies in a temporary session.
    Demo,
    /// Update the local installation.
    Update,
    /// Start research on a goal and join the conversation.
    Run(research::Start),
    /// Start, inspect or stop the local research service.
    Service {
        #[command(subcommand)]
        command: service::ServiceCommand,
    },
    /// Start, follow and manage research sessions.
    #[command(visible_alias = "sessions")]
    Session {
        #[command(flatten)]
        list: research::ListArgs,
        #[command(subcommand)]
        command: Option<research::SessionCommand>,
    },
    /// Talk to a participant in a session.
    Chat(research::ChatArgs),
    /// List, read and transfer workspace files.
    Files {
        #[command(subcommand)]
        command: files::FilesCommand,
    },
    /// Connect model providers and set research defaults.
    Models {
        #[command(subcommand)]
        command: ModelsCommand,
    },
    /// Organize research goals and sessions.
    #[command(alias = "projects")]
    Project(research::ProjectArgs),
    /// Coordinate sessions working on a shared goal.
    #[command(alias = "groups")]
    Group(research::GroupArgs),
    /// Collect sources and search their text.
    Knowledge(research::KnowledgeArgs),
    /// Manage long-term session memory.
    Memory(research::MemoryArgs),
    /// Run and inspect memory synthesis from sources.
    Dreaming(research::DreamingArgs),
    /// Schedule one-time or recurring research.
    #[command(alias = "schedule")]
    Schedules {
        #[command(subcommand)]
        command: capabilities::ScheduleCommand,
    },
    /// Read notifications and manage delivery channels.
    Notifications {
        #[command(subcommand)]
        command: notifications::NotificationCommand,
    },
    /// Show the connected service's workspace and tools.
    Capabilities,
    /// Connect MCP servers and use their tools.
    Mcp {
        #[command(subcommand)]
        command: capabilities::McpCommand,
    },
    /// Attach to external agent conversations.
    #[command(alias = "agent-loop")]
    AgentLoops {
        #[command(subcommand)]
        command: capabilities::LoopCommand,
    },
    /// Transfer research objects between Universe stores.
    Universe {
        #[command(subcommand)]
        command: universe::UniverseCommand,
    },
    /// Launch and track processes in the workspace.
    Exec {
        #[command(subcommand)]
        command: executions::ExecutionCommand,
    },
    /// Queue a workspace command and return its execution ID.
    Shell(execution_args::BatchArgs),
    /// Open and manage interactive terminals.
    Terminal {
        #[command(subcommand)]
        command: terminals::TerminalCommand,
    },
    /// Start a run from a RunSpec JSON file.
    Submit {
        spec: PathBuf,
        #[arg(long)]
        command_id: Option<String>,
    },
    /// List recent runs.
    Runs {
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// Show a run by ID.
    Show { run_id: String },
    /// Read run events as JSON lines.
    Events {
        run_id: String,
        #[arg(long, default_value_t = 0)]
        after: u64,
        #[arg(long)]
        follow: bool,
    },
    /// Send a message to an active run.
    Input {
        run_id: String,
        text: String,
        #[arg(long)]
        command_id: Option<String>,
        #[arg(long)]
        revision: Option<u64>,
    },
    /// Pause a run.
    Pause {
        run_id: String,
        #[arg(long)]
        command_id: Option<String>,
        #[arg(long)]
        revision: Option<u64>,
    },
    /// Reopen a session. A positional run ID resumes a paused execution.
    Resume {
        run_id: Option<String>,
        /// Search active sessions and open one in this terminal.
        #[arg(long, conflicts_with_all = ["run_id", "session", "shared_session"])]
        pick: bool,
        #[arg(long, conflicts_with = "run_id")]
        session: Option<String>,
        #[arg(long, requires = "run_id")]
        command_id: Option<String>,
        #[arg(long, requires = "run_id")]
        revision: Option<u64>,
    },
    /// Cancel a run.
    Cancel {
        run_id: String,
        #[arg(long)]
        command_id: Option<String>,
        #[arg(long)]
        revision: Option<u64>,
    },
    /// Show a run's token usage and estimated cost.
    Usage { run_id: String },
    /// Show estimated cost by attempt.
    Costs {
        run_id: String,
        #[arg(long, default_value_t = 0)]
        offset: u64,
        #[arg(long, default_value_t = 100)]
        limit: u64,
    },
    /// View pending tool calls and provide results.
    Tools {
        #[command(subcommand)]
        command: ToolCommand,
    },
    /// Change the model for a waiting or paused run.
    Model { run_id: String, request: PathBuf },
    /// Set the target input size for a run.
    ContextPolicy {
        run_id: String,
        #[arg(long, conflicts_with = "clear", required_unless_present = "clear", value_parser = clap::value_parser!(u64).range(1..))]
        target_input_tokens: Option<u64>,
        #[arg(long)]
        clear: bool,
        #[arg(long)]
        revision: Option<u64>,
        #[arg(long)]
        command_id: Option<String>,
    },
}

#[derive(Subcommand)]
enum ToolCommand {
    /// List original tool calls whose execution outcome is genuinely unknown.
    #[command(alias = "uncertain")]
    Reconciliations {
        run_id: String,
        #[arg(long, default_value_t = 0)]
        after: u64,
        #[arg(long, default_value_t = 64, value_parser = clap::value_parser!(u16).range(1..=256))]
        limit: u16,
    },
    /// Record a ToolResultRequest for an unknown outcome without executing it again.
    Reconcile {
        run_id: String,
        request: PathBuf,
    },
    Pending {
        run_id: String,
    },
    /// Submit a ToolResultRequest JSON file; retries retain its command identity.
    Complete {
        run_id: String,
        request: PathBuf,
    },
}

fn main() {
    if let Err(error) = run() {
        if error
            .downcast_ref::<io::Error>()
            .is_some_and(|e| e.kind() == io::ErrorKind::BrokenPipe)
        {
            return;
        }
        eprintln!("{error}");
        std::process::exit(1);
    }
}

fn demo() -> Result<(), Box<dyn Error>> {
    let client = std::env::current_exe()?;
    let python = client.ancestors().nth(2)
        .map(|root| root.join("venv/bin/python"))
        .filter(|file| file.is_file())
        .unwrap_or_else(|| PathBuf::from("python3"));
    let dir = tempfile::tempdir()?;
    let script = dir.path().join("diffraction.py");
    std::fs::write(&script, include_bytes!("../../../examples/diffraction.py"))?;
    std::fs::write(
        dir.path().join("scripted.py"),
        include_bytes!("../../../examples/scripted.py"),
    )?;
    let status = std::process::Command::new(python)
        .arg(script)
        .env("QIUSHI_EXAMPLE_CLIENT", client)
        .status()?;
    if !status.success() {
        return Err("The local example could not finish.".into());
    }
    Ok(())
}

fn update() -> Result<(), Box<dyn Error>> {
    let executable = std::env::current_exe()?;
    let installer = executable.ancestors().nth(2).map(|root| root.join("install.sh"))
        .filter(|path| path.is_file())
        .ok_or("Run the update command from an installed copy. To rebuild from source, run ./install.sh --from-source.")?;
    let status = std::process::Command::new("bash")
        .arg(installer)
        .arg("--update")
        .status()?;
    if !status.success() {
        std::process::exit(status.code().unwrap_or(1));
    }
    Ok(())
}

fn run() -> Result<(), Box<dyn Error>> {
    service::prepare_cli_stdio()?;
    let mut cli = Args::command();
    if std::env::args_os().skip(1).eq(["-h"]) {
        cli = cli.help_template("{name}\n\n{about}{after-help}");
    }
    let matches = cli.get_matches_mut();
    // A goal and a subcommand are separate entry points. Global connection options apply to both.
    if matches.subcommand().is_some() && cli.get_arguments().any(|arg| {
        !arg.is_global_set() && matches.value_source(arg.get_id().as_str()) == Some(clap::parser::ValueSource::CommandLine)
    }) {
        return Err("Put command options after the command name.".into());
    }
    let args = Args::from_arg_matches(&matches)?;
    let command = match args.command {
        Some(Command::Service { command }) => return service::run(args.data_dir, command),
        Some(Command::Update) => return update(),
        Some(Command::Demo) => return demo(),
        Some(command) => command,
        None => Command::Run(args.start),
    };
    let route = args.route.resolve()?;
    if route.is_some()
        && !matches!(
            &command,
            Command::Run(_)
                | Command::Session { .. }
                | Command::Status { .. }
                | Command::Resume { run_id: None, .. }
                | Command::Project(_)
                | Command::Group(_)
                | Command::Memory(_)
                | Command::Chat(_)
                | Command::Files { .. }
                | Command::Show { .. }
                | Command::Usage { .. }
                | Command::Costs { .. }
                | Command::Events { .. }
                | Command::Tools { .. }
                | Command::ContextPolicy { .. }
        )
        && !matches!(&command, Command::Knowledge(args) if args.supports_shared())
    {
        return Err("This command has no shared-project operation; omit the shared project flags to use your own workspace".into());
    }
    let mut headers = reqwest::header::HeaderMap::new();
    let token = match args.token_file {
        Some(path) => Some(std::fs::read_to_string(path)?.trim().to_owned()),
        None => std::env::var("ORIGO_TOKEN").ok(),
    };
    if let Some(token) = token {
        let mut value = reqwest::header::HeaderValue::from_str(&format!("Bearer {token}"))?;
        value.set_sensitive(true);
        headers.insert(reqwest::header::AUTHORIZATION, value);
    }
    let host = match args.host {
        Some(address) => address,
        None => service::local_host(args.data_dir.as_deref())?,
    };
    let mut base = reqwest::Url::parse(&host)?;
    if !matches!(base.scheme(), "http" | "https") {
        return Err("host URL must use HTTP or HTTPS".into());
    }
    base.set_path(&format!("{}/", base.path().trim_end_matches('/')));
    let mut builder = Client::builder()
        .default_headers(headers.clone())
        .connect_timeout(std::time::Duration::from_secs(10));
    let loopback = base.host_str().is_some_and(|name| {
        name.eq_ignore_ascii_case("localhost")
            || name
                .trim_matches(['[', ']'])
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
    });
    if loopback {
        builder = builder.no_proxy();
    }
    let client = builder.build()?;

    let endpoint =
        |suffix: &str| -> Result<reqwest::Url, Box<dyn Error>> { Ok(base.join(suffix)?) };
    let run_path = |id: &str, operation: &str| -> Result<reqwest::Url, Box<dyn Error>> {
        if let Some(route) = &route {
            return if operation.is_empty() {
                route.endpoint(&base, &["runs", id])
            } else {
                route.endpoint(&base, &["runs", id, operation])
            };
        }
        let mut url = endpoint("v1/runs/")?;
        url.path_segments_mut()
            .map_err(|_| "invalid host URL")?
            .pop_if_empty()
            .push(id);
        if !operation.is_empty() {
            url.path_segments_mut()
                .map_err(|_| "invalid host URL")?
                .push(operation);
        }
        Ok(url)
    };
    let response = match command {
        Command::Service { .. } | Command::Update | Command::Demo => unreachable!(),
        Command::Run(start) => {
            return research::launch(&client, &base, route.as_ref(), start, args.data_dir.as_deref())
        }
        Command::Notifications { command } => return notifications::run(&client, &base, command),
        Command::Universe { command } => return universe::run(&client, &base, command),
        Command::Mcp { command } => capabilities::mcp(&client, &base, command)?,
        Command::Schedules { command } => capabilities::schedule(&client, &base, command)?,
        Command::AgentLoops { command } => capabilities::agent_loop(&client, &base, command)?,
        Command::Status { session_id, json } => {
            return research::status(&client, &base, route.as_ref(), session_id, json)
        }
        Command::Session { command, list } => {
            return research::run_scoped(
                &client,
                &base,
                command.unwrap_or(research::SessionCommand::List(list)),
                route.as_ref(),
            )
        }
        Command::Project(args) => {
            return research::projects_scoped(&client, &base, args, route.as_ref())
        }
        Command::Group(args) => {
            return research::groups_scoped(&client, &base, args, route.as_ref())
        }
        Command::Knowledge(args) => {
            return research::knowledge(&client, &base, args, route.as_ref())
        }
        Command::Memory(args) => {
            return research::memory_scoped(&client, &base, args, route.as_ref())
        }
        Command::Dreaming(args) => return research::dreaming(&client, &base, args),
        Command::Chat(chat) => {
            return research::chat_scoped(
                &client,
                &base,
                chat,
                route.as_ref(),
                &service::client_state_dir(args.data_dir.as_deref())?,
            )
        }
        Command::Files { command } => {
            return files::run_scoped(&client, &base, command, route.as_ref())
        }
        Command::Exec { command } => return executions::run(&client, &base, command),
        Command::Shell(args) => return executions::launch(&client, &base, args),
        Command::Terminal { command } => return terminals::run(&client, &base, command, &headers),
        Command::Tools {
            command:
                ToolCommand::Reconciliations {
                    run_id,
                    after,
                    limit,
                },
        } => client
            .get(run_path(&run_id, "tool-reconciliations")?)
            .query(&[("after", after.to_string()), ("limit", limit.to_string())])
            .send()?,
        Command::Tools {
            command: ToolCommand::Reconcile { run_id, request },
        } => {
            let request: ToolResultRequest = serde_json::from_reader(File::open(request)?)?;
            client
                .post(run_path(&run_id, "tool-reconciliations")?)
                .json(&request)
                .send()?
        }
        Command::Tools {
            command: ToolCommand::Pending { run_id },
        } => client.get(run_path(&run_id, "tools")?).send()?,
        Command::Tools {
            command: ToolCommand::Complete { run_id, request },
        } => {
            let request: ToolResultRequest = serde_json::from_reader(File::open(request)?)?;
            client
                .post(run_path(&run_id, "tool-results")?)
                .json(&request)
                .send()?
        }
        Command::Model { run_id, request } => {
            let request: ModelUpdateRequest = serde_json::from_reader(File::open(request)?)?;
            client
                .post(run_path(&run_id, "model")?)
                .json(&request)
                .send()?
        }
        Command::ContextPolicy {
            run_id,
            target_input_tokens,
            clear: _,
            revision,
            command_id,
        } => {
            let command_id = id(command_id);
            let request = ContextPolicyUpdateRequest {
                command_id: command_id.clone(),
                context_policy: target_input_tokens.map(|target_input_tokens| RunContextPolicy {
                    target_input_tokens,
                }),
                expected_revision: revision,
            };
            client.post(run_path(&run_id, "context-policy")?).json(&request).send()
                .map_err(|error| format!("{error}\nCommand identity: {command_id}; retain it when retrying the same policy."))?
        }
        Command::Models { command } => return models::run(&client, &base, command),
        Command::Capabilities => client.get(endpoint("v1/capabilities")?).send()?,
        Command::Submit { spec, command_id } => {
            let spec: RunSpec = serde_json::from_reader(File::open(spec)?)?;
            client
                .post(endpoint("v1/runs")?)
                .json(&CreateRunRequest {
                    command_id: id(command_id),
                    initial_job_deliveries: Vec::new(),
                    spec,
                    initial_context_refresh: None,
                })
                .send()?
        }
        Command::Runs { limit } => client
            .get(endpoint("v1/runs")?)
            .query(&[("limit", limit)])
            .send()?,
        Command::Show { run_id } => client.get(run_path(&run_id, "")?).send()?,
        Command::Usage { run_id } => client.get(run_path(&run_id, "usage")?).send()?,
        Command::Costs {
            run_id,
            offset,
            limit,
        } => client
            .get(run_path(&run_id, "costs")?)
            .query(&[("offset", offset), ("limit", limit)])
            .send()?,
        Command::Input {
            run_id,
            text,
            command_id,
            revision,
        } => {
            let command_id = id(command_id);
            let message = Message {
                message_id: format!("message-{command_id}"),
                role: MessageRole::User,
                content: vec![ContentBlock::Text { text }],
                ..Default::default()
            };
            client
                .post(run_path(&run_id, "input")?)
                .json(&InputRequest {
                    command_id,
                    message,
                    expected_revision: revision,
                })
                .send()?
        }
        Command::Pause {
            run_id,
            command_id,
            revision,
        } => control(&client, run_path(&run_id, "pause")?, command_id, revision)?,
        Command::Resume {
            run_id: None,
            pick,
            session,
            ..
        } => {
            return research::resume(
                &client,
                &base,
                route.as_ref(),
                session,
                pick,
                args.data_dir.as_deref(),
            )
        }
        Command::Resume {
            run_id: Some(run_id),
            command_id,
            revision,
            ..
        } => control(&client, run_path(&run_id, "resume")?, command_id, revision)?,
        Command::Cancel {
            run_id,
            command_id,
            revision,
        } => control(&client, run_path(&run_id, "cancel")?, command_id, revision)?,
        Command::Events {
            run_id,
            after,
            follow,
        } => {
            let response = checked(
                client
                    .get(run_path(&run_id, "events")?)
                    .query(&[("after", after.to_string()), ("follow", follow.to_string())])
                    .send()?,
            )?;
            let mut output = io::stdout().lock();
            let mut data = Vec::new();
            for line in BufReader::new(response).lines() {
                let line = line?;
                if let Some(value) = line.strip_prefix("data:") {
                    data.push(value.strip_prefix(' ').unwrap_or(value).to_owned());
                }
                if line.is_empty() && !data.is_empty() {
                    let value: Value = serde_json::from_str(&data.join("\n"))?;
                    writeln!(output, "{value}")?;
                    output.flush()?;
                    data.clear();
                }
            }
            return Ok(());
        }
    };
    print_response(response)
}

pub(crate) fn print_response(response: Response) -> Result<(), Box<dyn Error>> {
    let value: Value = checked(response)?.json()?;
    let mut output = io::stdout().lock();
    writeln!(output, "{}", serde_json::to_string_pretty(&value)?)?;
    Ok(())
}

pub(crate) fn endpoint(
    base: &reqwest::Url,
    components: &[&str],
) -> Result<reqwest::Url, Box<dyn Error>> {
    let mut url = base.clone();
    {
        let mut path = url.path_segments_mut().map_err(|_| "invalid host URL")?;
        path.pop_if_empty();
        for component in components {
            path.push(component);
        }
    }
    Ok(url)
}

fn id(value: Option<String>) -> String {
    value.unwrap_or_else(|| Uuid::new_v4().to_string())
}

fn control(
    client: &Client,
    url: reqwest::Url,
    command_id: Option<String>,
    revision: Option<u64>,
) -> Result<Response, reqwest::Error> {
    client
        .post(url)
        .json(&ControlRequest {
            command_id: id(command_id),
            expected_revision: revision,
        })
        .send()
}

#[derive(Debug)]
struct ApiFailure {
    status: reqwest::StatusCode,
    code: Option<String>,
    text: String,
}

impl std::fmt::Display for ApiFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

impl Error for ApiFailure {}

pub(crate) fn checked(response: Response) -> Result<Response, Box<dyn Error>> {
    if response.status().is_success() {
        return Ok(response);
    }
    let status = response.status();
    if response.headers().get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|mime| mime.split(';').next().unwrap_or("").trim().eq_ignore_ascii_case("text/html"))
    {
        return Err(ApiFailure {
            status,
            code: None,
            text: format!("HTTP {status} at {}", response.url().path()),
        }
        .into());
    }
    let body = response.text()?;
    let value: Value = serde_json::from_str(&body).unwrap_or_else(|_| json!({"message": body}));
    let message = value["message"].as_str().unwrap_or("request failed");
    Err(ApiFailure {
        status,
        code: value["code"].as_str().map(str::to_owned),
        text: format!("HTTP {status}: {message}"),
    }
    .into())
}
