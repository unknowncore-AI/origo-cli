//! Observe native Run events without putting model traffic on the input thread.
use super::super::{checked, display, field, number, reply, Result};
use super::{projection::Projection, Observation, ResearchApi, Value};
use std::{
    collections::{HashMap, HashSet},
    io::{BufRead, BufReader},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::SyncSender,
        Arc, Mutex,
    },
    thread,
    time::Duration,
};

#[derive(Default)]
struct Reply {
    actor: String,
    text: String,
    canonical: bool,
}

pub(super) struct Streams {
    started: HashSet<String>,
    replies: Arc<Mutex<HashMap<String, Reply>>>,
    stop: Arc<AtomicBool>,
    updates: SyncSender<Observation>,
    api: ResearchApi,
}

impl Streams {
    pub fn new(api: ResearchApi, stop: Arc<AtomicBool>, updates: SyncSender<Observation>) -> Self {
        Self {
            started: HashSet::new(),
            replies: Arc::default(),
            stop,
            updates,
            api,
        }
    }

    pub fn observe(&mut self, session: &Value) {
        for run in session["runs"].as_array().into_iter().flatten() {
            if !reply::active_main(run) {
                continue;
            }
            let id = field(run, "id").to_owned();
            if id.is_empty() || !self.started.insert(id.clone()) {
                continue;
            }
            let author = field(run, "actor");
            let actor = display::actor(author).to_owned();
            self.replies
                .lock()
                .unwrap()
                .entry(id.clone())
                .or_default()
                .actor = author.to_owned();
            let api = self.api.clone();
            let replies = self.replies.clone();
            let stop = self.stop.clone();
            let updates = self.updates.clone();
            thread::spawn(move || follow(api, id, actor, replies, stop, updates));
        }
    }

    /// Keep the durable domain message authoritative; avoid printing the exact
    /// same authored text twice when its live response was already displayed.
    pub fn message(&self, message: &Value, decisions: &Value) -> Option<String> {
        let id = field(message, "source_run_id");
        // Decisions and progress messages share a run with its later response.
        if !id.is_empty() && matches!(field(message, "kind"), "response" | "branch_result") {
            let mut replies = self.replies.lock().unwrap();
            let reply = replies.entry(id.into()).or_default();
            if !reply.actor.is_empty() && reply.actor != field(message, "actor") {
                return Some(display::history_message(message, decisions));
            }
            reply.canonical = true;
            let streamed = std::mem::take(&mut reply.text);
            let _ = self.updates.send(Observation::StreamEnd(id.to_owned()));
            drop(replies);
            let blocks = message["content"].as_array().map_or(&[][..], Vec::as_slice);
            if !streamed.is_empty()
                && !message["sources"]
                    .as_array()
                    .is_some_and(|sources| !sources.is_empty())
                && blocks.iter().all(|b| b["type"] == "text")
                && blocks
                    .iter()
                    .map(|b| field(b, "text"))
                    .collect::<Vec<_>>()
                    .join("\n")
                    == streamed
            {
                let files = display::published_files(message)
                    .collect::<Vec<_>>()
                    .join("\n");
                return (!files.is_empty()).then_some(files);
            }
        }
        Some(display::history_message(message, decisions))
    }
}

#[test]
fn repeated_live_text_does_not_hide_a_new_attachment() {
    let api = ResearchApi::new(
        &reqwest::blocking::Client::new(),
        &"http://localhost/".parse().unwrap(),
    );
    let (updates, _receiver) = std::sync::mpsc::sync_channel(2);
    let streams = Streams::new(api, Arc::default(), updates);
    let mut message = serde_json::json!({
        "source_run_id":"main", "actor":"Agent2", "kind":"response",
        "content":[{"type":"text", "text":"Updated"}]
    });
    let send = |message: &Value| {
        streams.replies.lock().unwrap().insert(
            "main".into(),
            Reply {
                actor: "Agent2".into(),
                text: "Updated".into(),
                canonical: false,
            },
        );
        streams.message(message, &Value::Null)
    };
    assert_eq!(send(&message), None);
    message["outputs"] = serde_json::json!({"files":[{"mode":"current","path":"study/fit.csv"}]});
    assert_eq!(
        send(&message).as_deref(),
        Some("File (current): study/fit.csv")
    );
}

