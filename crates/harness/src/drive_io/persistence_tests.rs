use crate::{model::ModelReply, Harness};
use aros_execution::LocalExecutor;
use aros_protocol::*;
use aros_storage::Sql;
use serde_json::json;
use std::{sync::{atomic::{AtomicUsize, Ordering}, Arc}, time::Duration};

struct Fixture {
    _root: tempfile::TempDir,
    harness: Harness,
    writer: rusqlite::Connection,
    turn: String,
    attempt: String,
}

fn fixture() -> Fixture {
    let root = tempfile::tempdir().unwrap();
    let executor = Arc::new(LocalExecutor::open(root.path().join("workspace"), root.path().join("executions")).unwrap());
    let database = root.path().join("harness.sqlite");
    let harness = Harness::open(&database, executor.clone()).unwrap();
    harness.submit_run(RunSpec {
        run_id: "received".into(),
        scope: Scope { user_id: "researcher".into(), workspace_id: "research".into(), ..Default::default() },
        workspace_root: executor.workspace().root().to_string_lossy().into(),
        model: ModelConfig { model: "unused".into(), base_url: "http://127.0.0.1:9".into(), ..Default::default() },
        ..Default::default()
    }).unwrap();
    harness.inner.store.mutate_state("received", |_, state| { state.status = RunStatus::Running; Ok(()) }).unwrap();
    let state = harness.get_run("received").unwrap();
    let (turn, attempt) = harness.begin_attempt("received", state.revision, None, &json!({}), &state.spec.model).unwrap().unwrap();
    harness.inner.store.connection.lock().unwrap()
        .execute_batch(Sql::new("short fixture lock wait", "PRAGMA busy_timeout=1", "")).unwrap();
    Fixture { _root: root, harness, writer: rusqlite::Connection::open(database).unwrap(), turn, attempt }
}

fn reply() -> ModelReply {
    ModelReply { raw: json!({"received":true}), message: Message::text("answer", MessageRole::Assistant, "Saved response"),
        usage: Usage { input_tokens: Some(7), output_tokens: Some(3), total_tokens: Some(10), ..Default::default() },
        finish_reason: "stop".into() }
}

async fn retried(attempts: &AtomicUsize) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while attempts.load(Ordering::Acquire) < 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }).await.unwrap();
}

#[tokio::test]
async fn received_reply_retries_its_transaction_and_preserves_pause() {
    let fixture = fixture();
    fixture.writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    let attempts = Arc::new(AtomicUsize::new(0));
    let count = attempts.clone();
    let harness = fixture.harness.clone();
    let value = (fixture.turn.clone(), fixture.attempt.clone(), reply());
    let saving = tokio::spawn(async move {
        harness.persist_received("received", value, move |harness, id, (turn, attempt, reply)| {
            count.fetch_add(1, Ordering::Release);
            harness.commit_reply(id, turn, attempt, reply)
        }).await
    });
    retried(&attempts).await;
    fixture.writer.execute_batch("ROLLBACK").unwrap();
    fixture.harness.pause("received").unwrap();
    assert!(!saving.await.unwrap().unwrap());
    let state = fixture.harness.get_run("received").unwrap();
    assert_eq!(state.status, RunStatus::Paused);
    assert_eq!(state.messages.iter().filter(|message| message.role == MessageRole::Assistant).count(), 1);
    let saved = fixture.harness.read_model_attempt("received", &fixture.attempt).unwrap();
    assert_eq!(saved.status, "completed");
    assert_eq!(saved.response, json!({"received":true}));
}

#[tokio::test]
async fn received_tool_result_retries_without_repeating_the_file_edit_or_clearing_cancel() {
    let fixture = fixture();
    let executor = &fixture.harness.inner.executor;
    executor.workspace().write("note.txt", b"seed", None).unwrap();
    let call = ToolCall { tool_call_id: "edit-once".into(), name: "edit_file".into(),
        arguments: json!({"path":"note.txt","old":"seed","new":"saved"}), ..Default::default() };
    let mut response = reply();
    response.message.tool_calls.push(call.clone());
    response.finish_reason = "tool_calls".into();
    fixture.harness.commit_reply("received", &fixture.turn, &fixture.attempt, &response).unwrap();
    let result = crate::file_tools::invoke(executor, executor.workspace(), &call).unwrap();
    fixture.writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    let attempts = Arc::new(AtomicUsize::new(0));
    let count = attempts.clone();
    let harness = fixture.harness.clone();
    let saving = tokio::spawn(async move {
        harness.persist_received("received", (call, result), move |harness, id, (call, result)| {
            count.fetch_add(1, Ordering::Release);
            harness.commit_tool_result(id, call, result)
        }).await
    });
    retried(&attempts).await;
    fixture.writer.execute_batch("ROLLBACK").unwrap();
    let cancelled = fixture.harness.cancel("received").unwrap().status;
    saving.await.unwrap().unwrap();
    let state = fixture.harness.get_run("received").unwrap();
    assert_eq!(state.status, cancelled);
    assert_eq!(state.messages.iter().filter(|message| message.role == MessageRole::Tool).count(), 1);
    assert_eq!(executor.workspace().read_text("note.txt", 0, 100).unwrap().text, "saved");
    let completed = fixture.harness.read_events("received", 0, 100).unwrap()
        .into_iter().filter(|event| event.kind == RunEventKind::ToolCompleted).collect::<Vec<_>>();
    assert_eq!(completed.len(), 1);
    assert_eq!(completed[0].data["result"]["is_error"], false);
}

#[tokio::test]
async fn shutdown_retains_received_stream_data_until_storage_recovers() {
    let fixture = fixture();
    fixture.writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    let attempts = Arc::new(AtomicUsize::new(0));
    let count = attempts.clone();
    let harness = fixture.harness.clone();
    let saving = tokio::spawn(async move {
        harness.persist_received("received", vec![json!({"text_delta":"received"})], move |harness, id, data| {
            count.fetch_add(1, Ordering::Release);
            harness.inner.store.append_model_deltas(id, data)
        }).await
    });
    retried(&attempts).await;
    fixture.harness.inner.shutting_down.store(true, Ordering::Release);
    tokio::time::sleep(Duration::from_millis(150)).await;
    let retained = !saving.is_finished();
    fixture.writer.execute_batch("ROLLBACK").unwrap();
    let result = tokio::time::timeout(Duration::from_secs(2), saving).await.unwrap().unwrap();
    assert!(retained, "received stream data was discarded during shutdown");
    result.unwrap();
    let events = fixture.harness.read_events("received", 0, 100).unwrap();
    let deltas: Vec<_> = events.iter().filter(|event| event.kind == RunEventKind::ModelDelta).collect();
    assert_eq!(deltas.len(), 1);
    assert_eq!(deltas[0].data["text_delta"], "received");
}
