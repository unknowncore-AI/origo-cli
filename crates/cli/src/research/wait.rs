use super::{
    display, field, json, number, print, Cursor, Duration, Output, ResearchApi, Result, Value,
};
use std::io::{self, IsTerminal, Write};

// A session outlives its work. A completed research loop can still have a
// scheduled handoff to another loop, including writing the final report.
pub(super) fn outcome(session: &Value) -> Option<&'static str> {
    let main = &session["main_run"];
    let execution = &session["execution_control"];
    if field(&session["control"], "status") == "pending" {
        return None;
    }
    match field(execution, "state") {
        "paused" => return Some("paused"),
        "cancelled" => return Some("cancelled"),
        _ => (),
    }
    if !execution["interruption"].is_null() {
        return Some("interrupted");
    }
    if !main["delivery_error"].is_null() {
        return Some("needs_attention");
    }
    match field(session, "status") {
        "cancelled" => Some("cancelled"),
        "paused" => Some("paused"),
        "budget_exhausted" => Some("budget_exhausted"),
        "waiting_for_human" | "waiting_human" | "awaiting_decision" => Some("needs_input"),
        "failed" => Some("failed"),
        "needs_attention" => Some("needs_attention"),
        "completed" | "idle" if session["handoff_status"] == "pending" => None,
        "completed" | "idle" if session["handoff_status"] == "budget_exhausted" => {
            Some("budget_exhausted")
        }
        "completed" => Some("completed"),
        "idle"
            if session["loop_status"] == "completed"
                && session["loop_goal_revision"].is_number()
                && session["loop_goal_revision"] == session["goal_revision"] =>
        {
            Some("completed")
        }
        "idle" => Some("idle"),
        _ => match field(main, "waiting_reason") {
            "human" => Some("needs_input"),
            "human_pause" => Some("paused"),
            "configuration"
            | "model_error"
            | "model_limit"
            | "output_limit"
            | "recovery_confirmation" => Some("needs_attention"),
            _ => None,
        },
    }
}

fn publication(message: &Value, step: &Value) -> bool {
    message["kind"] == "communication"
        && step["id"].is_string()
        && message["step_id"] == step["id"]
        && step["role"].is_string()
        && message["actor"] == step["role"]
        && message["actor"] != "human"
}

// A side discussion can have the same actor and Step as the researcher.
// Corrections, on the other hand, can reuse an earlier Core Run's answer.
fn core_source(message: &Value, step: &Value) -> bool {
    let Some(source) = message["source_run_id"].as_str() else {
        return true; // Legacy publications predate source Run IDs.
    };
    let Some(mut id) = step["run_id"].as_str() else {
        return false;
    };
    if id == source {
        return true;
    }
    let Some(runs) = step["trace"]["runs"].as_array() else {
        return false;
    };
    for _ in 0..runs.len() {
        let Some(run) = runs.iter().find(|r| r["id"] == id) else {
            break;
        };
        if run["kind"] != "core" || run["actor"] != step["role"] || run["step_id"] != step["id"] {
            break;
        }
        if id == source {
            return true;
        }
        let Some(parent) = run["parent_run_id"].as_str() else {
            break;
        };
        id = parent;
    }
    false
}

fn referenced(message: &Value, step: &Value) -> bool {
    if !publication(message, step) {
        return false;
    }
    let reference = &step["meta_trace"]["published_message_id"];
    let matches = (reference.is_string() && message["id"] == *reference)
        || message["active_number"].as_u64().is_some_and(|number| {
            reference.as_u64() == Some(number) || reference.as_str() == Some(&number.to_string())
        });
    matches && core_source(message, step)
}

#[derive(Debug, Default, PartialEq)]
struct Answer {
    text: Option<String>,
    outputs: Value,
}

fn has_outputs(message: &Value) -> bool {
    message["outputs"]["artifacts"]
        .as_array()
        .is_some_and(|items| !items.is_empty())
}

