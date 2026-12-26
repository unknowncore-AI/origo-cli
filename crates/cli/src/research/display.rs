use super::{field, Value};

pub(super) fn terminal_size() -> (u16, u16) {
    let (width, height) = crossterm::terminal::size().unwrap_or_default();
    (
        if width == 0 { 80 } else { width },
        if height == 0 { 24 } else { height },
    )
}

pub(super) fn record(value: &Value, fields: &[&str]) -> String {
    fields
        .iter()
        .filter_map(|key| {
            let v = &value[*key];
            if v.is_null() {
                return None;
            }
            Some(format!(
                "{}: {}",
                key,
                plain(
                    &v.as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| v.to_string())
                )
            ))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) fn support_results(value: &Value) -> String {
    render_page(value, |item| {
        let body = record(
            item,
            &[
                "task_id",
                "kind",
                "loop_id",
                "result",
                "delivered_at",
                "observed_at",
            ],
        );
        if item["result"]["terminal"] != false {
            return body;
        }
        let state = if item["observed_at"].is_string() {
            " · present before a subsequent response"
        } else if item["delivered_at"].is_string() {
            " · message delivery recorded"
        } else if item.get("observed_at").is_some() {
            " · no subsequent response recorded"
        } else {
            ""
        };
        format!("Interim update{state}\n{body}")
    })
}

pub(super) fn page(value: &Value, fields: &[&str]) -> String {
    render_page(value, |item| record(item, fields))
}

fn render_page(value: &Value, render: impl Fn(&Value) -> String) -> String {
    let items = value.as_array().or_else(|| value["items"].as_array());
    let mut output = items
        .into_iter()
        .flatten()
        .map(render)
        .collect::<Vec<_>>()
        .join("\n\n");
    if output.is_empty() {
        output = "No matching records.".into();
    }
    for key in ["next_after", "next_before", "next_cursor", "next_offset"] {
        if !value[key].is_null() {
            output.push_str(&format!("\n{key}: {}", value[key]));
        }
    }
    if let Some(coverage) = value["coverage"].as_str() {
        output.push_str(&format!("\n{}", plain(coverage)));
    }
    output
}

/// Human text is rendered as text, including when a provider supplied terminal controls.
pub(super) fn plain(text: &str) -> String {
    text.chars()
        .filter(|ch| !ch.is_control() || *ch == '\n' || *ch == '\t')
        .collect()
}

pub(super) const CORE: [&str; 4] = ["Agent1", "Agent2", "Agent3", "Agent4"];

pub(super) fn actor(name: &str) -> &str {
    match name {
        "Agent1" => "Orchestrator",
        "Agent2" => "Constructor",
        "Agent3" => "Actuator",
        "Agent4" => "Preceptor",
        "SessionSpirit" | "Memory/Spirit" => "Spirit",
        "human" => "You",
        actor => actor,
    }
}

pub(super) fn message(message: &Value) -> String {
    history_message(message, &Value::Null)
}

pub(super) fn history_message(message: &Value, decisions: &Value) -> String {
    render_message(message, false, decisions)
}

pub(super) fn published_files(message: &Value) -> impl Iterator<Item = String> + '_ {
    message["outputs"]["files"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|file| {
            let (version, path) = match field(file, "mode") {
                "current" => ("current".to_owned(), field(file, "path")),
                "snapshot" => {
                    let id = file["snapshot_id"].as_str().filter(|id| !id.is_empty())?;
                    (format!("snapshot {id}"), field(file, "snapshot_path"))
                }
                _ => return None,
            };
            (!path.is_empty()).then(|| plain(&format!("File ({version}): {path}")))
        })
}

fn reply_answers<'a>(message: &'a Value, decisions: &'a Value) -> Option<&'a [Value]> {
    if message["kind"] != "decision_reply" || message["actor"] != "human" {
        return None;
    }
    if let Some(answers) = message["decision_answers"].as_array() {
        return Some(answers);
    }
    // Reopened chats already carry decisions, even if the question is off the page.
    let session = message["session_id"].as_str()?;
    let number = message["active_number"].as_u64()?;
    let decision = decisions.as_array()?.iter().find(|d| {
        d["session_id"] == session && d["active_number"] == number && d["status"] == "resolved"
    })?;
    decision["answers"].as_array().map(Vec::as_slice)
}

