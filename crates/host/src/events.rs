use crate::{
    error::{blocking, ApiError},
    Host,
};
use axum::{
    extract::{Path, Query, State},
    http::HeaderMap,
    response::{
        sse::{Event, KeepAlive, Sse},
        IntoResponse,
    },
};
use serde::Deserialize;
use std::{convert::Infallible, time::Duration};

#[derive(Deserialize)]
pub struct EventQuery {
    after: Option<u64>,
    #[serde(default = "follow_default")]
    follow: bool,
}
fn follow_default() -> bool {
    true
}

pub async fn stream(
    State(host): State<Host>,
    Path(id): Path<String>,
    Query(query): Query<EventQuery>,
    headers: HeaderMap,
) -> Result<impl IntoResponse, ApiError> {
    let mut cursor = match headers.get("last-event-id") {
        Some(value) => value
            .to_str()
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .ok_or_else(|| ApiError::invalid("Last-Event-ID must be an unsigned event sequence"))?,
        None => query.after.unwrap_or(0),
    };
    let h = host.harness.clone();
    let check_id = id.clone();
    let last_seq = blocking(move || h.event_cursor(&check_id)).await?;
    if cursor > last_seq {
        return Err(ApiError::invalid("event cursor is ahead of this Run"));
    }
    let notify = host.harness.event_notify_for(&id)?;
    let mut shutdown = host.shutdown.subscribe();
    let stream = async_stream::stream! {
        loop {
            if *shutdown.borrow() || (!query.follow && cursor >= last_seq) { break; }
            // Subscribe before reading. SQLite is authoritative; a notification
            // only wakes readers and may combine several committed events.
            let changed = notify.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let harness = host.harness.clone(); let run_id = id.clone();
            // A history request has a fixed end even while this Run keeps
            // producing events. The next request resumes from that same cursor.
            let count = if query.follow { 128 } else { (last_seq - cursor).min(128) as usize };
            let batch = blocking(move || {
                // Created/message/tool events may contain large native data.
                // Encode alongside the bounded read, off the HTTP workers.
                harness.read_events_bounded(&run_id, cursor, count, 1024 * 1024).map(|events| events.into_iter().map(|event| {
                    let seq = event.seq;
                    let frame = Event::default().id(seq.to_string())
                        .event(event.kind.as_str()).json_data(event)
                        .expect("RunEvent is JSON serializable");
                    (seq, frame)
                }).collect::<Vec<_>>())
            }).await;
            match batch {
                Ok(events) if !events.is_empty() => {
                    for (seq, frame) in events {
                        cursor = seq;
                        yield Ok::<_, Infallible>(frame);
                    }
                }
                Ok(_) if !query.follow => break,
                Ok(_) => {
                    tokio::select! {
                        _ = &mut changed => {},
                        _ = shutdown.changed() => {},
                        _ = tokio::time::sleep(Duration::from_secs(15)) => {},
                    }
                }
                Err(error) => {
                    yield Ok(Event::default().event("stream_error").json_data(error.1)
                        .expect("ErrorInfo is JSON serializable"));
                    break;
                }
            }
        }
    };
    Ok(Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(15))))
}
