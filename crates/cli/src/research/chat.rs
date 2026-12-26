mod form;
mod projection;
mod streams;
use streams::Streams;
mod actions;
use actions::{Action, Actions, Completion};
mod console;
pub(crate) use console::demo::demo;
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
Chat       /history [before]  /answer <number> <text>  /choose <number>  /to <recipient>
Research   /start [steps]  /pause  /resume  /cancel  /retry-step
Delivery   /retry (reply)  /pending  /retry-send [id]  /discard-send <id>
Recipients Agent1, Agent2, Agent3, Agent4, Spirit or all

Panel      Tab focus   F2 study   F3 files   F4 results   Esc return\nPlots      ↑↓ point   PgUp / PgDn jump   p data or plot\nReading    PgUp / PgDn scroll   End follow   Ctrl+B sidebar\nType / for commands. Use ↑↓ to select, Tab to complete or Esc to close.\nEnter sends. Alt+Enter adds a line.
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
    fn answer_id(&self) -> Option<&str> {
        match self.path.as_slice() {
            [area, id, action] if area == "decisions" && action == "resolve" => Some(id),
            _ => None,
        }
    }

    fn preview(&self, decisions: &Value) -> String {
        if let Some(run) = &self.reply {
            return match self.body["expected_revision"].as_u64() {
                Some(rev) => format!("/retry (reply {run}, revision {rev})"),
                None => format!("/retry (reply {run})"),
            };
        }
        if let Some(id) = self.answer_id() {
            let number = super::decision_by_id(decisions, id)
                .map(display::question_ref)
                .unwrap_or_else(|| id.to_owned());
            if let Some(answers) = self.body["answers"].as_array() {
                return format!("/choose {number}\n{}", form::summary(answers));
            }
            return format!("/answer {number} {}", field(&self.body, "answer"));
        }
        match self.path.last().map(String::as_str) {
            Some("control") => match field(&self.body, "action") {
                "retry" => "/retry-step".into(),
                action => format!("/{action}"),
            },
            Some("loops") => match self.body["max_steps"].as_u64() {
                Some(steps) => format!("/start {steps}"),
                None => "/start".into(),
            },
            Some("messages") => {
                let text = field(&self.body, "text");
                match self.body["recipient"].as_str() {
                    Some(to) => format!("You → {}: {text}", display::actor(to)),
                    None => format!("You: {text}"),
                }
            }
            _ => self.path.join("/"),
        }
    }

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