fn render_message(message: &Value, skip_goal: bool, decisions: &Value) -> String {
    let mut actor = actor(field(message, "actor")).to_owned();
    if field(message, "actor") == "human" {
        if let Some(human) = message["human_user_id"].as_str() {
            actor = format!("Human · {human}");
        }
    }
    if let Some(number) = message["active_number"].as_u64() {
        actor.push_str(&format!(" · #{number}"));
    }
    let question = published_question(decisions, message)
        .filter(|item| matches!(field(item, "status"), "resolved" | "withdrawn"));
    let mut content: Vec<_> = message["content"]
        .as_array()
        .into_iter()
        .flatten()
        .skip(usize::from(skip_goal))
        .filter_map(|block| match field(block, "type") {
            "text" => Some(match question {
                Some(item) if item["question"] == block["text"] => decision_prompt(item),
                _ => plain(field(block, "text")),
            }),
            "image" | "audio" | "file" => Some(format!(
                "[{}] {}{}",
                field(block, "type"),
                if field(&block["source"], "uri").starts_with("data:") {
                    format!("inline {}", plain(field(&block["source"], "media_type")))
                } else {
                    plain(field(&block["source"], "uri"))
                },
                block["transcript"]
                    .as_str()
                    .map(|text| format!("\n{}", plain(text)))
                    .unwrap_or_default()
            )),
            "native" => None,
            kind => Some(format!("[{}]", plain(kind))),
        })
        .collect();
    if let Some(answers) = reply_answers(message, decisions) {
        for (index, answer) in answers.iter().enumerate() {
            if let Some(values) = answer["selected_options"].as_array().filter(|v| !v.is_empty()) {
                let choices = values.iter().map(Value::to_string).collect::<Vec<_>>().join(", ");
                content.push(format!("Selected for question {}: {choices}", index + 1));
            }
        }
    }
    for source in message["sources"].as_array().into_iter().flatten() {
        content.push(format!(
            "Source: {} · {} / {} / {}",
            plain(field(source, "title")),
            plain(field(&source["ref"], "origin")),
            plain(field(&source["ref"], "object_id")),
            plain(field(&source["ref"], "version_id"))
        ));
    }
    content.extend(published_files(message));
    if skip_goal && content.is_empty() {
        return String::new();
    }
    format!("{}\n{}", plain(&actor), content.join("\n"))
}

pub(super) fn status(session: &Value) -> String {
    let mut text = format!("{} · {}", plain(field(session, "id")), progress(session));
    let control = &session["control"];
    if field(control, "status") == "rejected" {
        text.push_str("\nControl request failed");
        if let Some(error) = control["error"].as_str().filter(|error| !error.is_empty()) {
            text.push_str(": ");
            text.push_str(&plain(error));
        }
    }
    text
}

pub(super) fn progress(session: &Value) -> String {
    let label = status_label(session);
    let main = &session["main_run"];
    let mut line = label.to_owned();
    if session["loop_stage"] == "delivery" && session["loop_status"] == "active" {
        line.push_str(" · Delivery");
    }
    if let Some(step) = main["step_number"].as_u64() {
        line.push_str(&format!(" · Step {step}"));
        if let Some(limit) = session["max_steps"].as_u64() {
            line.push_str(&format!("/{limit}"));
        }
        if main["kind"] == "core" {
            if let Some(phase) = main["phase"].as_str().filter(|p| !p.is_empty()) {
                line.push_str(&format!(" · {}", plain(phase)));
            }
        }
    }
    line
}

