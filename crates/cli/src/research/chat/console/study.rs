use super::super::{display, field, Value};
use super::{clip, paint, Tone, View};
use std::cell::{Ref, RefCell};

/// Keep only the parts of a workspace snapshot visible in the study panel.
#[derive(Default)]
pub(super) struct Study {
    pub(super) answer_id: Option<String>,
    lines: Vec<(Tone, String, usize)>,
    rendered: RefCell<(usize, Vec<String>)>,
}

impl Study {
    pub(super) fn new(snapshot: &Value) -> Self {
        let mut study = Self::default();
        study.update(snapshot);
        study
    }

    fn section(&mut self, title: impl Into<String>) {
        if !self.lines.is_empty() {
            self.lines.push((Tone::Normal, String::new(), 1));
        }
        self.lines.push((Tone::Title, title.into(), 1));
    }

    fn excerpt(&mut self, text: &str, lines: usize) {
        let first = text
            .lines()
            .map(str::trim)
            .find(|s| !s.is_empty() && !s.starts_with('#'))
            .unwrap_or_else(|| text.trim().trim_start_matches('#').trim());
        let first = first.trim_start_matches("- ").trim_matches('*');
        if !first.is_empty() {
            self.lines.push((Tone::Normal, clip(first, 512), lines));
        }
    }

    pub(super) fn update(&mut self, snapshot: &Value) {
        self.lines.clear();
        self.rendered.get_mut().1.clear();

        let pending: Vec<_> = display::pending_decisions(snapshot).collect();
        self.answer_id = match pending.as_slice() {
            [only] => Some(display::question_ref(only)).filter(|id| !id.is_empty()),
            _ => None,
        };
        for (status, title) in [
            ("pending", "Awaiting your answer"),
            ("open", "Optional feedback"),
        ] {
            let mut questions = pending
                .iter()
                .copied()
                .filter(|d| d["status"] == status)
                .peekable();
            if questions.peek().is_none() {
                continue;
            }
            self.section(title);
            for decision in questions {
                let mut question = display::decision_prompt(decision);
                if let Some(number) = decision["active_number"].as_u64() {
                    question = format!("#{number} · {question}");
                }
                self.lines.push((Tone::Normal, question, usize::MAX));
            }
            let hint = if self.answer_id.is_some() {
                "/answer + Tab"
            } else {
                "/decisions"
            };
            self.lines.push((Tone::Star, hint.into(), 1));
        }

        let goal = field(snapshot, "goal").trim();
        if !goal.is_empty() {
            let original = field(snapshot, "original_goal").trim();
            if !original.is_empty() && original != goal {
                self.section("Current objective");
                self.excerpt(goal, 3);
                self.section("Original objective");
                self.excerpt(original, 3);
            } else {
                self.section("Objective");
                self.excerpt(goal, 3);
            }
        }

        self.activity(snapshot);
        self.steps(snapshot);
        let model = field(&snapshot["model"], "model");
        let tokens = display::token_usage(snapshot);
        if !model.is_empty() || tokens.is_some() {
            self.section(if model.is_empty() { "Usage" } else { "Model" });
            if !model.is_empty() {
                self.lines.push((Tone::Normal, model.to_owned(), 1));
            }
            if let Some(text) = tokens {
                self.lines.push((Tone::Muted, text, usize::MAX));
            }
        }
    }

