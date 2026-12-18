use super::*;
use crate::store::queries;
use aros_storage::params;
use serde_json::{json, Value};

fn project(db: &Connection, run_id: &str, as_of: &str) -> Result<RunWorkStatistics> {
    Ok(project_batch(db, &[run_id.into()], as_of)?
        .pop()
        .unwrap()
        .work)
}

fn fixture() -> Connection {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(queries::BASE_SCHEMA).unwrap();
    db.execute_batch(queries::BUDGET_SCHEMA).unwrap();
    db.execute_batch(Sql::new("fixture event projection", "ALTER TABLE events ADD COLUMN index_data TEXT", "")).unwrap();
    db.execute(
        Sql::new(
            "fixture run",
            "INSERT INTO runs(run_id,snapshot) VALUES('run','{}')",
            "",
        ),
        [],
    )
    .unwrap();
    db
}

fn at(second: u64) -> String {
    format!("2026-01-01T00:00:{second:02}.000Z")
}

fn event(db: &Connection, second: u64, kind: &str, data: Value) {
    let seq: u64 = db
        .query_row(queries::NEXT_EVENT_SEQUENCE, ["run"], |row| row.get(0))
        .unwrap();
    db.execute(
        queries::INSERT_EVENT,
        params![
            "run",
            seq,
            json!({"kind":kind,"occurred_at":at(second),"data":data}).to_string(),
            json!({"kind":kind,"occurred_at":at(second),"data":data}).to_string()
        ],
    )
    .unwrap();
}

fn attempt(
    db: &Connection,
    ordinal: u64,
    id: &str,
    status: &str,
    usage: (Option<u64>, Option<u64>, Option<u64>),
    admitted_at: Option<u64>,
) {
    let turn = format!("turn-{ordinal}");
    db.execute(Sql::new("fixture turn", "INSERT OR IGNORE INTO turns(turn_id,run_id,ordinal,status,request) VALUES(?1,'run',?2,'responded','{}')", ""), params![turn,ordinal]).unwrap();
    db.execute(
        queries::INSERT_ATTEMPT,
        params![id, turn, at(admitted_at.unwrap_or(0)), "{}"],
    )
    .unwrap();
    db.execute(
        Sql::new(
            "fixture outcome",
            "UPDATE model_attempts SET status=?2 WHERE attempt_id=?1",
            "",
        ),
        params![id, status],
    )
    .unwrap();
    db.execute(Sql::new("fixture usage", "INSERT INTO attempt_usage(attempt_id,run_id,input_tokens,output_tokens,total_tokens) VALUES(?1,'run',?2,?3,?4)", ""), params![id,usage.0,usage.1,usage.2]).unwrap();
    if let Some(second) = admitted_at {
        event(
            db,
            second,
            "turn_started",
            json!({"turn_id":turn,"attempt_id":id}),
        );
    }
}

fn message(db: &Connection, second: u64, ordinal: u64, id: &str) {
    event(
        db,
        second,
        "message_added",
        json!({"turn_id":format!("turn-{ordinal}"),
        "message":{"message_id":id,"role":"assistant","content":[{"type":"text","text":"A useful result"}]}}),
    );
}

#[test]
fn running_time_excludes_waits_and_pauses_and_answers_include_physical_retries() {
    let db = fixture();
    event(&db, 0, "created", json!({}));
    event(&db, 1, "status_changed", json!({"status":"running"}));
    attempt(&db, 1, "partial", "failed", (Some(2), None, None), Some(2));
    attempt(
        &db,
        1,
        "first",
        "completed",
        (Some(5), Some(3), Some(8)),
        Some(3),
    );
    message(&db, 5, 1, "first-answer");
    event(&db, 6, "status_changed", json!({"status":"waiting"}));
    event(&db, 20, "status_changed", json!({"status":"ready"}));
    event(&db, 21, "status_changed", json!({"status":"running"}));
    attempt(
        &db,
        2,
        "second",
        "completed",
        (Some(7), Some(4), Some(11)),
        Some(22),
    );
    message(&db, 25, 2, "second-answer");
    event(&db, 26, "status_changed", json!({"status":"paused"}));
    event(&db, 40, "status_changed", json!({"status":"ready"}));
    event(&db, 41, "status_changed", json!({"status":"running"}));
    event(&db, 45, "completed", json!({}));
    // A later control/revision update is not a new end of work.
    event(&db, 55, "context_changed", json!({}));
    let work = project(&db, "run", &at(59)).unwrap();
    assert_eq!(
        (work.active_ms, work.elapsed_ms),
        (Some(14_000), Some(44_000))
    );
    assert_eq!(work.started_at, Some(at(1)));
    assert_eq!(work.finished_at, Some(at(45)));
    assert_eq!(work.active_since, None);
    assert_eq!(work.messages.len(), 2);
    let first = &work.messages[0];
    let second = &work.messages[1];
    assert_eq!(
        (first.active_ms, first.elapsed_ms),
        (Some(4_000), Some(4_000))
    );
    assert_eq!(
        (second.active_ms, second.elapsed_ms),
        (Some(9_000), Some(24_000))
    );
    assert_eq!(
        (
            first.known_input_tokens,
            first.known_output_tokens,
            first.known_total_tokens
        ),
        (7, 3, 10)
    );
    assert_eq!(
        (
            second.known_input_tokens,
            second.known_output_tokens,
            second.known_total_tokens
        ),
        (14, 7, 21)
    );
    assert_eq!(
        (first.unknown_attempt_count, second.unknown_attempt_count),
        (1, 1)
    );
    assert_eq!(second.known_total_tokens - first.known_total_tokens, 11);
}

#[test]
fn running_interval_is_live_but_missing_or_imported_history_stays_unknown() {
    let db = fixture();
    let missing = project(&db, "run", &at(10)).unwrap();
    assert_eq!((missing.active_ms, missing.elapsed_ms), (None, None));
    event(&db, 0, "created", json!({}));
    let fresh = project(&db, "run", &at(5)).unwrap();
    assert_eq!(
        (fresh.started_at, fresh.active_ms, fresh.elapsed_ms),
        (None, Some(0), Some(0))
    );
    event(&db, 5, "status_changed", json!({"status":"running"}));
    attempt(
        &db,
        1,
        "in-flight",
        "requesting",
        (None, None, None),
        Some(6),
    );
    let running = project(&db, "run", &at(10)).unwrap();
    assert_eq!(running.active_since, Some(at(5)));
    assert_eq!(
        (running.active_ms, running.elapsed_ms),
        (Some(5_000), Some(5_000))
    );
    assert!(running.messages.is_empty());

    let db = fixture();
    attempt(
        &db,
        1,
        "old",
        "completed",
        (Some(100), Some(100), Some(200)),
        None,
    );
    event(
        &db,
        10,
        "created",
        json!({"import_source":{"identity":"legacy"}}),
    );
    event(&db, 11, "status_changed", json!({"status":"running"}));
    attempt(
        &db,
        2,
        "new",
        "completed",
        (Some(5), Some(3), Some(8)),
        Some(12),
    );
    message(&db, 15, 2, "new-answer");
    event(&db, 16, "completed", json!({}));
    let imported = project(&db, "run", &at(20)).unwrap();
    assert_eq!(
        (imported.started_at, imported.active_ms, imported.elapsed_ms),
        (None, None, None)
    );
    assert_eq!(imported.messages[0].known_total_tokens, 8);
    assert_eq!(imported.messages[0].active_ms, None);
}