fn status_label(session: &Value) -> &str {
    let control = &session["control"];
    if field(control, "status") == "pending" {
        return match field(control, "action") {
            "pause" => "Pausing research",
            "cancel" => "Stopping research",
            _ => "Continuation requested",
        };
    }
    let execution = &session["execution_control"];
    if session.get("execution_control").is_some_and(Value::is_null) {
        return "Execution status unavailable";
    }
    match field(execution, "state") {
        "paused" => return "Research is paused",
        "cancelled" => return "Research stopped",
        _ => (),
    }
    if !execution["interruption"].is_null() {
        return match field(&execution["interruption"], "code") {
            "continuation_contract_error" | "continuation_internal_error" => {
                "Research continuation blocked"
            }
            _ => "Research interrupted",
        };
    }
    let lifecycle = field(session, "status");
    let main = &session["main_run"];
    let reason = field(main, "waiting_reason");
    if !matches!(lifecycle, "paused" | "cancelled" | "cancelling")
        && (reason == "human"
            || session["decisions"].as_array().is_some_and(|decisions| {
                decisions
                    .iter()
                    .any(|decision| field(decision, "status") == "pending")
            }))
    {
        return "Waiting for your answer";
    }
    if !matches!(
        lifecycle,
        "paused"
            | "cancelled"
            | "cancelling"
            | "waiting_for_human"
            | "waiting_human"
            | "awaiting_decision"
            | "failed"
            | "needs_attention"
    ) {
        if !main["delivery_error"].is_null() {
            return "Research delivery needs attention";
        }
        let status = field(main, "status");
        if matches!(reason, "context_limit" | "context_refresh")
            && !matches!(status, "failed" | "cancelled")
        {
            return "Waiting for context organization";
        }
        if status == "paused" && reason == "human_pause" {
            return "Main is paused";
        }
        if matches!(status, "waiting" | "running")
            && matches!(
                reason,
                "model_recovery" | "provider_unavailable" | "model_unavailable"
            )
        {
            return "Waiting for model recovery";
        }
        if reason == "output_limit" {
            return "Model stopped at its output limit";
        }
        if status == "waiting" {
            match (reason, field(&main["error"], "code")) {
                ("budget_group", "budget_headroom_reserved") => {
                    return "Waiting for reserved tokens to be released"
                }
                ("budget_group", "invalid_request") => return "Shared token limit reached",
                ("budget", "budget_headroom_reserved" | "invalid_request") => {
                    return "Run budget limit reached"
                }
                _ => {}
            }
        }
        if status == "failed"
            || (matches!(status, "waiting" | "paused") && !main["error"].is_null())
        {
            return "Research needs attention";
        }
        if status == "completed" {
            return "Waiting for handoff";
        }
        if status == "cancelled" {
            return "Main stopped";
        }
        if status == "paused" {
            return "Main is paused";
        }
        if matches!(status, "running" | "waiting")
            && matches!(reason, "external_tools" | "tool" | "tools" | "model_queue")
        {
            return if reason == "model_queue" {
                "Model request queued"
            } else {
                "Waiting for tool result"
            };
        }
        if !reason.is_empty() {
            return match reason {
                "context_limit" | "context_refresh" => "Waiting for context organization",
                "budget" | "budget_group" => "Waiting for budget",
                "human" => "Waiting for your answer",
                "configuration" => "Waiting for configuration",
                "model_error" => "Research needs attention",
                "model_recovery" | "model_unavailable" | "provider_unavailable" => {
                    "Waiting for model recovery"
                }
                "recovery_confirmation" | "host_shutdown" | "recovery" => "Waiting for recovery",
                "mcp_reconnect" => "Waiting for tool connection",
                _ => "Waiting to continue",
            };
        }
        if matches!(status, "pending_create" | "ready") {
            return match field(main, "kind") {
                "core" if main["step_number"].is_number() => "Research in progress",
                "spirit" if main["step_number"].is_number() => "Reviewing step",
                "dialogue" => "Reply in progress",
                _ => "Preparing research",
            };
        }
        if status == "running" {
            return if session.get("current_loop").is_some_and(Value::is_null)
                && field(main, "kind") != "core"
            {
                "Reply in progress"
            } else {
                "Research in progress"
            };
        }
        if status == "waiting" {
            return "Waiting to continue";
        }
        if session.get("main_run").is_some_and(Value::is_null)
            && matches!(lifecycle, "running" | "active")
        {
            return "Preparing research";
        }
    }
    match lifecycle {
        "idle" | "completed" if session["handoff_status"] == "pending" => {
            "Preparing the next stage"
        }
        "idle" | "completed" if session["handoff_status"] == "budget_exhausted" => {
            "Next stage needs more budget"
        }
        "idle" if super::wait::outcome(session) == Some("completed") => {
            "Research complete · Ready for your next message"
        }
        "idle" => "Ready for your next message",
        "active" | "running" => "Research in progress",
        "paused" => "Research is paused",
        "waiting_for_model" => "Waiting for the model",
        "waiting_for_human" | "waiting_human" | "awaiting_decision" => "Waiting for your answer",
        "waiting_for_condition" => "Waiting to continue",
        "budget_exhausted" => "Research budget reached",
        "completed" => "Research complete",
        "cancelled" => "Research stopped",
        "cancelling" => "Stopping research",
        "failed" | "needs_attention" => "Research needs attention",
        _ => "Unknown status",
    }
}

fn choice_text(option: &Value) -> (&str, &str) {
    let label = option.as_str().unwrap_or_else(|| field(option, "label"));
    (label, field(option, "description").trim())
}

pub(super) fn choice_value(option: &Value) -> &str {
    option["value"].as_str().unwrap_or_else(|| choice_text(option).0)
}

pub(super) fn append_choice(text: &mut String, option: &Value, show_value: bool, selected: &[Value]) {
    let (label, description) = choice_text(option);
    text.push_str(label);
    let value = choice_value(option);
    if show_value && value != label {
        text.push_str(&format!(" [{value}]"));
    }
    if selected.iter().any(|v| v == value) {
        text.push_str(" (selected)");
    }
    if option["recommended"] == true {
        text.push_str(" (recommended)");
    }
    if !description.is_empty() {
        text.push_str(" — ");
        text.push_str(description);
    }
}

fn append_choices(text: &mut String, options: &[Value], selected: &[Value]) {
    let mut counts = std::collections::HashMap::new();
    for option in options {
        *counts.entry(choice_text(option)).or_insert(0) += 1;
    }
    for (index, option) in options.iter().enumerate() {
        text.push_str(if index == 0 { "\n" } else { " · " });
        append_choice(text, option, counts[&choice_text(option)] > 1, selected);
    }
}

pub(super) fn decision_prompt(decision: &Value) -> String {
    let mut text = field(decision, "question").to_owned();
    let questions = decision["questions"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    for (index, item) in std::iter::once(decision).chain(questions).enumerate() {
        let question = field(item, "question");
        if index > 0 && (questions.len() > 1 || question != field(decision, "question")) {
            text.push_str(&format!("\n{index}. {question}"));
        }
        if item["multiple"] == true {
            text.push_str(" (select any)");
        }
        if let Some(options) = item["options"].as_array() {
            let selected = decision["answers"]
                .as_array()
                .filter(|_| decision["status"] == "resolved" && item["id"].is_string())
                .and_then(|answers| answers.iter().find(|a| a["question_id"] == item["id"]))
                .and_then(|a| a["selected_options"].as_array())
                .map_or(&[][..], Vec::as_slice);
            append_choices(&mut text, options, selected);
        }
    }
    plain(&text)
}

pub(super) fn pending_decisions(session: &Value) -> impl Iterator<Item = &Value> {
    session["decisions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|item| matches!(field(item, "status"), "pending" | "open"))
}

fn published_question<'a>(decisions: &'a Value, message: &Value) -> Option<&'a Value> {
    if message["kind"] != "decision_request" {
        return None;
    }
    let id = message["id"].as_str()?;
    decisions
        .as_array()?
        .iter()
        .find(|item| item["message_id"] == id && item["actor"] == message["actor"])
}