fn message_answer(message: &Value) -> Option<Answer> {
    let text = message["content"]
        .as_array()?
        .iter()
        .filter(|b| b["type"] == "text")
        .filter_map(|b| b["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let text = (!text.trim().is_empty()).then_some(text);
    (text.is_some() || has_outputs(message)).then(|| Answer {
        text,
        outputs: message["outputs"].clone(),
    })
}

fn attached_publication(message: &Value, step: &Value) -> bool {
    message["step_id"] == step["id"]
        && message["kind"] == "communication"
        && message["actor"] == "SessionSpirit"
        && has_outputs(message)
}

fn closing_message(messages: &Value, step: &Value) -> Option<Answer> {
    let id = step["id"].as_str()?;
    messages
        .as_array()?
        .iter()
        .rev()
        .filter(|m| {
            if attached_publication(m, step) {
                return step["trace"]["runs"].as_array().is_some_and(|runs| {
                    runs.iter().any(|run| {
                        run["kind"] == "spirit"
                            && run["step_id"] == id
                            && run["id"] == m["outputs"]["source_run_id"]
                    })
                });
            }
            m["step_id"] == id
                && m["kind"] == "response"
                && m["actor"] != "human"
                && (m["actor"] == "SessionSpirit"
                    || ((step["role"].is_null() || m["actor"] == step["role"])
                        && (m["source_run_id"].is_null() || m["source_run_id"] == step["run_id"])))
        })
        .find_map(message_answer)
}

fn cited_message(messages: &Value, step: &Value) -> Option<Answer> {
    messages
        .as_array()?
        .iter()
        .rev()
        .filter(|m| referenced(m, step))
        .find_map(message_answer)
}

fn answer(api: &ResearchApi, session: &Value, step: &Value) -> Result<Answer> {
    let Some(id) = step["id"].as_str() else {
        return Ok(Answer::default());
    };
    let session_id = field(session, "id");
    let route = &["sessions", session_id, "messages"];
    let read_record = || {
        api.request(
            &["sessions", session_id, "steps", id],
            &[("view", "record".into())],
            None,
        )
    };
    let mut before = session["conversation_before"].as_u64();
    let mut more = session["conversation_has_more"]
        .as_bool()
        .unwrap_or(before.is_some());
    let mut messages = &session["conversation"];
    let mut page;
    let mut record = None;
    let mut cited = None;
    loop {
        if record.is_none()
            && step["trace"].is_null()
            && messages
                .as_array()
                .is_some_and(|items| items.iter().any(|m| attached_publication(m, step)))
        {
            record = Some(read_record()?);
        }
        if let Some(reply) = closing_message(messages, record.as_ref().unwrap_or(step)) {
            return Ok(reply);
        }
        if record.is_none()
            && step["meta_trace"].is_null()
            && (!more
                || messages
                    .as_array()
                    .is_some_and(|items| items.iter().any(|m| publication(m, step))))
        {
            record = Some(read_record()?);
        }
        if cited.is_none() {
            cited = cited_message(messages, record.as_ref().unwrap_or(step));
        }
        if !more {
            break;
        }
        let seq = before.ok_or("Missing or invalid conversation cursor")?;
        page = api.request(
            route,
            &[
                ("before", seq.to_string()),
                ("response_step_id", id.into()),
                ("limit", "80".into()),
            ],
            None,
        )?;
        before = page["next_before"].as_u64().filter(|n| *n < seq);
        more = page["has_more"].as_bool().unwrap_or(before.is_some());
        messages = &page["items"];
    }
    if let Some(reply) = cited {
        return Ok(reply);
    }
    let step = record.as_ref().unwrap_or(step);
    let reference = &step["meta_trace"]["published_message_id"];
    if reference.is_null() {
        return Ok(Answer {
            text: None,
            outputs: step["outputs"].clone(),
        });
    }
    let Some(run) = step["run_id"].as_str() else {
        return Ok(Answer::default());
    };
    let key = match reference {
        Value::String(s) if !s.trim().is_empty() => s.clone(),
        Value::Number(n) if n.is_u64() => n.to_string(),
        _ => return Ok(Answer::default()),
    };
    let page = api.request(
        route,
        &[("message_ids", key), ("publication_run_id", run.into())],
        None,
    )?;
    Ok(cited_message(&page["items"], step).unwrap_or_default())
}

fn summary(api: &ResearchApi, session: &Value) -> Result<Value> {
    let decisions = session["decisions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|d| d["status"] == "pending")
        .collect::<Vec<_>>();
    let inquiries = session["decisions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|d| d["status"] == "open")
        .collect::<Vec<_>>();
    let main = &session["main_run"];
    let result = outcome(session).unwrap_or("in_progress");
    let step = session["steps"]
        .as_array()
        .and_then(|steps| {
            steps
                .iter()
                .rev()
                .find(|s| s["loop_id"] == session["current_loop"] && s["status"] == "committed")
        })
        .unwrap_or(&Value::Null);
    let answer = if result == "completed" {
        answer(api, session, step)?
    } else {
        Answer::default()
    };
    let active = !main["step_number"].is_null();
    Ok(json!({
        "id": session["id"], "outcome": result,
        "session_status": session["status"], "loop_status": session["loop_status"],
        "loop_id": session["current_loop"], "budget": session["budget"],
        "stage": session["loop_stage"], "handoff_status": session["handoff_status"],
        "step": if active { &main["step_number"] } else { &step["ordinal"] },
        "phase": if active { &main["phase"] } else { &step["phase"] },
        "actor": main["actor"], "waiting_reason": main["waiting_reason"],
        "last_event_seq": session["last_event_seq"], "last_message_seq": super::last_message_seq(session),
        "results_directory": display::results_directory(session),
        "pending_decisions": decisions, "open_inquiries": inquiries, "answer": answer.text, "outputs": answer.outputs
    }))
}

fn line(value: &Value) -> Result<()> {
    let mut out = io::stdout().lock();
    writeln!(out, "{value}")?;
    out.flush()?;
    Ok(())
}

fn session_line(id: &str, after: u64) -> Result<()> {
    line(&json!({"type":"session","id":id,"after":after}))
}

fn start_recovery(
    api: &ResearchApi,
    id: &str,
    command_id: &str,
    start_id: &str,
    jsonl: bool,
) -> String {
    use super::routing::shell_arg;
    let command = api.command_prefix();
    let session = shell_arg(id);
    let option = |value: &str| {
        let separator = if value.starts_with('-') { "=" } else { " " };
        format!("--command-id{separator}{}", shell_arg(value))
    };
    let follow = if jsonl {
        format!("\nThen follow with {command} session wait {session} --jsonl --after 0")
    } else {
        String::new()
    };
    format!(
        "Retry with {command} session start {session} {}{follow}\n\
         Or repeat session create --start with {} and the original input.",
        option(start_id),
        option(command_id)
    )
}

pub(super) fn start(api: &ResearchApi, id: &str, command_id: &str, jsonl: bool) -> Result<Value> {
    // A closed output pipe must not prevent the accepted study from starting.
    let announced = if jsonl { session_line(id, 0) } else { Ok(()) };
    let start_id = format!("{command_id}:start");
    let session = api
        .request(
            &["sessions", id, "loops"],
            &[],
            Some(&json!({"command_id": start_id})),
        )
        .map_err(|error| {
            let recovery = start_recovery(api, id, command_id, &start_id, jsonl);
            format!(
                "Session {id} was created. Could not confirm research start. {error}\n{recovery}"
            )
        })?;
    announced?;
    Ok(session)
}

pub(super) fn finish(
    api: &ResearchApi,
    id: &str,
    json: bool,
    output: Output,
    after: u64,
    initial: Option<&Value>,
) -> Result<()> {
    let mut cursor = Cursor {
        events: after,
        ..Default::default()
    };
    if output.jsonl && initial.is_none() {
        session_line(id, after)?;
    }
    let followed = follow(api, id, json, &output, &mut cursor, initial);
    let command = api.command_prefix();
    let id = super::routing::shell_arg(id);
    // Reading an older page for the closing answer can fail after the last event.
    let resume = |error: Box<dyn std::error::Error>| {
        if error.is::<io::Error>() {
            return error;
        }
        let mode = if output.jsonl {
            format!(" --jsonl --after {}", cursor.events)
        } else if output.print {
            " --print".into()
        } else if json {
            " --json".into()
        } else {
            String::new()
        };
        format!("{error}\nResume with {command} session wait {id}{mode}").into()
    };
    let (session, result) = followed.map_err(resume)?;
    if output.jsonl {
        let mut data = summary(api, &session).map_err(resume)?;
        data["type"] = json!("result");
        line(&data)?;
    } else if output.print {
        if result == "completed" {
            let data = summary(api, &session).map_err(resume)?;
            let text = data["answer"].as_str().ok_or_else(|| {
                format!("No closing text was recorded. Inspect {command} session history {id}.")
            })?;
            writeln!(io::stdout().lock(), "{}", display::plain(text))?;
        }
    } else {
        report(api, &session, json, true).map_err(resume)?;
    }
    if result != "completed" {
        let action = match result {
            "budget_exhausted" => format!("View limits with {command} session budget {id}"),
            "paused" => format!("Resume with {command} session control {id} resume"),
            "needs_input" => format!("Answer in {command} chat --session {id}"),
            _ => format!("Inspect with {command} session show {id}"),
        };
        let prefix = if json || output.jsonl || output.print {
            format!("{}\n", display::status(&session))
        } else {
            String::new()
        };
        return Err(format!("{prefix}{action}").into());
    }
    Ok(())
}

fn follow(
    api: &ResearchApi,
    id: &str,
    json: bool,
    output: &Output,
    cursor: &mut Cursor,
    initial: Option<&Value>,
) -> Result<(Value, &'static str)> {
    let mut previous = String::new();
    let mut compact = initial.is_some_and(|s| s.get("handoff_status").is_some());
    loop {
        let mut progress = if compact {
            api.request(&["sessions", id], &[("view", "progress".into())], None)
        } else {
            api.workspace(id)
        }?;
        if compact && outcome(&progress).is_some() {
            progress = api.workspace(id)?;
        }
        compact = progress.get("handoff_status").is_some();
        let stopped = outcome(&progress);
        if output.jsonl {
            let end = if stopped.is_some() {
                number(&progress, "last_event_seq")?
            } else {
                u64::MAX
            };
            while cursor.events < end {
                api.event_page(id, cursor, end, |event| {
                    line(&json!({"type":"event","event":event}))
                })?;
                if !cursor.more_events || stopped.is_none() {
                    break;
                }
            }
        }
        if let Some(done) = stopped {
            return Ok((progress, done));
        }
        if cursor.more_events {
            continue;
        }
        if !json && !output.jsonl && io::stderr().is_terminal() {
            let status = display::status(&progress);
            if status != previous {
                eprintln!("{status}");
                previous = status;
            }
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

pub(super) fn report(
    api: &ResearchApi,
    session: &Value,
    json: bool,
    conversation: bool,
) -> Result<()> {
    if json {
        return print(&summary(api, session)?, true, |_| String::new());
    }
    print(session, false, |s| {
        let status = api.conversation_status(s);
        if conversation {
            display::session_with_status(s, &status, &api.command_prefix())
        } else {
            let results = display::results_directory(s)
                .map(|p| format!("Results: {}", display::plain(&p)))
                .unwrap_or_default();
            [
                status,
                display::subject(s),
                display::usage(s),
                results,
                display::decisions(s, &api.command_prefix()),
            ]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closing_message_skips_empty_handoffs_without_crossing_steps() {
        let step = json!({"id": "final"});
        let messages = json!([
            {"step_id":"final", "actor":"Agent1", "kind":"response", "content":[
                {"type":"text", "text":"result"}, {"type":"text", "text":"details"}
            ]},
            {"step_id":"final", "actor":"SessionSpirit", "kind":"response", "content":[]},
            {"step_id":"final", "actor":"human", "kind":"response", "content":[{"type":"text", "text":"follow-up"}]},
            {"step_id":"other", "actor":"Agent1", "kind":"response", "content":[{"type":"text", "text":"unrelated"}]}
        ]);
        assert_eq!(
            closing_message(&messages, &step).unwrap().text.as_deref(),
            Some("result\ndetails")
        );
        assert_eq!(closing_message(&messages, &json!({"id":"empty"})), None);
    }

    #[test]
    fn cited_message_uses_only_the_explicit_publication_of_the_final_researcher() {
        let mut step = json!({"id":"last","role":"Agent2","meta_trace":{}});
        let messages = json!([
            {"step_id":"last","actor":"Agent2","kind":"communication","id":"original",
             "seq":8,"active_number":3,"content":[{"type":"text","text":"final result"}]},
            {"step_id":"last","actor":"Agent2","kind":"communication","id":"later",
             "seq":9,"active_number":4,"content":[{"type":"text","text":"progress"}]},
            {"step_id":"last","actor":"SessionSpirit","kind":"response","content":[]}
        ]);
        assert_eq!(cited_message(&messages, &step), None);
        for reference in [json!(3), json!("3"), json!("original")] {
            step["meta_trace"]["published_message_id"] = reference;
            assert_eq!(
                cited_message(&messages, &step).unwrap().text.as_deref(),
                Some("final result")
            );
        }
        for key in ["step_id", "actor", "kind"] {
            let mut other = messages.clone();
            other[0][key] = json!("other");
            assert_eq!(cited_message(&other, &step), None);
        }
        step["meta_trace"]["published_message_id"] = json!("8");
        assert_eq!(cited_message(&messages, &step), None);
    }

    #[test]
    fn final_answer_and_files_come_from_one_publication() {
        let api = ResearchApi::new(
            &reqwest::blocking::Client::new(),
            &"http://127.0.0.1/".parse().unwrap(),
        );
        let mut session = json!({
            "id":"study", "status":"completed", "current_loop":"finished",
            "steps":[{"id":"last","loop_id":"finished","status":"committed","role":"Agent1",
                      "run_id":"core","meta_trace":{"published_message_id":"1"}}],
            "conversation":[
                {"kind":"communication","step_id":"last","actor":"Agent1","active_number":1,
                 "source_run_id":"core","content":[{"type":"text","text":"Initial fit"}],
                 "outputs":{"files":[{"path":"fit.csv"}]}},
                {"kind":"response","step_id":"last","actor":"SessionSpirit",
                 "content":[{"type":"text","text":"Final result"}],
                 "outputs":{"files":[{"path":"final.csv"}]}},
                {"kind":"response","step_id":"last","actor":"Agent1","source_run_id":"side",
                 "content":[{"type":"text","text":"Unrelated study"}]}
            ]
        });
        let result = summary(&api, &session).unwrap();
        assert_eq!(result["answer"], "Final result");
        assert_eq!(result["outputs"], session["conversation"][1]["outputs"]);
        session["conversation"][1]["outputs"] = Value::Null;
        assert!(summary(&api, &session).unwrap()["outputs"].is_null());
        session["conversation"][1]["content"] = json!([]);
        let earlier = summary(&api, &session).unwrap();
        assert_eq!(earlier["answer"], "Initial fit");
        assert_eq!(earlier["outputs"], session["conversation"][0]["outputs"]);
    }

    #[test]
    fn a_handoff_can_publish_files_alone_or_attach_them_to_an_active_reply() {
        let step = json!({"id":"end","run_id":"core","role":"Agent1","trace":{"runs":[
            {"id":"review","kind":"spirit","step_id":"end"},
            {"id":"side","kind":"branch","step_id":"end"}
        ]}});
        let mut items = json!([
            {"kind":"response","step_id":"end","actor":"SessionSpirit","content":[],
                "outputs":{"source_run_id":"review","artifacts":[{"path":"solver.py"}]}},
            {"kind":"communication","step_id":"end","actor":"SessionSpirit",
                "content":[{"type":"text","text":"Progress"}]}
        ]);
        let files = closing_message(&items, &step).unwrap();
        assert_eq!(files.text, None);
        assert_eq!(files.outputs, items[0]["outputs"]);
        items[0]["kind"] = json!("communication");
        items[0]["content"] = json!([{"type":"text","text":"Published comparison"}]);
        let reused = closing_message(&items, &step).unwrap();
        assert_eq!(reused.text.as_deref(), Some("Published comparison"));
        assert_eq!(reused.outputs, files.outputs);
        items[0]["outputs"]["source_run_id"] = json!("side");
        assert_eq!(closing_message(&items, &step), None);
    }

    #[test]
    fn only_core_ancestors_can_publish_on_behalf_of_the_final_run() {
        let step = json!({"id":"last","role":"Agent4","run_id":"correction",
            "meta_trace":{"published_message_id":"1"},"trace":{"runs":[
            {"id":"correction","kind":"core","actor":"Agent4","step_id":"last","parent_run_id":"first"},
            {"id":"first","kind":"core","actor":"Agent4","step_id":"last","parent_run_id":"branch"},
            {"id":"branch","kind":"branch","actor":"Agent4","step_id":"last"}
        ]}});
        let mut message =
            json!({"step_id":"last","actor":"Agent4","kind":"communication","active_number":1});
        for source in ["first", "correction", "branch", "other"] {
            message["source_run_id"] = json!(source);
            assert_eq!(
                referenced(&message, &step),
                matches!(source, "first" | "correction")
            );
        }
    }

    #[test]
    fn lost_start_preserves_the_route_command_and_unread_event_cursor() {
        let base = "https://example.test/lab/".parse().unwrap();
        let api = ResearchApi::scoped(
            &reqwest::blocking::Client::new(),
            &base,
            Some(&super::super::SharedProjectRoute {
                owner: "alice".into(),
                project: "group one".into(),
                session: None,
                area: None,
            }),
        );
        let prefix = "qiushi --project-owner=alice --shared-project='group one' --host https://example.test/lab";
        let retry = start_recovery(&api, "case-42", "trial 1", "trial 1:start", true);
        assert_eq!(
            retry,
            format!(
                "Retry with {prefix} session start case-42 --command-id 'trial 1:start'\n\
                 Then follow with {prefix} session wait case-42 --jsonl --after 0\n\
                 Or repeat session create --start with --command-id 'trial 1' and the original input."
            )
        );
        let plain = start_recovery(&api, "case-42", "-trial", "-trial:start", false);
        assert!(plain.contains("session start case-42 --command-id=-trial:start"));
        assert!(!plain.contains("session wait"));
    }

    #[test]
    fn resume_targets_the_original_service_path_and_project() {
        let base = "https://user:password@example.test:8800/team/?key=secret"
            .parse()
            .unwrap();
        let api = ResearchApi::scoped(
            &reqwest::blocking::Client::new(),
            &base,
            Some(&super::super::SharedProjectRoute {
                owner: "alice".into(),
                project: "lab".into(),
                session: None,
                area: None,
            }),
        );
        let prefix = "qiushi --project-owner=alice --shared-project=lab --host https://example.test:8800/team";
        assert_eq!(api.command_prefix(), prefix);
        assert_eq!(
            api.resume_command("run two", None),
            format!("{prefix} resume --session='run two'")
        );
        assert_eq!(
            api.resume_command("run two", Some(std::path::Path::new("/lab/member files"))),
            format!("{prefix} --data-dir='/lab/member files' resume --session='run two'")
        );
        let session = json!({"id":"run two","decisions":[{
            "id":"private-id","active_number":1,"actor":"Agent2","status":"pending","question":"Band?"
        }]});
        let answer = format!("{prefix} session answer 1 <text> --session='run two'");
        let command = api.command_prefix();
        assert!(display::session(&session, &command).contains(&answer));
        assert!(display::opening(&session, "Paused", &command).contains(&answer));
        let prompts = display::decision_updates(&session, &mut Default::default(), false, &command);
        assert!(prompts[0].contains(&answer));
    }
}