fn follow(
    api: ResearchApi,
    id: String,
    actor: String,
    replies: Arc<Mutex<HashMap<String, Reply>>>,
    stop: Arc<AtomicBool>,
    updates: SyncSender<Observation>,
) {
    let mut cursor = None;
    let mut projection = Projection::default();
    let mut previous_error = String::new();
    let mut retry = Duration::from_millis(500);
    while !stop.load(Ordering::Acquire) {
        if replies
            .lock()
            .unwrap()
            .get(&id)
            .is_some_and(|reply| reply.canonical)
        {
            break;
        }
        let result = (|| -> Result<bool> {
            if cursor.is_none() {
                let state = api.reply_request(&id, &["state"], None)?;
                if matches!(
                    field(&state, "status"),
                    "completed" | "cancelled" | "failed"
                ) {
                    return Ok(true);
                }
                cursor = state["stream_after_seq"]
                    .as_u64()
                    .or_else(|| state["last_event_seq"].as_u64());
                if cursor.is_none() {
                    // Older Hosts provide the watermark only in their snapshot.
                    let run = api.reply_request(&id, &[], None)?;
                    cursor = Some(
                        run["stream_after_seq"]
                            .as_u64()
                            .unwrap_or(number(&run, "last_event_seq")?),
                    );
                }
            }
            let response = checked(
                api.client
                    .get(api.reply_url(&id, &["events"])?)
                    .query(&[
                        ("after", cursor.unwrap().to_string()),
                        ("follow", "true".into()),
                    ])
                    .send()?,
            )?;
            let mut reader = BufReader::new(response);
            let mut line = String::new();
            let mut data = String::new();
            loop {
                if stop.load(Ordering::Acquire) {
                    return Ok(true);
                }
                line.clear();
                if reader.read_line(&mut line)? == 0 {
                    return Ok(false);
                }
                let line = line.trim_end_matches(['\r', '\n']);
                if let Some(value) = line.strip_prefix("data:") {
                    if !data.is_empty() {
                        data.push('\n');
                    }
                    data.push_str(value.strip_prefix(' ').unwrap_or(value));
                    continue;
                }
                if !line.is_empty() || data.is_empty() {
                    continue;
                }
                let event: Value = serde_json::from_str(&data)?;
                data.clear();
                let seq = number(&event, "seq")?;
                if seq <= cursor.unwrap() {
                    continue;
                }
                let mut replies = replies.lock().unwrap();
                let reply = replies.entry(id.clone()).or_default();
                if reply.canonical {
                    return Ok(true);
                }
                let payload = &event["data"];
                let output = match field(&event, "kind") {
                    "turn_started" => {
                        projection = Projection::default();
                        reply.text.clear();
                        Some(Observation::StreamEnd(id.clone()))
                    }
                    "model_delta" => {
                        let text = projection.append(field(payload, "text_delta"));
                        reply.text.push_str(&text);
                        (!text.is_empty()).then(|| Observation::Delta {
                            id: id.clone(),
                            actor: actor.clone(),
                            text,
                        })
                    }
                    "tool_started" | "tool_requested" => {
                        let name = field(payload, "name");
                        let name = if name.is_empty() {
                            field(&payload["tool_call"], "name")
                        } else {
                            name
                        };
                        (!name.is_empty()).then(|| {
                            Observation::Text(vec![format!("{actor} · {}", display::plain(name))])
                        })
                    }
                    "model_attempt_failed" => Some(Observation::StreamEnd(id.clone())),
                    "completed" | "failed" => Some(Observation::StreamEnd(id.clone())),
                    _ => None,
                };
                // Keep ordering with a domain message that arrives concurrently.
                // A full output queue backpressures only this observation worker.
                if let Some(output) = output {
                    if updates.send(output).is_err() {
                        return Ok(true);
                    }
                }
                drop(replies);
                cursor = Some(seq);
                retry = Duration::from_millis(500);
                previous_error.clear();
                if matches!(field(&event, "kind"), "completed" | "failed")
                    || (field(&event, "kind") == "status_changed"
                        && field(payload, "status") == "cancelled")
                {
                    return Ok(true);
                }
            }
        })();
        match result {
            Ok(true) => break,
            Ok(false) => {}
            Err(error) => {
                let text = error.to_string();
                if text != previous_error {
                    if updates.send(Observation::Error(format!("{actor}: live updates interrupted; reconnecting from the saved position.\n{}", display::plain(&text)))).is_err() { break; }
                    previous_error = text;
                }
            }
        }
        let mut left = retry;
        while !stop.load(Ordering::Acquire) && !left.is_zero() {
            let interval = left.min(Duration::from_millis(100));
            thread::sleep(interval);
            left -= interval;
        }
        retry = (retry * 2).min(Duration::from_secs(10));
    }
}