pub(super) fn pending_message(session: &Value, message: &Value) -> bool {
    let [text] = message["content"].as_array().map_or(&[][..], Vec::as_slice) else {
        return false;
    };
    text["type"] == "text"
        && !message["sources"].as_array().is_some_and(|sources| !sources.is_empty())
        && published_question(&session["decisions"], message).is_some_and(|item| {
            matches!(field(item, "status"), "pending" | "open") && item["question"] == text["text"]
        })
}

pub(super) type DecisionStates = std::collections::HashMap<String, String>;

pub(super) fn decision_states(session: &Value) -> DecisionStates {
    pending_decisions(session)
        .map(|item| (field(item, "id").to_owned(), field(item, "status").to_owned()))
        .collect()
}

pub(super) fn question_ref(item: &Value) -> String {
    item["active_number"].as_u64()
        .map(|number| number.to_string())
        .unwrap_or_else(|| field(item, "id").to_owned())
}

fn prompt(item: &Value, session: &Value, command: &str) -> String {
    use super::routing::shell_arg;
    let suffix = if item["status"] == "open" { " (optional)" } else { "" };
    let reference = question_ref(item);
    let scope = if item["active_number"].is_u64() {
        session["id"]
            .as_str()
            .or_else(|| item["session_id"].as_str())
            .map(|id| format!(" --session={}", shell_arg(&plain(id))))
            .unwrap_or_else(|| " --session <session>".into())
    } else {
        String::new()
    };
    let choose = choice_hint(item);
    format!(
        "{} asks{}: {}\n{choose}/answer {reference} <text> · {command} session answer {} <text>{scope}",
        actor(field(item, "actor")), suffix, decision_prompt(item), shell_arg(&reference)
    )
}