pub(super) fn run(api: ResearchApi, args: ChatArgs, data_dir: Option<&std::path::Path>) -> Result<()> {
    let data_dir = data_dir.map(std::path::absolute).transpose()?;
    let state = crate::service::client_state_dir(data_dir.as_deref())?;
    let mut snapshot = api.workspace(&args.session)?;
    let outbox = Outbox::open(&api, &snapshot, &state)?;
    let status = api.conversation_status(&snapshot);
    let mut cursor = Cursor {
        events: number(&snapshot, "last_event_seq")?,
        messages: super::last_message_seq(&snapshot),
        status: status.clone(),
        decisions: display::decision_states(&snapshot),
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
    let resume = api.resume_command(&args.session, data_dir.as_deref());
    let full = !args.inline && console.workspace(&api, &snapshot, &resume, args.result.as_deref())?;
    if args.result.is_some() && !full {
        return Err("Opening a result in the side panel requires an interactive terminal.".into());
    }
    console.status(status_line);
    cursor.panel = full;
    if !full {
        console.opening(&display::opening(&snapshot, &status, &api.command_prefix()))?;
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
    let mut decisions = Arc::new(snapshot["decisions"].take());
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
                        let mut lines: Vec<String> = update
                            .messages
                            .iter()
                            .filter_map(|message| streams.message(message, update.decisions()))
                            .collect();
                        for line in update.lines {
                            if full && line == next.status {
                                if let Some((_, detail)) = line.split_once('\n') {
                                    lines.push(detail.to_owned());
                                }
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
                        if full
                            || cursor.decisions != next.decisions
                            || update.messages.iter().any(|item| item["kind"] == "decision_request")
                        {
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
    let pending = outbox.pending()?.len();
    if pending > 0 {
        console.write(&format!("{pending} unconfirmed commands retained on this device. /pending lists them; /retry-send repeats the original command identity."))?;
    }
    let mut closing = false;
    loop {
        for update in receiver.try_iter().take(64) {
            match update {
                Observation::Workspace(mut snapshot) => {
                    console.update(&snapshot);
                    decisions = Arc::new(snapshot["decisions"].take());
                }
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
                    if request.reply.is_some() {
                        console.write("Continuing the current reply.")?;
                    } else if request.answer_id().is_some() {
                        console.write(&format!("Answer recorded for {}.", display::question_ref(&value)))?;
                    } else if request.path.last().is_some_and(|part| part != "messages") {
                        console.write(&display::status(&value))?;
                    }
                    poller.thread.thread().unpark();
                }
                Completion::Rejected(error) => {
                    console.write(&error)?;
                    poller.thread.thread().unpark();
                }
                Completion::Failed(request, error) => {
                    console.write(&format!(
                        "{error}\nDelivery is unconfirmed; /retry-send {} retains this input.",
                        field(&request.body, "command_id")
                    ))?;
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
            .map(|name| format!("You → {}", display::actor(name)))
            .unwrap_or_else(|| "You".into());
        let prompt = if console.form.is_some() {
            " Answer › ".to_owned()
        } else if actions.outstanding > 0 {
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
        if let Some(active) = &mut console.form {
            if line == "/cancel" {
                console.close_form();
                console.write("Answer discarded.")?;
                continue;
            }
            match active.input(&decisions, line) {
                Ok(Some(request)) => {
                    console.close_form();
                    actions.submit(Action::Send(request))?;
                }
                Ok(None) => {
                    let text = active.prompt();
                    console.write(&text)?;
                }
                Err(error) => console.write(&error.to_string())?,
            }
            continue;
        }
        if line == "/choose" || line.starts_with("/choose ") {
            let reference = line["/choose".len()..].trim();
            match form::Form::open(&decisions, reference) {
                Ok(form) => console.open_form(form)?,
                Err(error) => console.write(&error.to_string())?,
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
                "Spirit" => recipient = Some("SessionSpirit".into()),
                "Agent1" | "Agent2" | "Agent3" | "Agent4" | "SessionSpirit" => {
                    recipient = Some(to.trim().into())
                }
                _ => {
                    console.write("Choose Agent1, Agent2, Agent3, Agent4, Spirit or all.")?
                }
            }
            continue;
        }
        if console.panel(line) {
            continue;
        }
        match views::View::parse(line) {
            Ok(Some(view)) => {
                actions.submit(Action::Inspect(view, decisions.clone()))?;
                continue;
            }
            Err(error) => {
                console.write(&error.to_string())?;
                continue;
            }
            Ok(None) => (),
        }
        if line == "/pending" {
            let records = outbox.pending()?
                .iter()
                .map(|request| {
                    format!(
                        "{}  {}",
                        field(&request.body, "command_id"),
                        request.preview(&decisions)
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
            if let Some(request) = outbox.pending()?
                .iter()
                .find(|request| field(&request.body, "command_id") == id.trim())
            {
                outbox.acknowledge(request)?;
                console.write("Removed the local unconfirmed copy. Any command already accepted by the server remains in effect.")?;
            } else {
                console.write("No matching retained command. /pending lists local copies.")?;
            }
            continue;
        }
        if matches!(line, "/retry" | "/retry-reply") {
            actions.submit(Action::Retry(
                outbox.pending()?
                    .into_iter()
                    .rev()
                    .find(|request| request.reply.is_some()),
            ))?;
            continue;
        }
        let request = if line == "/retry-send" || line.starts_with("/retry-send ") {
            let id = line.strip_prefix("/retry-send").unwrap_or_default().trim();
            match outbox.pending()?
                .into_iter()
                .rev()
                .find(|request| id.is_empty() || field(&request.body, "command_id") == id)
            {
                Some(request) if request.answer_id().is_some_and(|id| {
                    super::decision_by_id(&decisions, id).is_none()
                }) => {
                    console.write("No matching question in this session. The retained answer was not resent.")?;
                    continue;
                }
                Some(request) => request,
                None => {
                    console.write(
                        "No matching unconfirmed command. /pending shows retained inputs.",
                    )?;
                    continue;
                }
            }
        } else {
            match command(&args.session, line, recipient.as_deref(), &decisions) {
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

fn command(session: &str, line: &str, recipient: Option<&str>, decisions: &Value) -> Result<Pending> {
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
                .ok_or("Use /answer <number> <answer>.")?;
            let id = super::decision_id(decisions, id)?;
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
                body["recipient"] = if to == "Spirit" { "SessionSpirit" } else { to }.into();
            }
            Ok(Pending::new(&["sessions", session, "messages"], body))
        }
    }
}

#[cfg(test)]
mod answer_tests {
    use super::*;

    #[test]
    fn pending_previews_distinguish_actions_recipients_and_literal_commands() {
        let decisions = json!([{"id":"saved-request", "active_number":8}]);
        for (input, to, preview) in [
            ("/pause", None, "/pause"),
            ("/resume", None, "/resume"),
            ("/cancel", None, "/cancel"),
            ("/retry-step", None, "/retry-step"),
            ("/start", None, "/start"),
            ("/start 8", None, "/start 8"),
            ("//cancel", None, "You: /cancel"),
            ("sample", Some("Agent2"), "You → Constructor: sample"),
            ("sample", Some("Spirit"), "You → Spirit: sample"),
            ("/answer 8 ir-2", None, "/answer 8 ir-2"),
        ] {
            let saved = command("here", input, to, &decisions).unwrap();
            assert_eq!(saved.preview(&decisions), preview);
        }
        let mut reply = Pending::new(&[], json!({"expected_revision":4}));
        reply.reply = Some("run-2".into());
        assert_eq!(reply.preview(&decisions), "/retry (reply run-2, revision 4)");
    }

    #[test]
    fn question_number_is_session_local_and_bound_before_retry() {
        let decisions = json!([
            {"id":"earlier", "active_number":2},
            {"id":"saved-request", "active_number":8}
        ]);
        let answer = command("here", "/answer 8 use cm", None, &decisions).unwrap();
        assert_eq!(answer.path, ["decisions", "saved-request", "resolve"]);
        assert_eq!(answer.body["answer"], "use cm");
        assert!(command("here", "/answer 1 yes", None, &decisions).is_err());
        let legacy = command("here", "/answer saved-request use cm", None, &decisions).unwrap();
        assert_eq!(answer.path, legacy.path);
        let other = json!([{"id":"another-request", "active_number":8}]);
        assert!(command("elsewhere", "/answer saved-request yes", None, &other).is_err());
        assert_eq!(answer.preview(&other), "/answer saved-request use cm");
        let elsewhere = command("elsewhere", "/answer 8 yes", None, &other).unwrap();
        assert_eq!(elsewhere.path[1], "another-request");
    }
}
