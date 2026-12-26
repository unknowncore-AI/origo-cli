use super::super::{decision_by_id, decision_id, QuestionAnswer};
use super::{display, field, json, Pending, Result, Value};

/// One unsent answer group. Opening the form fixes the order used for numeric choices.
pub(super) struct Form {
    id: String,
    reference: String,
    questions: Vec<Value>,
    answers: Vec<Value>,
}

fn options(question: &Value) -> &[Value] {
    question["options"].as_array().map_or(&[], Vec::as_slice)
}

fn parse(question: &Value, line: &str) -> Result<QuestionAnswer> {
    let items = options(question);
    let mut selected = Vec::new();
    let text = if items.is_empty() {
        if line.starts_with("//") {
            &line[1..]
        } else {
            line
        }
    } else {
        let (numbers, note) = line.split_once(':').unwrap_or((line, ""));
        if numbers.trim() != "0" {
            for input in numbers.split(',') {
                let option = input
                    .trim()
                    .parse::<usize>()
                    .ok()
                    .and_then(|n| n.checked_sub(1))
                    .and_then(|i| items.get(i))
                    .ok_or("Use the displayed number, or 0: your own answer.")?;
                let value = display::choice_value(option).to_owned();
                if selected.contains(&value) {
                    return Err("Use each option only once.".into());
                }
                if !selected.is_empty() && question["multiple"] != true {
                    return Err("Choose one option for this part.".into());
                }
                selected.push(value);
            }
        }
        note.trim_start()
    };
    if selected.is_empty() && text.trim().is_empty() {
        return Err("Enter a selection or an answer.".into());
    }
    Ok(QuestionAnswer {
        question_id: field(question, "id").into(),
        selected_options: selected,
        text: text.into(),
    })
}

pub(super) fn summary(answers: &[Value]) -> String {
    let lines: Vec<_> = answers
        .iter()
        .map(|answer| {
            let mut line = format!("{} —", field(answer, "question_id"));
            if answer["selected_options"].is_array() {
                line.push_str(&format!(" selected {}", answer["selected_options"]));
            }
            let note = field(answer, "text");
            if !note.is_empty() {
                line.push_str(&format!(" text: {note}"));
            }
            line
        })
        .collect();
    display::plain(&lines.join("\n"))
}

impl Form {
    pub(super) fn open(decisions: &Value, reference: &str) -> Result<Self> {
        let id = decision_id(decisions, reference)?;
        let item = decision_by_id(decisions, id).ok_or("Unknown question.")?;
        if !matches!(field(item, "status"), "pending" | "open") {
            return Err("This question is already closed.".into());
        }
        let questions = item["questions"]
            .as_array()
            .filter(|qs| !qs.is_empty())
            .ok_or("This question takes a plain /answer reply.")?;
        Ok(Self {
            id: id.into(),
            reference: display::question_ref(item),
            questions: questions.clone(),
            answers: Vec::new(),
        })
    }