pub(super) fn decisions(session: &Value, command: &str) -> String {
    pending_decisions(session)
        .map(|item| prompt(item, session, command))
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn choice_hint(item: &Value) -> String {
    if item["questions"].as_array().is_some_and(|qs| !qs.is_empty()) {
        format!("/choose {} · ", question_ref(item))
    } else {
        String::new()
    }
}

fn panel_prompt(item: &Value, single: bool) -> String {
    let title = actor(field(item, "actor"));
    let number = item["active_number"].as_u64().map(|n| format!(" · #{n}")).unwrap_or_default();
    let optional = if item["status"] == "open" { " (optional)" } else { "" };
    let action = if single {
        "/answer + Tab".into()
    } else {
        format!("/answer {} <text>", question_ref(item))
    };
    format!("{title}{number}{optional}\n{}\n{}{action}", decision_prompt(item), choice_hint(item))
}

pub(super) fn panel_questions(session: &Value) -> String {
    let pending: Vec<_> = pending_decisions(session).collect();
    pending.iter().map(|item| panel_prompt(item, pending.len() == 1)).collect::<Vec<_>>().join("\n\n")
}

pub(super) fn decision_updates(
    session: &Value,
    previous: &mut DecisionStates,
    panel: bool,
    command: &str,
) -> Vec<String> {
    let mut updates = Vec::new();
    let single = panel && pending_decisions(session).count() == 1;
    for item in pending_decisions(session) {
        let id = field(item, "id");
        match previous.get(id) {
            Some(status) if status == field(item, "status") => {}
            Some(_) if item["status"] == "pending" => updates.push(format!(
                "Answer now required. Use /answer {} <text> or /decisions to review.", question_ref(item)
            )),
            _ if panel => updates.push(panel_prompt(item, single)),
            _ => updates.push(prompt(item, session, command)),
        }
    }
    *previous = decision_states(session);
    updates
}

pub(super) fn session(session: &Value, command: &str) -> String {
    session_with_status(session, &status(session), command)
}

fn title(session: &Value) -> Option<&str> {
    let title = field(session, "title").trim();
    (!title.is_empty() && title != field(session, "id") && title != field(session, "goal").trim())
        .then_some(title)
}

pub(super) fn results_directory(session: &Value) -> Option<String> {
    session["session_directory"]
        .as_str()
        .map(|dir| format!("{}/deliverables", dir.trim_end_matches('/')))
}

pub(super) fn token_usage(session: &Value) -> Option<String> {
    let budget = &session["budget"];
    let usage = &session["usage"];
    let limit = budget["max_total_tokens"].as_u64();
    let Some(known) = budget["known_tokens_used"].as_u64() else {
        return limit.map(|n| format!("Token limit {n}"));
    };
    let has = |key: &str| usage[key].as_array().is_some_and(|ids| !ids.is_empty());
    let pending = has("in_flight_attempt_ids");
    let incomplete = has("unknown_attempt_ids") || (!pending && has("unknown_runs"));
    let mut text = if known == 0 && (incomplete || pending) {
        let state = if incomplete { "unknown" } else { "pending" };
        let cap = limit.map(|n| format!(" · limit {n}")).unwrap_or_default();
        format!("Token usage {state}{cap}")
    } else {
        let cap = limit.map(|n| format!("/{n}")).unwrap_or_default();
        let mut text = format!("Known tokens {known}{cap}");
        if let Some(n) = limit.filter(|n| known > *n) {
            text.push_str(&format!(" · over by {}", known - n));
        }
        if incomplete {
            text.push_str(" · usage incomplete");
        }
        text
    };
    if pending && (known > 0 || incomplete) {
        text.push_str(" · requests in flight");
    }
    Some(text)
}

pub(super) fn usage(session: &Value) -> String {
    let budget = &session["budget"];
    let mut parts = Vec::new();
    if let Some(count) = budget["steps_used"]
        .as_u64()
        .filter(|_| !session["main_run"]["step_number"].is_number())
    {
        let limit = budget["max_steps"].as_u64();
        if super::wait::outcome(session) == Some("completed") {
            let cap = limit.map(|n| format!(" (limit {n})")).unwrap_or_default();
            parts.push(format!("Steps used {count}{cap}"));
        } else {
            let cap = limit.map(|n| format!("/{n}")).unwrap_or_default();
            parts.push(format!("Steps {count}{cap}"));
        }
    }
    parts.extend(token_usage(session));
    parts.join(" · ")
}

pub(super) fn session_with_status(session: &Value, status: &str, command: &str) -> String {
    session_text(session, status, false, command)
}

pub(super) fn opening(session: &Value, status: &str, command: &str) -> String {
    session_text(session, status, true, command)
}

fn session_text(session: &Value, status: &str, recent: bool, command: &str) -> String {
    let goal = field(session, "goal").trim();
    let mut text = status.to_owned();
    if session["archived"] == true {
        text.push_str("\nArchived");
    }
    if !session["deleted_at"].is_null() {
        text.push_str("\nIn research trash");
    }
    if recent {
        text.push_str(&format!("\n{}", subject(session)));
    } else {
        if let Some(title) = title(session) {
            text.push_str(&format!("\n{}", plain(title)));
        }
        if !goal.is_empty() {
            text.push_str(&format!("\n\n{}\n", plain(goal)));
        }
    }
    let budget = usage(session);
    if !budget.is_empty() {
        text.push_str(&format!("\n{budget}"));
    }
    if let Some(directory) = session["working_directory"].as_str() {
        text.push_str(&format!("\nWorking files: {}", plain(directory)));
    }
    if let Some(path) = results_directory(session) {
        text.push_str(&format!("\nResults: {}", plain(&path)));
    }
    let messages = session["conversation"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    let start = if recent {
        let last_reply = messages.iter().rposition(|m| m["actor"] != "human");
        messages
            .len()
            .saturating_sub(3)
            .min(last_reply.unwrap_or(usize::MAX))
    } else {
        0
    };
    for item in &messages[start..] {
        if (recent && item["kind"] == "original_goal") || pending_message(session, item) {
            continue;
        }
        let first = &item["content"][0];
        let repeated_goal = item["kind"] == "original_goal"
            && item["actor"] == "human"
            && first["type"] == "text"
            && field(first, "text").trim() == goal;
        let rendered = render_message(item, repeated_goal, &session["decisions"]);
        if !rendered.is_empty() {
            text.push_str("\n\n");
            text.push_str(&rendered);
        }
    }
    if recent
        && (session["conversation_has_more"] == true
            || messages[..start]
                .iter()
                .any(|m| m["kind"] != "original_goal"))
    {
        text.push_str("\n\nUse /history for earlier messages.");
    }
    let pending = decisions(session, command);
    if !pending.is_empty() {
        text.push_str("\n\n");
        text.push_str(&pending);
    }
    text
}

pub(super) fn subject(session: &Value) -> String {
    let goal = field(session, "goal").trim();
    let first = title(session).unwrap_or_else(|| {
        goal.lines()
            .map(str::trim)
            .find(|line| !line.is_empty() && !line.starts_with('#'))
            .or_else(|| goal.lines().next())
            .unwrap_or_default()
    });
    let first = first.trim_start_matches("- ").trim_matches('*');
    let mut chars = first.chars().filter(|c| !c.is_control());
    let mut label = chars.by_ref().take(80).collect::<String>();
    if chars.next().is_some() {
        label.push('…');
    }
    label
}

// Keep redirected output tab-separated. In a terminal, wrap between the
// session state and the subject instead of splitting the subject mid-word.
pub(super) fn sessions(sessions: &Value, start_hint: &str) -> String {
    use std::io::{self, IsTerminal};
    use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

    let columns = io::stdout()
        .is_terminal()
        .then(|| usize::from(terminal_size().0));
    let items = sessions
        .as_array()
        .or_else(|| sessions["items"].as_array())
        .into_iter()
        .flatten()
        .map(|session| {
            let visibility = if !session["deleted_at"].is_null() {
                " · trash"
            } else if session["archived"] == true {
                " · archived"
            } else {
                ""
            };
            let id = field(session, "id");
            let state = progress(session);
            let title = subject(session);
            let Some(width) = columns else {
                return format!("{id}\t{state}{visibility}\t{title}");
            };
            let heading = format!("{id}  {state}{visibility}");
            if title.is_empty() {
                return heading;
            }
            if heading.width() + title.width() + 3 <= width {
                return format!("{heading}   {title}");
            }
            let mut text = format!("{heading}\n  ");
            if title.width() + 2 <= width {
                text.push_str(&title);
            } else {
                let mut remaining = width.saturating_sub(3);
                for ch in title.chars() {
                    let Some(left) = remaining.checked_sub(ch.width().unwrap_or(0)) else {
                        break;
                    };
                    text.push(ch);
                    remaining = left;
                }
                text.push('…');
            }
            text
        })
        .collect::<Vec<_>>();
    if items.is_empty() {
        format!("No sessions yet. {start_hint}")
    } else {
        let mut text = items.join("\n");
        if let Some(cursor) = sessions["next_cursor"].as_str() {
            text.push_str(&format!("\nnext_cursor: {cursor}"));
        }
        text
    }
}

#[cfg(test)]
mod status_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reply_only_pages_keep_selected_values_separate_from_the_original_text() {
        let answers = json!([
            {"question_id":"z","selected_options":[]},
            {"question_id":"a","selected_options":["near, IR","visible"]}
        ]);
        let mut reply = json!({"actor":"human","kind":"decision_reply","session_id":"here",
            "active_number":1,"content":[{"type":"text","text":"1. Detector?\nSpectrum\n2. Bands?\n- Spectrum"}]});
        let mut decisions = json!([
            {"session_id":"elsewhere","active_number":1,"status":"resolved",
             "answers":[{"question_id":"z","selected_options":["other"]}]},
            {"session_id":"here","active_number":1,"status":"resolved","answers":answers}
        ]);
        let original = message(&reply);
        let selected = format!("{original}\nSelected for question 2: \"near, IR\", \"visible\"");
        assert_eq!(history_message(&reply, &decisions), selected);
        decisions[1]["answers"] = Value::Null;
        assert_eq!(history_message(&reply, &decisions), original);
        reply["decision_answers"] = answers;
        assert_eq!(message(&reply), selected);
        reply["kind"] = json!("communication");
        assert_eq!(message(&reply), original);
    }

    #[test]
    fn file_only_reply_keeps_the_published_version_and_its_own_path() {
        let publication = json!({"actor":"SessionSpirit", "content":[], "outputs":{
            "artifacts":[{"path":"unresolved.txt"}],
            "files":[
                {"mode":"snapshot","path":"live/plot.pdf","snapshot_id":"original",
                 "snapshot_path":"figures/plot.pdf"},
                {"mode":"current","path":"draft/figure #2.pdf"},
                {"mode":"snapshot","path":"live/unavailable.csv","snapshot_id":"missing"}
            ]
        }});
        assert_eq!(
            message(&publication),
            "Spirit\nFile (snapshot original): figures/plot.pdf\nFile (current): draft/figure #2.pdf"
        );
    }

    #[test]
    fn interim_updates_keep_delivery_distinct_from_a_subsequent_response() {
        let page = json!({"items":[
            {"result":{"terminal":false,"text":"early"},"observed_at":null},
            {"result":{"terminal":false},"delivered_at":"now","observed_at":null},
            {"result":{"terminal":false},"delivered_at":"then","observed_at":"now"},
            {"result":{"terminal":true}},
            {"result":{"text":"legacy"}}
        ],"next_after":"cursor"});
        let text = support_results(&page);
        assert_eq!(text.matches("Interim update").count(), 3);
        assert!(text.contains("no subsequent response recorded"));
        assert!(text.contains("message delivery recorded"));
        assert!(text.contains("present before a subsequent response"));
        assert!(text.contains("early") && text.contains("legacy"));
        assert!(text.ends_with("next_after: \"cursor\""));
    }

    #[test]
    fn only_shared_reservations_wait_for_release() {
        let mut session = json!({"status":"waiting_for_condition","main_run":{
            "status":"waiting", "waiting_reason":"budget_group",
            "error":{"code":"budget_headroom_reserved"}
        }});
        assert_eq!(status_label(&session), "Waiting for reserved tokens to be released");
        assert_eq!(super::super::wait::outcome(&session), None);
        session["status"] = json!("budget_exhausted");
        session["main_run"]["waiting_reason"] = json!("budget");
        assert_eq!(status_label(&session), "Run budget limit reached");
        assert_eq!(super::super::wait::outcome(&session), Some("budget_exhausted"));
        session["main_run"]["waiting_reason"] = json!("budget_group");
        session["main_run"]["error"]["code"] = json!("invalid_request");
        assert_eq!(status_label(&session), "Shared token limit reached");
        session["main_run"]["error"]["code"] = json!("authentication");
        assert_eq!(status_label(&session), "Research needs attention");
    }

    #[test]
    fn session_usage_distinguishes_zero_pending_unknown_and_over_limit() {
        let mut session = json!({"budget":{"known_tokens_used":0,"max_total_tokens":20}});
        assert_eq!(usage(&session), "Known tokens 0/20");
        session["usage"] = json!({"unknown_runs":["r"],"in_flight_attempt_ids":["p"]});
        assert_eq!(usage(&session), "Token usage pending · limit 20");
        session["usage"] = json!({"unknown_attempt_ids":["m"]});
        assert_eq!(usage(&session), "Token usage unknown · limit 20");
        session["budget"]["known_tokens_used"] = json!(23);
        session["usage"]["in_flight_attempt_ids"] = json!(["p"]);
        assert_eq!(
            usage(&session),
            "Known tokens 23/20 · over by 3 · usage incomplete · requests in flight"
        );
    }

    #[test]
    fn promotion_keeps_one_question_and_does_not_repeat_other_inquiries() {
        let mut session = json!({"decisions": [
            {"id":"opaque-id","active_number":7,"actor":"SessionSpirit","message_id":"m","question":"Which route?","status":"open"},
            {"id":"b","actor":"Agent2","question":"Preferred format?","status":"open"}
        ]});
        let mut states = DecisionStates::new();
        let first = decision_updates(&session, &mut states, false, "qiushi");
        assert_eq!(first.len(), 2);
        assert!(first[0].contains("Spirit asks"));
        assert!(first[0].contains("/answer 7 "));
        assert!(!first[0].contains("opaque-id"));
        let publication = json!({"kind":"decision_request","id":"m","actor":"SessionSpirit",
            "active_number":7, "content":[{"type":"text","text":"Which route?"}]});
        assert!(pending_message(&session, &publication));
        assert!(!pending_message(&session, &json!({"kind":"decision_request","id":"old"})));
        session["decisions"][0]["status"] = json!("pending");
        let updates = decision_updates(&session, &mut states, false, "qiushi");
        assert_eq!(updates.len(), 1);
        assert!(updates[0].contains("/answer 7 "));
        assert!(!updates[0].contains("Which route?"));
        assert!(decision_updates(&session, &mut states, false, "qiushi").is_empty());
        session["decisions"][0]["status"] = json!("resolved");
        assert!(decision_updates(&session, &mut states, false, "qiushi").is_empty());
    }

    #[test]
    fn attached_question_shows_choices_once_before_and_after_the_reply() {
        let mut session = json!({
            "id":"session", "goal":"Research", "status":"running",
            "conversation":[{"kind":"decision_request","id":"question","actor":"Agent1",
                "active_number":2, "content":[{"type":"text","text":"Which unit?"},
                    {"type":"file","source":{"uri":"workspace:///sample.csv"}}]}],
            "decisions":[{"id":"decision","active_number":2,"actor":"Agent1",
                "message_id":"question","question":"Which unit?","options":["Hz","kHz"],"status":"open"}]
        });
        for state in ["open", "resolved"] {
            session["decisions"][0]["status"] = json!(state);
            let text = session_with_status(&session, "Running", "qiushi");
            assert_eq!(text.matches("Hz · kHz").count(), 1);
            assert_eq!(text.matches("sample.csv").count(), 1);
            assert_eq!(text.contains("/answer"), state == "open");
        }
    }

    #[test]
    fn optional_feedback_keeps_its_choices_without_putting_research_on_hold() {
        let mut session = json!({"status": "running", "decisions": []});
        let before = status(&session);
        session["decisions"] = json!([{
            "id": "sampling", "actor": "Agent3", "status": "open", "question": "Preferred interval?",
            "questions": [{"question": "Preferred interval?", "options": ["1 s", {"label": "2 s"}]}]
        }]);
        assert_eq!(status(&session), before);
        let prompt = decisions(&session, "qiushi");
        assert!(prompt.contains("(optional)"));
        assert_eq!(prompt.matches("Preferred interval?").count(), 1);
        assert!(prompt.contains("1 s · 2 s"));
        assert!(prompt.contains("qiushi session answer sampling"));
        session["decisions"][0]["status"] = json!("resolved");
        assert!(decisions(&session, "qiushi").is_empty());
    }

    #[test]
    fn pending_decision_shows_each_question_with_its_choices_and_one_answer_command() {
        let snapshot = json!({"decisions": [
            {"status":"resolved","question":"Earlier question"},
            {"status":"pending","actor":"Agent1","id":"d1","question":"Report scope",
             "questions":[
                {"question":"Language?", "options":["English","French"]},
                {"question":"Figures?", "multiple":true, "options":[
                    {"label":"Trend", "value":"plot_1","recommended":true,"description":"By year"},
                    {"label":"Map"}
                ]},
                {"question":"Notes?", "options":[]}
             ]}
        ]});
        let text = decisions(&snapshot, "qiushi");
        assert!(text.contains("1. Language?\nEnglish · French"));
        assert!(text.contains("2. Figures? (select any)\nTrend (recommended) — By year · Map"));
        assert!(text.contains("3. Notes?"));
        assert!(text.contains("qiushi session answer d1"));
        assert_eq!(text.matches("qiushi session answer").count(), 1);
        assert!(!text.contains("Earlier question"));
        assert!(!text.contains("plot_1"));
    }

    #[test]
    fn choices_reveal_values_only_for_indistinguishable_options_in_the_same_question() {
        let decision = json!({"question":"Select spectra", "questions":[
            {"question":"Band?", "options":[
                {"label":"Spectrum", "description":"Nominal", "value":"uv-1"},
                {"label":"Spectrum", "description":"Nominal", "value":"ir-2", "recommended":true},
                {"label":"Spectrum", "description":"Corrected", "value":"calibrated"}
            ]},
            {"question":"Overlay?", "options":[
                {"label":"Spectrum", "description":"Nominal", "value":"overlay"},
                "None"
            ]}
        ]});
        let text = decision_prompt(&decision);
        assert!(text.contains("Spectrum [uv-1]"));
        assert!(text.contains("Spectrum [ir-2] (recommended)"));
        assert!(text.contains("Spectrum — Corrected"));
        assert!(text.contains("Overlay?\nSpectrum — Nominal · None"));
        assert!(!text.contains("overlay") && !text.contains("calibrated"));
    }

    #[test]
    fn question_history_marks_only_the_recorded_selection_for_each_question() {
        let options = json!(["Spectrum", {"label":"Spectrum", "value":"ir"}]);
        let mut decision = json!({
            "question":"Compare", "actor":"Agent1", "message_id":"m", "status":"resolved",
            "questions":[
                {"id":"left","question":"Left?", "options":options},
                {"id":"right","question":"Right?", "options":options}
            ],
            "answers":[
                {"question_id":"right","selected_options":["Spectrum"]},
                {"question_id":"left","selected_options":["ir"]}
            ]
        });
        let message = json!({"actor":"Agent1","id":"m","kind":"decision_request",
            "content":[{"type":"text","text":"Compare"}]});
        let history = history_message(&message, &json!([decision]));
        assert!(history.contains("Left?\nSpectrum · Spectrum [ir] (selected)"));
        assert!(history.contains("Right?\nSpectrum (selected) · Spectrum [ir]"));
        decision["answers"] = Value::Null;
        decision["answer"] = json!("ir");
        assert!(!history_message(&message, &json!([decision])).contains("(selected)"));
    }

    #[test]
    fn flat_and_single_grouped_decisions_show_the_question_once() {
        let flat = json!({"question":"Plot?", "options":["Yes","No"]});
        let grouped = json!({"question":"Plot?", "questions":[flat]});
        assert_eq!(decision_prompt(&flat), "Plot?\nYes · No");
        assert_eq!(decision_prompt(&grouped), decision_prompt(&flat));
    }

    #[test]
    fn session_list_and_detail_share_execution_facts_without_changing_lifecycle() {
        let mut session = json!({"id":"research", "goal":"Study the model", "status":"running",
            "execution_control":{"state":"running","revision":0,"interruption":null},
            "main_run":{"status":"waiting","kind":"core","waiting_reason":"external_tools","error":null,"delivery_error":null}});
        assert!(status(&session).contains("Waiting for tool result"));
        assert!(sessions(&json!([session.clone()]), "").contains("Waiting for tool result"));
        session["main_run"]["status"] = json!("running");
        assert!(status(&session).contains("Waiting for tool result"));
        assert!(sessions(&json!([session.clone()]), "").contains("Waiting for tool result"));
        session["main_run"]["status"] = json!("waiting");
        session["execution_control"]["interruption"] = json!({"code":"process_restart"});
        assert!(status(&session).contains("Research interrupted"));
        session["execution_control"]["interruption"] = Value::Null;
        session["control"] =
            json!({"action":"resume","status":"rejected","error":"Control changed"});
        assert_eq!(status_label(&session), "Waiting for tool result");
        assert!(status(&session).contains("Control request failed: Control changed"));
        session["control"]["status"] = json!("pending");
        assert!(status(&session).contains("Continuation requested"));
        session["control"] = Value::Null;
        session["main_run"]["status"] = json!("paused");
        assert!(status(&session).contains("Main is paused"));
        session["main_run"]["error"] = json!({"message":"Previous provider error"});
        assert_eq!(status_label(&session), "Research needs attention");
        session["main_run"]["status"] = json!("waiting");
        session["main_run"]["waiting_reason"] = json!("model_recovery");
        assert_eq!(status_label(&session), "Waiting for model recovery");
        session["main_run"] = Value::Null;
        assert!(status(&session).contains("Preparing research"));
        session["execution_control"] = Value::Null;
        assert!(status(&session).contains("Execution status unavailable"));
        assert_eq!(session["status"], "running");
        session["status"] = json!("paused");
        assert_eq!(status_label(&session), "Execution status unavailable");
        assert!(status(&json!({"status":"completed"})).contains("Research complete"));
        assert_eq!(
            status_label(&json!({"status":"unrecognized"})),
            "Unknown status"
        );
    }
}
