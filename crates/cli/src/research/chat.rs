mod projection;
mod streams;
use streams::Streams;
mod actions;
use actions::{Action, Actions, Completion};
mod console;
mod outbox;
mod views;
use super::{display, field, number, reply, ChatArgs, Cursor, ResearchApi, Result, Value};
use console::{Console, Input};
use outbox::Outbox;
use serde_json::json;
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    thread,
    time::Duration,
};
use uuid::Uuid;

const HELP: &str = "Study      /study  /goal  /status  /budget  /steps [count]  /decisions
Files      /files [directory]  /results [directory]
Chat       /history [before]  /answer <id> <text>  /to <recipient>
Research   /start [steps]  /pause  /resume  /cancel  /retry-step
Delivery   /retry (reply)  /pending  /retry-send [id]  /discard-send <id>
Recipients Agent1, Agent2, Agent3, Agent4, SessionSpirit or all

Panel      Tab focus   F2 study   F3 files   F4 results   Esc return\nReading    PgUp / PgDn scroll   End follow   Ctrl+B sidebar\nType / for commands. Use ↑↓ to select, Tab to complete or Esc to close.\nEnter sends. Alt+Enter adds a line.
Use // to send a leading slash. /exit or Ctrl+C detaches.";

pub(super) use console::Home;

enum Observation {
    Workspace(Value),
    Status(String),
    Text(Vec<String>),
    Error(String),
    Delta {
        id: String,
        actor: String,
        text: String,
    },
    StreamEnd(String),
}
struct Poller {
    stop: Arc<AtomicBool>,
    thread: thread::JoinHandle<()>,
}
impl Drop for Poller {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.thread.thread().unpark();
    }
}

#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
struct Pending {
    path: Vec<String>,
    body: Value,
    reply: Option<String>,
}
impl Pending {
    fn new(path: &[&str], mut body: Value) -> Self {
        body["command_id"] = json!(Uuid::new_v4().to_string());
        Self {
            path: path.iter().map(|value| (*value).to_owned()).collect(),
            body,
            reply: None,
        }
    }
    fn retry_reply(api: &ResearchApi, session: &str) -> Result<Self> {
        let (run, revision) = api.reply_to_retry(session)?;
        let mut command = Self::new(&[], json!({"expected_revision":revision}));
        command.reply = Some(run);
        Ok(command)
    }
    fn send(&self, api: &ResearchApi) -> Result<Value> {
        if let Some(run) = &self.reply {
            return api.reply_request(run, &["resume"], Some(&self.body));
        }
        api.request(
            &self.path.iter().map(String::as_str).collect::<Vec<_>>(),
            &[],
            Some(&self.body),
        )
    }
}

