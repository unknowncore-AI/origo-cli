use super::{display, field, json, print, Duration, ResearchApi, Result, Value};
use std::io::{self, IsTerminal};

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
                && session["loop_goal_revision"] == session["goal_revision"] =>
        {
            Some("completed")
        }
        "idle" => Some("idle"),
        _ => match field(main, "waiting_reason") {
            "human" => Some("needs_input"),
            "human_pause" => Some("paused"),
            "configuration" | "model_error" | "model_limit" | "recovery_confirmation" => {
                Some("needs_attention")
            }
            _ => None,
        },
    }
}

pub(super) fn finish(api: &ResearchApi, id: &str, json: bool) -> Result<()> {
    let mut previous = String::new();
    let (session, result) = loop {
        let progress = api
            .request(&["sessions", id], &[("view", "progress".into())], None)
            .map_err(|e| format!("{e}\nResume waiting with origo session wait {id}"))?;
        if outcome(&progress).is_some() {
            // A new goal may have arrived between the compact read and the result.
            let session = api.session(id)?;
            if let Some(result) = outcome(&session) {
                break (session, result);
            }
        }
        if !json && io::stderr().is_terminal() {
            let line = display::status(&progress);
            if line != previous {
                eprintln!("{line}");
                previous = line;
            }
        }
        std::thread::sleep(Duration::from_secs(1));
    };
    report(api, &session, json, true)?;
    if result != "completed" {
        let action = match result {
            "budget_exhausted" => format!("View limits with origo session budget {id}"),
            "paused" => format!("Resume with origo session control {id} resume"),
            "needs_input" => format!("Answer in origo chat --session {id}"),
            _ => format!("Inspect with origo session show {id}"),
        };
        let prefix = if json {
            format!("{}\n", display::status(&session))
        } else {
            String::new()
        };
        return Err(format!("{prefix}{action}").into());
    }
    Ok(())
}

pub(super) fn report(
    api: &ResearchApi,
    session: &Value,
    json: bool,
    conversation: bool,
) -> Result<()> {
    if json {
        let decisions = session["decisions"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|d| d["status"] == "pending")
            .collect::<Vec<_>>();
        let summary = json!({
            "id": session["id"], "outcome": outcome(session).unwrap_or("in_progress"),
            "session_status": session["status"], "loop_status": session["loop_status"],
            "loop_id": session["current_loop"], "budget": session["budget"],
            "stage": session["loop_stage"], "handoff_status": session["handoff_status"], "step": session["main_run"]["step_number"],
            "phase": session["main_run"]["phase"],
            "results_directory": display::results_directory(session),
            "pending_decisions": decisions
        });
        return print(&summary, true, |_| String::new());
    }
    print(session, false, |s| {
        let status = api.conversation_status(s);
        if conversation {
            display::session_with_status(s, &status)
        } else {
            let results = display::results_directory(s)
                .map(|p| format!("Results: {}", display::plain(&p)))
                .unwrap_or_default();
            [
                status,
                display::subject(s),
                display::usage(s),
                results,
                display::decisions(s),
            ]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
        }
    })
}
