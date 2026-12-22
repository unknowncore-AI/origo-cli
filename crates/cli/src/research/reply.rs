//! Current-reply presentation and recovery over the shared Host protocol.
use super::{checked, display, endpoint, field, ResearchApi, Result, Value};
use std::time::Duration;

pub(super) fn active_main(run: &Value) -> bool {
    matches!(
        field(run, "actor"),
        "Agent1" | "Agent2" | "Agent3" | "Agent4" | "SessionSpirit"
    ) && matches!(
        field(run, "kind"),
        "core" | "spirit" | "dialogue" | "branch"
    ) && !matches!(field(run, "status"), "completed" | "cancelled" | "failed")
}

pub(super) fn current(session: &Value) -> Option<&Value> {
    session["runs"].as_array()?.iter().rev().find(|run| active_main(run))
}

fn model_wait(run: &Value) -> bool {
    field(run, "status") == "waiting"
        && matches!(
            field(run, "waiting_reason"),
            "model_error"
                | "model_recovery"
                | "provider_unavailable"
                | "model_limit"
                | "output_limit"
                | "configuration"
        )
}

impl ResearchApi {
    pub(super) fn reply_url(&self, run: &str, tail: &[&str]) -> Result<reqwest::Url> {
        let mut path = vec!["runs", run];
        path.extend_from_slice(tail);
        if let Some(route) = &self.shared {
            route.endpoint(&self.base, &path)
        } else {
            path.insert(0, "v1");
            endpoint(&self.base, &path)
        }
    }

    pub(super) fn reply_request(
        &self,
        run: &str,
        tail: &[&str],
        body: Option<&Value>,
    ) -> Result<Value> {
        let url = self.reply_url(run, tail)?;
        let request = match body {
            Some(body) => self.client.post(url).json(body),
            None => self.client.get(url),
        };
        Ok(checked(request.timeout(Duration::from_secs(30)).send()?)?.json()?)
    }

    pub(super) fn reply_to_retry(&self, session: &str) -> Result<(String, u64)> {
        let session = self.session(session)?;
        if field(&session, "status") == "paused" || !session["deleted_at"].is_null() {
            return Err(
                "This conversation is paused or in the trash; its current reply was not resumed."
                    .into(),
            );
        }
        let run = current(&session).ok_or("No current reply is waiting to be retried.")?;
        let id = field(run, "id");
        let state = self.reply_request(id, &["state"], None)?;
        if !model_wait(&state) {
            return Err("The current reply is not waiting for a model retry. Use /status to read its current state.".into());
        }
        Ok((id.to_owned(), super::number(&state, "revision")?))
    }

    pub(super) fn conversation_status(&self, session: &Value) -> String {
        let mut text = display::status(session);
        let Some(meta) = current(session) else {
            return text;
        };
        match field(session, "status") {
            "waiting_for_model" => (),
            "needs_attention" if model_wait(meta) => (),
            _ => return text,
        }
        match self.reply_request(field(meta, "id"), &["state"], None) {
            Ok(run) if model_wait(&run) => {
                let error = &run["error"];
                let reason = match field(error, "code") {
                    "output_limit" => "The model reached its single-response output limit; the saved partial response can continue.",
                    "timeout" => "The model request timed out.",
                    "quota_exhausted" => "The model provider reported exhausted credits or quota.",
                    "authentication" => "The model provider rejected the credentials.",
                    "configuration_incomplete" => "The model connection is incomplete.",
                    "rate_limited" => "The model provider is rate limiting requests.",
                    "service_unavailable" => "The model provider is temporarily unavailable.",
                    "network" => "The connection to the model provider failed.",
                    "stream_interrupted" => "The model reply stream was interrupted.",
                    _ => "The current reply is waiting for the model.",
                };
                text.push_str(&format!("\n{reason}"));
                if !field(error, "message").is_empty() {
                    text.push_str(&format!("\n{}", display::plain(field(error, "message"))));
                }
                text.push_str("\nUse /retry in chat to retry this reply; completed messages and tool results stay in place.");
            }
            Ok(_) => {
                text.push_str("\nThe reply state has changed; conversation updates will follow.")
            }
            Err(error) => text.push_str(&format!(
                "\nCould not read the current reply: {}",
                display::plain(&error.to_string())
            )),
        }
        text
    }
}

pub(super) fn observation_error(error: &(dyn std::error::Error + 'static)) -> String {
    let heading = match error.downcast_ref::<reqwest::Error>() {
        Some(error) if error.is_connect() => "Cannot connect to the research service",
        Some(error) if error.is_timeout() => "The conversation update request timed out",
        _ => "Could not update this conversation",
    };
    format!("{heading}: {error}\nExisting conversation and reading position are retained.")
}