pub(super) fn run(api: ResearchApi, args: ChatArgs, state: &std::path::Path) -> Result<()> {
    let snapshot = api.workspace(&args.session)?;
    let outbox = Outbox::open(&api, &snapshot, state)?;
    let status = api.conversation_status(&snapshot);
    let cursor = Cursor {
        events: number(&snapshot, "last_event_seq")?,
        messages: super::last_message_seq(&snapshot),
        status: status.clone(),
        decisions: display::decisions(&snapshot),
        ..Default::default()
    };
    let (updates, receiver) = mpsc::sync_channel(16);
    let stop = Arc::new(AtomicBool::new(false));
    let signal = stop.clone();
    let poll_api = api.clone();
    let session_id = args.session.clone();
    let status_line = views::status_line(&snapshot, &status);
    let mut last_status = status_line.clone();
    let mut console = Console::open()?;
    let prefix = api
        .shared
        .as_ref()
        .map(|route| route.command_prefix())
        .unwrap_or_else(|| "origo".into());
    let resume = format!(
        "{prefix} resume --session {}",
        display::plain(&args.session)
    );
    let full = !args.inline && console.workspace(&api, &snapshot, &resume)?;
    console.status(status_line);
    if !full {
        console.opening(&display::opening(&snapshot, &status))?;
        console.write(&format!(
            "Type / for commands  ·  /exit to detach\nReturn with {resume}"
        ))?;
    } else {
        if let Some((_, details)) = status.split_once('\n') {
            console.write(details)?;
        }
        if snapshot["archived"] == true {
            console.write("Archived")?;
        }
        if !snapshot["deleted_at"].is_null() {
            console.write("In research trash")?;
        }
    }
    let initial = snapshot;
    let poller = Poller {
        stop,
        thread: thread::spawn(move || {
            let mut cursor = cursor;
            let mut streams = Streams::new(poll_api.clone(), signal.clone(), updates.clone());
            streams.observe(&initial);
            let mut last_error = String::new();
            while !signal.load(Ordering::Acquire) {
                let mut next = cursor.clone();
                match poll_api.poll_update(&session_id, &mut next, false) {
                    Ok(update) => {
                        let questions = update.snapshot.as_ref().filter(|_| {
                            full && !next.decisions.is_empty() && next.decisions != cursor.decisions
                        });
                        let mut lines: Vec<String> = update
                            .messages
                            .iter()
                            .filter(|m| !questions.is_some_and(|s| display::covered_request(s, m)))
                            .filter_map(|message| streams.message(message))
                            .collect();
                        for line in update.lines {
                            if full && line == next.status {
                                if let Some((_, detail)) = line.split_once('\n') {
                                    lines.push(detail.to_owned());
                                }
                            } else if let Some(session) =
                                questions.filter(|_| line == next.decisions)
                            {
                                lines.push(display::panel_questions(session));
                            } else {
                                lines.push(line);
                            }
                        }
                        let mut refresh = !last_error.is_empty();
                        if let Some(snapshot) = &update.snapshot {
                            streams.observe(snapshot);
                            let status = views::status_line(snapshot, &next.status);
                            refresh |= last_status != status;
                            last_status = status;
                        }
                        if full {
                            if let Some(snapshot) = update.snapshot {
                                if updates.send(Observation::Workspace(snapshot)).is_err() {
                                    break;
                                }
                            }
                        }
                        if refresh
                            && updates
                                .send(Observation::Status(last_status.clone()))
                                .is_err()
                        {
                            break;
                        }
                        if !last_error.is_empty() {
                            lines.insert(0, "Conversation updates resumed.".into());
                            last_error.clear();
                        }
                        if !lines.is_empty() && updates.send(Observation::Text(lines)).is_err() {
                            break;
                        }
                        cursor = next;
                    }
                    Err(error) => {
                        let message = error.to_string();
                        if message != last_error {
                            if updates
                                .send(Observation::Status("Reconnecting…".into()))
                                .is_err()
                            {
                                break;
                            }
                            if updates
                                .send(Observation::Error(reply::observation_error(error.as_ref())))
                                .is_err()
                            {
                                break;
                            }
                            last_error = message;
                        }
                    }
                }
                if !cursor.more_events && !cursor.more_messages {
                    thread::park_timeout(Duration::from_millis(args.poll_ms));
                }
            }
        }),
    };
    let mut recipient = args.to;
    let mut actions = Actions::start(api.clone(), args.session.clone(), outbox.clone());
    let mut pending = outbox.pending()?;
    if !pending.is_empty() {
        console.write(&format!("{} unconfirmed commands retained on this device. /pending lists them; /retry-send repeats the original command identity.", pending.len()))?;
    }
    let mut closing = false;
    loop {
        for update in receiver.try_iter().take(64) {
            match update {
                Observation::Workspace(snapshot) => console.update(&snapshot),
                Observation::Status(text) => console.status(text),
                Observation::Text(lines) => {
                    for text in lines {
                        console.write(&text)?;
                    }
                }
                Observation::Error(error) => console.write(&error)?,
                Observation::Delta { id, actor, text } => console.stream(&id, &actor, &text)?,
                Observation::StreamEnd(id) => console.finish_stream(&id)?,
            }
        }
        for completed in actions.receiver.try_iter().collect::<Vec<_>>() {
            actions.outstanding -= 1;
            match completed {
                Completion::Text(text) => console.inspect(&text)?,
                Completion::Sent(request, value) => {
                    pending.retain(|old| old.body["command_id"] != request.body["command_id"]);
                    if request.reply.is_some() {
                        console.write("Continuing the current reply.")?;
                    } else if request.path.first().is_some_and(|part| part == "decisions") {
                        console.write(&format!("Answer recorded for {}.", field(&value, "id")))?;
                    } else if request.path.last().is_some_and(|part| part != "messages") {
                        console.write(&display::status(&value))?;
                    }
                    poller.thread.thread().unpark();
                }
                Completion::Failed(request, error) => {
                    if request.reply.is_some() && error.starts_with("HTTP 409") {
                        pending.retain(|old| old.body["command_id"] != request.body["command_id"]);
                        console.write(&format!("{error}\nThe reply state changed. /retry reads the current state again."))?;
                    } else {
                        console.write(&format!(
                            "{error}\nDelivery is unconfirmed; /retry-send {} retains this input.",
                            field(&request.body, "command_id")
                        ))?;
                        if !pending
                            .iter()
                            .any(|old| old.body["command_id"] == request.body["command_id"])
                        {
                            pending.push(request);
                        }
                    }
                }
            }
        }
        if closing {
            if actions.outstanding == 0 {
                break;
            }
            thread::sleep(Duration::from_millis(30));
            continue;
        }
        let label = recipient
            .as_deref()
            .map(|name| format!("You → {name}"))
            .unwrap_or_else(|| "You".into());
        let prompt = if actions.outstanding > 0 {
            format!(" {label} (sending) › ")
        } else {
            format!(" {label} › ")
        };
        let line = match console.read(&prompt)? {
            Input::Waiting => continue,
            Input::Exit => {
                closing = true;
                continue;
            }
            Input::Line(line) if line.trim().is_empty() => continue,
            Input::Line(line) => line,
        };
        let line = if line.starts_with('/') && !line.starts_with("//") {
            line.trim_end()
        } else {
            line.as_str()
        };
        if line == "/exit" || line == "/quit" {
            closing = true;
            if actions.outstanding > 0 {
                console.write("Finishing submitted commands before disconnecting…")?;
            }
            continue;
        }
        if line == "/help" {
            console.inspect(HELP)?;
            continue;
        }
        if let Some(to) = line.strip_prefix("/to ") {
            match to.trim() {
                "all" => recipient = None,
                "Agent1" | "Agent2" | "Agent3" | "Agent4" | "SessionSpirit" => {
                    recipient = Some(to.trim().into())
                }
                _ => {
                    console.write("Choose Agent1, Agent2, Agent3, Agent4, SessionSpirit or all.")?
                }
            }
            continue;
        }
        if console.panel(line) {
            continue;
        }
        match views::View::parse(line) {
            Ok(Some(view)) => {
                actions.submit(Action::Inspect(view))?;
                continue;
            }
            Err(error) => {
                console.write(&error.to_string())?;
                continue;
            }
            Ok(None) => (),
        }
        if line == "/pending" {
            pending = outbox.pending()?;
            let records = pending
                .iter()
                .map(|request| {
                    format!(
                        "{}  {}",
                        field(&request.body, "command_id"),
                        field(&request.body, "text")
                    )
                })
                .collect::<Vec<_>>();
            console.write(&if records.is_empty() {
                "No unconfirmed commands.".into()
            } else {
                records.join("\n")
            })?;
            continue;
        }
        if let Some(id) = line.strip_prefix("/discard-send ") {
            pending = outbox.pending()?;
            if let Some(request) = pending
                .iter()
                .find(|request| field(&request.body, "command_id") == id.trim())
            {
                outbox.acknowledge(request)?;
                pending.retain(|request| field(&request.body, "command_id") != id.trim());
                console.write("Removed the local unconfirmed copy. Any command already accepted by the server remains in effect.")?;
            } else {
                console.write("No matching retained command. /pending lists local copies.")?;
            }
            continue;
        }
        if matches!(line, "/retry" | "/retry-reply") {
            pending = outbox.pending()?;
            actions.submit(Action::Retry(
                pending
                    .iter()
                    .rev()
                    .find(|request| request.reply.is_some())
                    .cloned(),
            ))?;
            continue;
        }
        let request = if line == "/retry-send" || line.starts_with("/retry-send ") {
            pending = outbox.pending()?;
            let id = line.strip_prefix("/retry-send").unwrap_or_default().trim();
            match pending
                .iter()
                .rev()
                .find(|request| id.is_empty() || field(&request.body, "command_id") == id)
            {
                Some(request) => request.clone(),
                None => {
                    console.write(
                        "No matching unconfirmed command. /pending shows retained inputs.",
                    )?;
                    continue;
                }
            }
        } else {
            match command(&args.session, line, recipient.as_deref()) {
                Ok(request) => request,
                Err(error) => {
                    console.write(&error.to_string())?;
                    continue;
                }
            }
        };
        actions.submit(Action::Send(request))?;
    }
    console.detach()?;
    let retained = outbox.pending()?;
    if !retained.is_empty() {
        console.write(&format!("{} unconfirmed commands saved locally. Reopen this conversation and use /pending or /retry-send.", retained.len()))?;
    }
    drop(poller);
    if !full {
        console.write("Detached. Research remains in its current state.")?;
    }
    Ok(())
}

