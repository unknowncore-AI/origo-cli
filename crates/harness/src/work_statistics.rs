//! Read-only work boundaries from the native event and physical-attempt ledgers.
//! Running-state time includes model and tool work; it is not CPU time.
use std::collections::{HashMap, HashSet};

use aros_protocol::{MessageWorkStatistics, RunWorkEntry, RunWorkStatistics};
use aros_storage::{Connection, Sql};
use chrono::{DateTime, FixedOffset};

use crate::Result;

#[cfg(test)]
mod tests;

const RUNS: Sql<'static> = Sql::new(
    "work_run_ids",
    "SELECT run_id FROM runs WHERE run_id IN (SELECT value FROM json_each(?1))",
    "SELECT run_id FROM runs WHERE run_id IN (SELECT jsonb_array_elements_text($1::jsonb))",
);

const EVENTS: Sql<'static> = Sql::new("run_work_events",
    "SELECT run_id,json_extract(event,'$.kind'),json_extract(event,'$.occurred_at'),json_extract(event,'$.data.status'),json_extract(event,'$.data.message.message_id'),json_extract(event,'$.data.turn_id'),json_extract(event,'$.data.attempt_id'),json_extract(event,'$.data.import_source') IS NOT NULL FROM events WHERE run_id IN (SELECT value FROM json_each(?1)) AND json_extract(event,'$.kind') IN ('created','status_changed','completed','failed','turn_started','message_added') AND (json_extract(event,'$.kind')!='message_added' OR (json_extract(event,'$.data.message.role')='assistant' AND json_extract(event,'$.data.turn_id') IS NOT NULL)) ORDER BY run_id,seq",
    "SELECT run_id,index_data::jsonb->>'kind',index_data::jsonb->>'occurred_at',index_data::jsonb#>>'{data,status}',index_data::jsonb#>>'{data,message,message_id}',index_data::jsonb#>>'{data,turn_id}',index_data::jsonb#>>'{data,attempt_id}',index_data::jsonb#>'{data,import_source}' IS NOT NULL FROM events WHERE run_id IN (SELECT jsonb_array_elements_text($1::jsonb)) AND index_data::jsonb->>'kind' IN ('created','status_changed','completed','failed','turn_started','message_added') AND (index_data::jsonb->>'kind'!='message_added' OR (index_data::jsonb#>>'{data,message,role}'='assistant' AND index_data::jsonb#>>'{data,turn_id}' IS NOT NULL)) ORDER BY run_id,seq");

const ATTEMPTS: Sql<'static> = Sql::new("run_work_attempts",
    "SELECT t.run_id,t.turn_id,a.attempt_id,a.status,u.input_tokens,u.output_tokens,u.total_tokens FROM turns t JOIN model_attempts a ON a.turn_id=t.turn_id LEFT JOIN attempt_usage u ON u.attempt_id=a.attempt_id WHERE t.run_id IN (SELECT value FROM json_each(?1)) ORDER BY t.run_id,t.ordinal,a.rowid",
    "SELECT t.run_id,t.turn_id,a.attempt_id,a.status,u.input_tokens,u.output_tokens,u.total_tokens FROM turns t JOIN model_attempts a ON a.turn_id=t.turn_id LEFT JOIN attempt_usage u ON u.attempt_id=a.attempt_id WHERE t.run_id IN (SELECT jsonb_array_elements_text($1::jsonb)) ORDER BY t.run_id,t.ordinal,a.row_order");

struct Event {
    kind: String,
    at: String,
    status: Option<String>,
    message: Option<String>,
    turn: Option<String>,
    attempt: Option<String>,
    imported: bool,
}

#[derive(Clone, Copy, Default)]
struct Counts {
    input: u64,
    output: u64,
    total: u64,
    unknown: u64,
    in_flight: u64,
}
impl Counts {
    fn add(&mut self, status: &str, input: Option<u64>, output: Option<u64>, total: Option<u64>) {
        if status == "requesting" {
            self.in_flight += 1;
            return;
        }
        self.input = self.input.saturating_add(input.unwrap_or(0));
        self.output = self.output.saturating_add(output.unwrap_or(0));
        self.total = self.total.saturating_add(
            total.unwrap_or_else(|| input.unwrap_or(0).saturating_add(output.unwrap_or(0))),
        );
        self.unknown += u64::from(total.is_none());
    }
}

#[derive(Default)]
struct Timeline {
    known: bool,
    last_at: Option<DateTime<FixedOffset>>,
    running: bool,
    active: u64,
    started: Option<String>,
    finished: Option<String>,
    active_since: Option<String>,
}
impl Timeline {
    fn advance(&mut self, at: &str) {
        let Ok(at) = DateTime::parse_from_rfc3339(at) else {
            self.known = false;
            return;
        };
        if let Some(last) = self.last_at {
            let delta = (at - last).num_milliseconds();
            if delta < 0 {
                self.known = false;
            } else if self.running {
                self.active = self.active.saturating_add(delta as u64);
            }
        }
        self.last_at = Some(at);
    }

