//! Ordered command delivery, independent of terminal editing and observation.
use super::super::{field, reply};
use super::{Outbox, Pending, ResearchApi, Value};
use std::{
    sync::{mpsc, Arc},
    thread,
};

pub(super) enum Action {
    Send(Pending),
    Inspect(super::views::View, Arc<Value>),
    Retry(Option<Pending>),
}

pub(super) enum Completion {
    Sent(Pending, Value),
    Rejected(String),
    Failed(Pending, String),
    Text(String),
}

pub(super) struct Actions {
    sender: mpsc::Sender<Action>,
    pub receiver: mpsc::Receiver<Completion>,
    pub outstanding: usize,
    outbox: Outbox,
}

impl Actions {
    pub fn start(api: ResearchApi, session: String, outbox: Outbox) -> Self {
        let (sender, actions) = mpsc::channel();
        let (results, receiver) = mpsc::channel();
        let delivered = outbox.clone();
        thread::spawn(move || {
            while let Ok(action) = actions.recv() {
                let result = match action {
                    Action::Inspect(view, decisions) => Completion::Text(
                        view.read(&api, &session, &decisions)
                            .unwrap_or_else(|error| error.to_string()),
                    ),
                    Action::Send(request) => send(&api, &delivered, request),
                    Action::Retry(previous) => {
                        let request = if let Some(previous) = previous {
                            api.session(&session).and_then(|snapshot| {
                                if reply::current(&snapshot).map(|run| field(run, "id"))
                                    == previous.reply.as_deref()
                                {
                                    Ok(previous)
                                } else {
                                    Err("The active reply changed. /retry-send retrieves the previous command's result; it does not retry another reply.".into())
                                }
                            })
                        } else {
                            Pending::retry_reply(&api, &session)
                        };
                        match request {
                            Ok(request) => send(&api, &delivered, request),
                            Err(error) => Completion::Text(error.to_string()),
                        }
                    }
                };
                if results.send(result).is_err() {
                    break;
                }
            }
        });
        Self {
            sender,
            receiver,
            outstanding: 0,
            outbox,
        }
    }

    pub fn submit(&mut self, action: Action) -> super::Result<()> {
        if let Action::Send(request) = &action {
            self.outbox.retain(request)?;
        }
        self.sender
            .send(action)
            .map_err(|_| "Conversation command delivery stopped")?;
        self.outstanding += 1;
        Ok(())
    }
}

fn send(api: &ResearchApi, outbox: &Outbox, request: Pending) -> Completion {
    if let Err(error) = outbox.retain(&request) {
        return Completion::Failed(
            request,
            format!("Could not retain the unsent command: {error}"),
        );
    }
    match request.send(api) {
        Ok(value) => match outbox.acknowledge(&request) {
            Ok(()) => Completion::Sent(request, value),
            Err(error) => Completion::Failed(request, format!("The server accepted this command; its local copy could not be cleared: {error}")),
        },
        Err(error) => {
            let Some(failure) = error.downcast_ref::<crate::ApiFailure>() else {
                return Completion::Failed(request, error.to_string());
            };
            let mut text = match failure.status {
                reqwest::StatusCode::BAD_REQUEST
                    if request.answer_id().is_some()
                        && failure.code.as_deref() == Some("invalid_request") =>
                {
                    failure.to_string()
                }
                reqwest::StatusCode::CONFLICT if request.reply.is_some() => {
                    format!("{failure}\nThe reply state changed. /retry reads the current state again.")
                }
                _ => return Completion::Failed(request, error.to_string()),
            };
            if let Err(error) = outbox.acknowledge(&request) {
                text.push_str(&format!("\nCould not clear the rejected command: {error}"));
            }
            Completion::Rejected(text)
        },
    }
}