fn command(session: &str, line: &str, recipient: Option<&str>) -> Result<Pending> {
    let (command, argument) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
    match command {
        "/pause" | "/resume" | "/cancel" | "/retry-step" if argument.trim().is_empty() => {
            let action = if command == "/retry-step" {
                "retry"
            } else {
                &command[1..]
            };
            Ok(Pending::new(
                &["sessions", session, "control"],
                json!({"action":action}),
            ))
        }
        "/start" => {
            let mut body = json!({});
            if !argument.trim().is_empty() {
                let steps = argument
                    .trim()
                    .parse::<u64>()
                    .ok()
                    .filter(|steps| *steps > 0)
                    .ok_or("Use /start or /start <positive Step count>.")?;
                body["max_steps"] = steps.into();
            }
            Ok(Pending::new(&["sessions", session, "loops"], body))
        }
        "/answer" => {
            let (id, answer) = argument
                .trim()
                .split_once(' ')
                .filter(|(_, answer)| !answer.trim().is_empty())
                .ok_or("Use /answer <decision-id> <answer>.")?;
            Ok(Pending::new(
                &["decisions", id, "resolve"],
                json!({"answer":answer}),
            ))
        }
        _ if line.starts_with('/') && !line.starts_with("//") => Err(
            "Unknown command. Use /help or type // to send a literal slash, e.g. //srv/data."
                .into(),
        ),
        _ => {
            let text = if line.starts_with("//") {
                &line[1..]
            } else {
                line
            };
            let mut body = json!({"text":text});
            if let Some(to) = recipient {
                body["recipient"] = to.into();
            }
            Ok(Pending::new(&["sessions", session, "messages"], body))
        }
    }
}