    fn event(&mut self, event: &Event) {
        if event.kind == "created" {
            self.known = !event.imported;
        }
        self.advance(&event.at);
        let status = match event.kind.as_str() {
            "created" => Some("ready"),
            "completed" => Some("completed"),
            "failed" => Some("failed"),
            "status_changed" => event.status.as_deref(),
            _ => None,
        };
        if let Some(status) = status {
            if status == "running" {
                if !self.running {
                    self.active_since = Some(event.at.clone());
                }
                self.started.get_or_insert_with(|| event.at.clone());
            } else {
                self.active_since = None;
            }
            self.running = status == "running";
            if matches!(status, "completed" | "cancelled" | "failed") {
                self.finished.get_or_insert_with(|| event.at.clone());
            }
        }
    }

    fn durations(&self, at: &str) -> (Option<u64>, Option<u64>) {
        if !self.known {
            return (None, None);
        }
        let elapsed = match self.started.as_deref() {
            None => Some(0),
            Some(start) => DateTime::parse_from_rfc3339(start)
                .ok()
                .zip(DateTime::parse_from_rfc3339(self.finished.as_deref().unwrap_or(at)).ok())
                .and_then(|(start, end)| (end - start).num_milliseconds().try_into().ok()),
        };
        (Some(self.active), elapsed)
    }
}

struct Attempt {
    turn: String,
    id: String,
    status: String,
    input: Option<u64>,
    output: Option<u64>,
    total: Option<u64>,
}

pub(crate) fn project_batch(
    db: &Connection,
    ids: &[String],
    as_of: &str,
) -> Result<Vec<RunWorkEntry>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let selected = serde_json::to_string(ids)?;
    let mut records: HashMap<String, (Vec<Event>, Vec<Attempt>)> = db
        .prepare(RUNS)?
        .query_map([&selected], |row| row.get::<_, String>(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?
        .into_iter()
        .map(|id| (id, (Vec::new(), Vec::new())))
        .collect();
    let mut query = db.prepare(EVENTS)?;
    let mut rows = query.query([&selected])?;
    while let Some(row) = rows.next()? {
        if let Some((events, _)) = records.get_mut(&row.get::<_, String>(0)?) {
            events.push(Event {
                kind: row.get(1)?,
                at: row.get(2)?,
                status: row.get(3)?,
                message: row.get(4)?,
                turn: row.get(5)?,
                attempt: row.get(6)?,
                imported: row.get(7)?,
            });
        }
    }
    let mut query = db.prepare(ATTEMPTS)?;
    let mut rows = query.query([&selected])?;
    while let Some(row) = rows.next()? {
        if let Some((_, attempts)) = records.get_mut(&row.get::<_, String>(0)?) {
            attempts.push(Attempt {
                turn: row.get(1)?,
                id: row.get(2)?,
                status: row.get(3)?,
                input: row.get(4)?,
                output: row.get(5)?,
                total: row.get(6)?,
            });
        }
    }
    let work: HashMap<_, _> = records
        .into_iter()
        .map(|(id, (events, attempts))| (id, project(events, attempts, as_of)))
        .collect();
    Ok(ids
        .iter()
        .filter_map(|id| {
            work.get(id).map(|work| RunWorkEntry {
                run_id: id.clone(),
                work: work.clone(),
            })
        })
        .collect())
}

fn project(events: Vec<Event>, attempts: Vec<Attempt>, as_of: &str) -> RunWorkStatistics {
    let admitted: HashSet<&str> = events
        .iter()
        .filter(|event| event.kind == "turn_started")
        .filter_map(|event| event.attempt.as_deref())
        .collect();
    let mut counts = Counts::default();
    let mut through_turn = HashMap::new();
    for attempt in attempts {
        if admitted.contains(attempt.id.as_str()) {
            counts.add(
                &attempt.status,
                attempt.input,
                attempt.output,
                attempt.total,
            );
        }
        through_turn.insert(attempt.turn, counts);
    }
    let mut timeline = Timeline::default();
    let mut messages = Vec::new();
    for event in &events {
        timeline.event(event);
        if let (Some(message), Some(turn)) = (&event.message, &event.turn) {
            if let Some(counts) = through_turn.get(turn) {
                let (active_ms, elapsed_ms) = timeline.durations(&event.at);
                messages.push(MessageWorkStatistics {
                    message_id: message.clone(),
                    occurred_at: event.at.clone(),
                    active_ms,
                    elapsed_ms,
                    known_input_tokens: counts.input,
                    known_output_tokens: counts.output,
                    known_total_tokens: counts.total,
                    unknown_attempt_count: counts.unknown,
                    in_flight_attempt_count: counts.in_flight,
                });
            }
        }
    }
    timeline.advance(as_of);
    let (active_ms, elapsed_ms) = timeline.durations(as_of);
    RunWorkStatistics {
        as_of: as_of.into(),
        started_at: timeline.known.then_some(timeline.started).flatten(),
        finished_at: timeline.known.then_some(timeline.finished).flatten(),
        active_since: timeline.known.then_some(timeline.active_since).flatten(),
        active_ms,
        elapsed_ms,
        messages,
    }
}