    fn activity(&mut self, snapshot: &Value) {
        let main = &snapshot["main_run"];
        let runs = items(&snapshot["runs"]);
        let active = runs
            .iter()
            .chain(
                std::iter::once(main)
                    .filter(|_| main.is_object() && !runs.iter().any(|r| r["id"] == main["id"])),
            )
            .filter(|r| {
                matches!(
                    field(r, "status"),
                    "running" | "ready" | "pending_create" | "waiting" | "paused" | "cancelling"
                )
            });
        for (i, run) in active.enumerate() {
            if i == 0 {
                self.section("Active work");
            }
            let actor = display::actor(field(run, "actor"));
            let status = match (field(run, "status"), field(run, "waiting_reason")) {
                ("waiting", "model_queue") => "model queued".into(),
                ("waiting", "human") => "waiting for you".into(),
                ("waiting", "external_tools" | "tools" | "tool") => "waiting for tools".into(),
                ("waiting", reason) if !reason.is_empty() => {
                    format!("waiting · {}", reason.replace('_', " "))
                }
                ("pending_create", _) => "starting".into(),
                (state, _) => state.to_owned(),
            };
            self.lines
                .push((Tone::Accent, format!("{actor} · {status}"), 1));
            self.excerpt(field(run, "title"), 2);
        }
    }

    fn steps(&mut self, snapshot: &Value) {
        let budget = &snapshot["budget"];
        let steps = items(&snapshot["steps"]);
        let limit = budget["max_steps"]
            .as_u64()
            .or_else(|| snapshot["max_steps"].as_u64());
        if steps.is_empty() && !budget["steps_used"].is_number() {
            if let Some(now) = snapshot["main_run"]["step_number"].as_u64() {
                self.section(match limit {
                    Some(max) => format!("Step {now} / {max}"),
                    None => format!("Step {now}"),
                });
            }
            return;
        }
        let used = budget["steps_used"].as_u64().unwrap_or(steps.len() as u64);
        self.section(match limit {
            Some(max) => format!("Steps   {used} / {max} used"),
            None => format!("Steps   {used} used"),
        });
        let messages = items(&snapshot["conversation"]);
        for step in steps.iter().rev().take(8) {
            let (tone, mark) = match field(step, "status") {
                "committed" => (Tone::Accent, "✓"),
                "needs_attention" | "failed" => (Tone::Star, "!"),
                "cancelled" => (Tone::Muted, "×"),
                _ => (Tone::Muted, "·"),
            };
            let actor = display::actor(field(step, "role"));
            let mut label = format!("{mark} {}  {actor}", step["ordinal"]);
            if let Some(phase) = step["phase"].as_str().filter(|s| !s.is_empty()) {
                label.push_str(&format!(" · {phase}"));
            }
            self.lines.push((tone, label, 1));
            if let Some(text) = step_text(step, messages) {
                self.excerpt(text, 2);
            }
        }
    }

    fn layout(&self, width: usize) -> Ref<'_, Vec<String>> {
        let mut cache = self.rendered.borrow_mut();
        if cache.0 != width || cache.1.is_empty() {
            let rows = &mut cache.1;
            rows.clear();
            for (tone, text, count) in &self.lines {
                if *count == 1 || width < 2 {
                    rows.push(paint(*tone, clip(text, width)));
                    continue;
                }
                let indent = if *count == 2 && width > 12 { "  " } else { "" };
                let cols = width - indent.len();
                let chars: Vec<_> = text.chars().collect();
                let mut view = View::default();
                view.layout(&chars, 0, cols, *count);
                for (i, range) in view.rows.iter().take(*count).enumerate() {
                    let end = if i + 1 == *count {
                        chars.len()
                    } else {
                        range.end
                    };
                    let line: String = chars[range.start..end].iter().collect();
                    rows.push(format!("{indent}{}", clip(line.trim(), cols)));
                }
            }
            cache.0 = width;
        }
        drop(cache);
        Ref::map(self.rendered.borrow(), |cache| &cache.1)
    }

    pub(super) fn height(&self, width: usize) -> usize {
        self.layout(width).len()
    }

    pub(super) fn rows(&self, width: usize, height: usize, offset: usize) -> Vec<String> {
        self.layout(width)
            .iter()
            .skip(offset)
            .take(height)
            .cloned()
            .collect()
    }
}