    pub(super) fn hint(&self) -> &'static str {
        match self.questions.get(self.answers.len()) {
            None => "/send to confirm",
            Some(q) if options(q).is_empty() => "Type your answer",
            Some(q) if q["multiple"] == true => "Numbers, or 0: your answer",
            _ => "One number, or 0: your answer",
        }
    }

    pub(super) fn prompt(&self) -> String {
        let index = self.answers.len();
        let Some(q) = self.questions.get(index) else {
            return format!(
                "Review #{}\n{}\n/send to submit · /back to edit · /cancel to discard",
                self.reference,
                summary(&self.answers)
            );
        };
        let mut lines = vec![format!(
            "#{} · {}/{}  {}",
            self.reference,
            index + 1,
            self.questions.len(),
            field(q, "question")
        )];
        for (i, item) in options(q).iter().enumerate() {
            let mut line = format!("{}) ", i + 1);
            display::append_choice(&mut line, item, true, &[]);
            lines.push(line);
        }
        lines.push(
            if options(q).is_empty() {
                "Enter your answer."
            } else if q["multiple"] == true {
                "Enter numbers separated by commas. Add : note or use 0: your own answer."
            } else {
                "Enter one number. Add : note or use 0: your own answer."
            }
            .into(),
        );
        lines.push("/back to edit · /cancel to discard".into());
        display::plain(&lines.join("\n"))
    }

    pub(super) fn input(&mut self, decisions: &Value, line: &str) -> Result<Option<Pending>> {
        if line == "/back" {
            self.answers.pop().ok_or("Already at the first part.")?;
        } else if line == "/send" {
            if self.answers.len() != self.questions.len() {
                return Err("Answer every part before sending.".into());
            }
            let item =
                decision_by_id(decisions, &self.id).ok_or("Question no longer available.")?;
            if !matches!(field(item, "status"), "open" | "pending")
                || item["questions"].as_array() != Some(&self.questions)
            {
                return Err(
                    "This question changed or closed. Discard the draft and check /decisions."
                        .into(),
                );
            }
            return Ok(Some(Pending::new(
                &["decisions", &self.id, "resolve"],
                json!({"answers":self.answers}),
            )));
        } else {
            if line.starts_with('/') && !line.starts_with("//") {
                return Err("Use /back, /send or /cancel. Start literal commands with //.".into());
            }
            let q = self
                .questions
                .get(self.answers.len())
                .ok_or("Use /send, /back or /cancel.")?;
            self.answers.push(json!(parse(q, line)?));
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn questions() -> Value {
        json!([{"id":"pair", "active_number":4, "status":"pending", "questions":[
            {"id":"spectrum","question":"Select a channel","options":[
                {"label":"Band","value":"a","recommended":true},
                {"label":"Band","value":"b"}]},
            {"id":"storage","question":"Save which outputs?","options":["txt","csv"],"multiple":true}
        ]}])
    }

    #[test]
    fn numeric_entries_are_local_until_the_user_confirms_the_whole_group() {
        let decisions = questions();
        let mut form = Form::open(&decisions, "4").unwrap();
        assert!(form.prompt().contains("Band [a] (recommended)"));
        assert!(form.prompt().contains("Band [b]"));
        for bad in ["0", "1,2", "/send"] {
            assert!(form.input(&decisions, bad).is_err());
        }
        assert!(form.input(&decisions, "1").unwrap().is_none());
        assert!(form.input(&decisions, "/back").unwrap().is_none());
        assert!(form.input(&decisions, "2: raw counts").unwrap().is_none());
        assert!(form.input(&decisions, "2,2").is_err());
        assert!(form.input(&decisions, "2,1").unwrap().is_none());
        assert!(form.prompt().contains("/send"));
        let request = form.input(&decisions, "/send").unwrap().unwrap();
        let answers = json!([{"question_id":"spectrum","selected_options":["b"],"text":"raw counts"},
                           {"question_id":"storage","selected_options":["csv","txt"]}]);
        assert_eq!(request.answer_id(), Some("pair"));
        assert_eq!(request.body["answers"], answers);
        assert!(request.preview(&decisions).contains("raw counts"));
        let file: Vec<QuestionAnswer> = serde_json::from_value(answers).unwrap();
        assert_eq!(json!(file), request.body["answers"]);
    }

    #[test]
    fn typed_answers_stay_text_and_cannot_be_reassigned_to_a_replacement() {
        let mut decisions = questions();
        let mut form = Form::open(&decisions, "pair").unwrap();
        form.input(&decisions, "0: a").unwrap();
        form.input(&decisions, "0: decide later").unwrap();
        assert_eq!(
            form.answers[0],
            json!({"question_id":"spectrum","text":"a"})
        );
        decisions[0]["id"] = json!("different");
        assert!(form.input(&decisions, "/send").is_err());
        assert!(serde_json::from_value::<QuestionAnswer>(
            json!({"question_id":"spectrum","selected_option":"a","text":"notes"})
        )
        .is_err());
    }
}