fn items(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

fn step_text<'a>(step: &'a Value, messages: &'a [Value]) -> Option<&'a str> {
    if let Some(title) = step["title"].as_str().filter(|s| !s.is_empty()) {
        return Some(title);
    }
    // Spirit can publish another message for the same step. Prefer the author's own text.
    messages
        .iter()
        .rev()
        .filter(|m| m["kind"] != "decision_request")
        .filter(|m| {
            if let Some(actor) = m["actor"].as_str().filter(|s| !s.is_empty()) {
                if actor != field(step, "role") {
                    return false;
                }
            }
            (step["run_id"].is_string() && m["source_run_id"] == step["run_id"])
                || (step["id"].is_string()
                    && m["step_id"] == step["id"]
                    && step["role"].is_string()
                    && m["actor"] == step["role"])
        })
        .flat_map(|m| items(&m["content"]))
        .find_map(|block| {
            block["text"]
                .as_str()
                .filter(|s| block["type"] == "text" && !s.trim().is_empty())
        })
}

#[test]
fn study_wraps_pending_decision_choices_without_losing_the_last_choice() {
    let snapshot = serde_json::json!({"decisions":[
        {"status":"pending","question":"Scope","questions":[
            {"question":"Language?", "options":["English","French"]},
            {"question":"Plots?", "options":["Temperature","Pressure","Volume","Time","Other"]}
        ]}
    ]});
    let study = Study::new(&snapshot);
    for width in [14, 36] {
        let rows = study.rows(width, study.height(width), 0).join("\n");
        for part in ["Language?", "French", "Plots?", "Other", "/decisions"] {
            assert!(rows.contains(part), "{rows}");
        }
    }
}

#[test]
fn answer_completion_tracks_only_a_single_pending_decision() {
    use serde_json::json;
    let mut snapshot = json!({"decisions":[
        {"id":"first", "status":"pending"},
        {"id":"second", "status":"pending"}
    ]});
    let mut study = Study::new(&snapshot);
    assert!(study.answer_id.is_none());
    snapshot["decisions"][0]["status"] = json!("resolved");
    study.update(&snapshot);
    assert_eq!(study.answer_id.as_deref(), Some("second"));
    snapshot["decisions"][1]["status"] = json!("resolved");
    study.update(&snapshot);
    assert!(study.answer_id.is_none());
}

#[test]
fn answer_completion_keeps_the_optional_number_when_promoted() {
    use serde_json::json;
    let mut snapshot = json!({"decisions":[
        {"id":"opaque", "active_number":7, "status":"open", "question":"Why?"}
    ]});
    let mut study = Study::new(&snapshot);
    assert_eq!(study.answer_id.as_deref(), Some("7"));
    assert!(study
        .rows(45, 8, 0)
        .join("\n")
        .contains("Optional feedback"));
    snapshot["decisions"][0]["status"] = json!("pending");
    study.update(&snapshot);
    assert_eq!(study.answer_id.as_deref(), Some("7"));
    assert!(study
        .rows(45, 8, 0)
        .join("\n")
        .contains("Awaiting your answer"));
}

#[test]
fn study_distinguishes_revised_goals_and_keeps_the_core_authors_own_summary() {
    let snapshot = serde_json::json!({
        "original_goal":"Find a mechanism.", "goal":"Find a broadband mechanism.",
        "steps":[{"id":"s","ordinal":4,"role":"Agent4","run_id":"four"}],
        "conversation":[
            {"step_id":"s","actor":"Agent4","content":[{"type":"text","text":"A narrow peak."}]},
            {"step_id":"s","actor":"SessionSpirit","source_run_id":"four",
             "content":[{"type":"text","text":"Test a second band."}]}
        ]
    });
    let study = Study::new(&snapshot);
    let lines = study.rows(44, 30, 0).join("\n");
    for part in [
        "Current objective",
        "Original objective",
        "Find a mechanism.",
        "Find a broadband mechanism.",
        "Preceptor",
        "A narrow peak.",
    ] {
        assert!(lines.contains(part), "{lines}");
    }
    assert!(!lines.contains("Test a second band."));
}
