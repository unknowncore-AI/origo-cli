use super::*;
use crate::Harness;
use aros_execution::LocalExecutor;
use aros_protocol::{RunStatus, Scope};
use aros_storage::Sql;

#[cfg(unix)]
#[path = "../../../storage/tests/support/postgres.rs"]
mod postgres;

fn harness(
    base: String,
) -> (
    tempfile::TempDir,
    Harness,
    Arc<LocalExecutor>,
    rusqlite::Connection,
) {
    let temp = tempfile::tempdir().unwrap();
    let executor = Arc::new(
        LocalExecutor::open(temp.path().join("workspace"), temp.path().join("execution")).unwrap(),
    );
    let database = temp.path().join("harness.sqlite");
    let harness = Harness::open(&database, executor.clone()).unwrap();
    harness
        .inner
        .store
        .connection
        .lock()
        .unwrap()
        .execute_batch(Sql::new(
            "fixture_short_write_timeout",
            "PRAGMA busy_timeout=10",
            "",
        ))
        .unwrap();
    let mut spec = spec("openai_compatible", base);
    spec.run_id = "retained-reply".into();
    spec.scope = Scope {
        user_id: "fixture".into(),
        workspace_id: "fixture".into(),
        ..Default::default()
    };
    spec.workspace_root = executor.workspace().root().to_string_lossy().into();
    spec.tools = crate::builtin_tools();
    spec.model
        .provider_options
        .insert("streaming".into(), json!(false));
    harness.submit_run(spec).unwrap();
    let connection = rusqlite::Connection::open(database).unwrap();
    (temp, harness, executor, connection)
}

async fn requests_arrive(requests: &Mutex<Vec<Request>>, count: usize) {
    tokio::time::timeout(Duration::from_secs(3), async {
        while requests.lock().unwrap().len() < count {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_model_admission_retries_storage_without_losing_its_driver() {
    let (base, requests, server) = server(vec![Plan::json(final_chat())]).await;
    let (_temp, harness, _, writer) = harness(base);
    let admission = Arc::new(tokio::sync::Semaphore::new(0));
    harness.bind_model_admission(admission.clone()).unwrap();
    let owner = harness.clone();
    let driven = tokio::spawn(async move { owner.drive("retained-reply").await });
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if harness.get_run("retained-reply").unwrap().waiting_reason.as_deref() == Some("model_queue") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }).await.unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    admission.add_permits(1);
    tokio::time::sleep(Duration::from_millis(75)).await;
    writer.execute_batch("ROLLBACK").unwrap();
    let result = tokio::time::timeout(Duration::from_secs(3), driven).await.unwrap().unwrap();
    server.abort();
    let snapshot = harness.get_run("retained-reply").unwrap();
    assert!(result.is_ok(), "admission lost its driver: {result:?}; state={:?}", snapshot.status);
    assert_eq!(snapshot.status, RunStatus::Completed);
    assert_eq!(snapshot.turn_count, 1);
    assert_eq!(requests.lock().unwrap().len(), 1);
    let attempts: u64 = writer.query_row("SELECT COUNT(*) FROM model_attempts", [], |row| row.get(0)).unwrap();
    assert_eq!(attempts, 1);
    assert!(!harness.inner.driving.lock().unwrap().contains("retained-reply"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_tool_result_commit_recovers_the_original_move_receipt() {
    for action in ["resume", "cancel", "cancel_reopen"] {
        let tool = Plan::json(json!({"choices":[{"message":{"role":"assistant","content":"","tool_calls":[
            {"id":"move-once","type":"function","function":{"name":"files",
                "arguments":"{\"action\":\"move\",\"source\":\"source.txt\",\"destination\":\"moved.txt\"}"}}
        ]},"finish_reason":"tool_calls"}]}));
        let (base, requests, server) = server(vec![tool, Plan::json(final_chat())]).await;
        let (temp, mut harness, executor, writer) = harness(base);
        executor.workspace().write("source.txt", b"original evidence", None).unwrap();
        writer.execute_batch("CREATE TRIGGER reject_tool_result BEFORE UPDATE OF status ON tool_calls
            WHEN OLD.status='running' AND NEW.status='completed'
            BEGIN SELECT RAISE(ABORT, 'tool result persistence unavailable'); END;").unwrap();
        let error = harness.drive("retained-reply").await.unwrap_err();
        assert!(error.to_string().contains("tool result persistence unavailable"));
        assert_eq!(executor.workspace().read_text("moved.txt", 0, 100).unwrap().text, "original evidence");
        assert!(!executor.workspace().root().join("source.txt").exists());
        let waiting = harness.get_run("retained-reply").unwrap();
        assert_eq!(waiting.status, RunStatus::Waiting);
        assert_eq!(waiting.waiting_reason.as_deref(), Some("harness_error"));
        writer.execute_batch("DROP TRIGGER reject_tool_result").unwrap();
        executor.workspace().write("source.txt", b"later evidence", None).unwrap();
        assert!(harness.tool_reconciliations("retained-reply", 0, 10).unwrap().items.is_empty());
        assert_eq!(requests.lock().unwrap().len(), 1);
        if action == "resume" {
            harness.resume("retained-reply").unwrap();
            assert_eq!(harness.drive("retained-reply").await.unwrap().status, RunStatus::Completed);
            server.await.unwrap();
            assert_eq!(requests.lock().unwrap().len(), 2);
        } else {
            harness.cancel("retained-reply").unwrap();
            if action == "cancel_reopen" {
                drop(harness);
                harness = Harness::open(temp.path().join("harness.sqlite"), executor.clone()).unwrap();
            }
            assert_eq!(harness.drive("retained-reply").await.unwrap().status, RunStatus::Cancelled);
            server.abort();
            assert_eq!(requests.lock().unwrap().len(), 1);
        }
        assert_eq!(executor.workspace().read_text("source.txt", 0, 100).unwrap().text, "later evidence");
        assert_eq!(executor.workspace().read_text("moved.txt", 0, 100).unwrap().text, "original evidence");
        assert_eq!(harness.read_events("retained-reply", 0, 100).unwrap().iter()
            .filter(|event| event.kind == aros_protocol::RunEventKind::ToolCompleted).count(), 1, "{action}");
    }
}

#[tokio::test]
async fn cancel_collects_saved_file_outcomes_without_dispatching_unstarted_mutations() {
    let (_temp, harness, executor, _) = harness("http://127.0.0.1:9".into());
    executor.workspace().write("edited.txt", b"before", None).unwrap();
    executor.workspace().write("deleted.txt", b"original", None).unwrap();
    let calls: Vec<_> = [
        ("write", "write_file", json!({"path":"written.txt","content":"original"})),
        ("edit", "edit_file", json!({"path":"edited.txt","old":"before","new":"original"})),
        ("delete", "files", json!({"action":"delete","path":"deleted.txt"})),
        ("failed", "files", json!({"action":"move","source":"missing.txt","destination":"moved.txt"})),
        ("unstarted", "write_file", json!({"path":"unstarted.txt","content":"must not run"})),
    ].into_iter().map(|(id, name, arguments)| aros_protocol::ToolCall {
        tool_call_id: id.into(), name: name.into(), arguments, ..Default::default()
    }).collect();
    assert!(!harness.should_stop("retained-reply").unwrap());
    let before = harness.get_run("retained-reply").unwrap();
    let (turn, attempt) = harness.begin_attempt("retained-reply", before.revision,
        None, &json!({}), &before.spec.model).unwrap().unwrap();
    let mut message = Message::text("files", MessageRole::Assistant, "");
    message.tool_calls = calls.clone();
    harness.commit_reply("retained-reply", &turn, &attempt, &crate::model::ModelReply {
        raw: json!({}), message, usage: Default::default(), finish_reason: "tool_calls".into(),
    }).unwrap();
    for call in &calls[..4] {
        harness.inner.store.mutate_state("retained-reply", |tx, _| {
            tx.execute(crate::store::queries::START_TOOL,
                aros_storage::params![call.tool_call_id, Option::<String>::None])?;
            Ok(())
        }).unwrap();
        let result = if call.name == "files" {
            let stopped = harness.inner.store.tool_stop_signal("retained-reply").unwrap();
            crate::file_ops::invoke_async(&harness, "retained-reply", call, stopped).await
        } else {
            crate::file_tools::invoke(&executor, executor.workspace(), call)
        };
        assert_eq!(result.is_err(), call.tool_call_id == "failed");
    }
    harness.record_driver_error("retained-reply",
        &crate::HarnessError::Io(std::io::Error::other("result commit failed")).info()).unwrap();
    for path in ["written.txt", "edited.txt", "deleted.txt", "missing.txt"] {
        executor.workspace().write(path, b"later evidence", None).unwrap();
    }
    for _ in 0..2 {
        let cancelled = harness.cancel("retained-reply").unwrap();
        assert_eq!(cancelled.status, RunStatus::Cancelled);
        let results: Vec<aros_protocol::ToolResult> = harness.read_events("retained-reply", 0, 100).unwrap()
            .into_iter().filter(|event| event.kind == aros_protocol::RunEventKind::ToolCompleted)
            .map(|event| serde_json::from_value(event.data["result"].clone()).unwrap()).collect();
        assert_eq!(results.len(), 4);
        for result in results {
            assert_eq!(result.is_error, result.tool_call_id == "failed");
        }
        assert_eq!(cancelled.messages.iter().filter(|message| message.role == MessageRole::Tool).count(), 4);
    }
    for path in ["written.txt", "edited.txt", "deleted.txt", "missing.txt"] {
        assert_eq!(executor.workspace().read_text(path, 0, 100).unwrap().text, "later evidence");
    }
    assert!(!executor.workspace().root().join("moved.txt").exists());
    assert!(!executor.workspace().root().join("unstarted.txt").exists());
}

#[tokio::test]
async fn interrupted_file_command_requires_its_original_outcome_before_resume() {
    let (temp, harness, executor, _) = harness("http://127.0.0.1:9".into());
    assert!(!harness.should_stop("retained-reply").unwrap());
    let before = harness.get_run("retained-reply").unwrap();
    let (turn, attempt) = harness.begin_attempt("retained-reply", before.revision,
        None, &json!({}), &before.spec.model).unwrap().unwrap();
    let call = aros_protocol::ToolCall { tool_call_id: "interrupted-move".into(), name: "files".into(),
        arguments: json!({"action":"move","source":"source.txt","destination":"moved.txt"}), ..Default::default() };
    let mut message = Message::text("move", MessageRole::Assistant, "");
    message.tool_calls.push(call.clone());
    harness.commit_reply("retained-reply", &turn, &attempt, &crate::model::ModelReply {
        raw: json!({}), message, usage: Default::default(), finish_reason: "tool_calls".into(),
    }).unwrap();
    harness.inner.store.mutate_state("retained-reply", |tx, _| {
        tx.execute(crate::store::queries::START_TOOL, aros_storage::params![call.tool_call_id, Option::<String>::None])?;
        Ok(())
    }).unwrap();
    executor.workspace().write("source.txt", b"original evidence", None).unwrap();
    let stopped = harness.inner.store.tool_stop_signal("retained-reply").unwrap();
    let result = crate::file_ops::invoke_async(&harness, "retained-reply", &call, stopped).await.unwrap();
    let receipt = std::fs::read_dir(temp.path().join("execution/file-operations")).unwrap()
        .map(|entry| entry.unwrap().path()).find(|path| path.extension().is_some_and(|value| value == "json")).unwrap();
    let mut intent: Value = serde_json::from_slice(&std::fs::read(&receipt).unwrap()).unwrap();
    intent["receipt"] = Value::Null;
    std::fs::write(&receipt, serde_json::to_vec(&intent).unwrap()).unwrap();
    assert!(!harness.file_tool_has_result(&call).unwrap());
    harness.record_driver_error("retained-reply", &crate::HarnessError::Io(std::io::Error::other("tool outcome was not recorded")).info()).unwrap();
    executor.workspace().write("source.txt", b"later evidence", None).unwrap();
    assert!(matches!(harness.resume("retained-reply"), Err(crate::HarnessError::Conflict(_))));
    let unknown = harness.tool_reconciliations("retained-reply", 0, 10).unwrap();
    assert_eq!(unknown.items.len(), 1);
    assert_eq!(unknown.items[0].tool_call, call);
    harness.reconcile_tool_command("retained-reply", aros_protocol::ToolResultRequest {
        command_id: "confirm-original-move".into(), result,
    }).unwrap();
    harness.resume("retained-reply").unwrap();
    assert_eq!(executor.workspace().read_text("source.txt", 0, 100).unwrap().text, "later evidence");
    assert_eq!(executor.workspace().read_text("moved.txt", 0, 100).unwrap().text, "original evidence");
}

#[test]
fn driver_failure_preserves_newer_controls_and_settles_only_requesting_attempts() {
    for status in [RunStatus::Running, RunStatus::Paused, RunStatus::Cancelling,
        RunStatus::Cancelled, RunStatus::Completed, RunStatus::Failed, RunStatus::Waiting]
    {
        for received in [false, true] {
            let (_temp, harness, _, writer) = harness("http://127.0.0.1:9".into());
            assert!(!harness.should_stop("retained-reply").unwrap());
            let snapshot = harness.get_run("retained-reply").unwrap();
            let body = ModelClient::request_body(&snapshot.spec, &snapshot.messages).unwrap();
            let (turn, attempt) = harness.begin_attempt("retained-reply", snapshot.revision,
                None, &body, &snapshot.spec.model).unwrap().unwrap();
            if received {
                writer.execute("UPDATE model_attempts SET status='completed',response=?1 WHERE attempt_id=?2",
                    rusqlite::params![final_chat().to_string(), attempt]).unwrap();
            }
            harness.inner.store.mutate_state("retained-reply", |_, snapshot| {
                snapshot.status = status;
                snapshot.waiting_reason = Some("original-control".into());
                Ok(())
            }).unwrap();
            let error = crate::HarnessError::Io(std::io::Error::other("storage stage failed")).info();
            harness.record_driver_error("retained-reply", &error).unwrap();
            let snapshot = harness.get_run("retained-reply").unwrap();
            let active = !crate::store::terminal(&status);
            assert_eq!(snapshot.status, if status == RunStatus::Running { RunStatus::Waiting } else { status });
            assert_eq!(snapshot.waiting_reason.as_deref(), Some(if status == RunStatus::Running { "harness_error" } else { "original-control" }));
            let original = harness.read_model_attempt("retained-reply", &attempt).unwrap();
            assert_eq!(original.status, if received { "completed" } else if active { "interrupted" } else { "requesting" });
            assert_eq!(original.request, body);
            if received { assert_eq!(original.response, final_chat()); }
            let turn_status: String = writer.query_row("SELECT status FROM turns WHERE turn_id=?1", [&turn], |row| row.get(0)).unwrap();
            assert_eq!(turn_status, if active && !received { "retryable" } else { "requesting" });
            let recorded = harness.run_usage_summary("retained-reply").unwrap();
            assert_eq!(recorded.known_total_tokens, 0);
            if original.status == "requesting" {
                assert_eq!(recorded.in_flight_attempt_ids, vec![attempt]);
            } else {
                assert_eq!(recorded.unknown_attempt_ids, vec![attempt]);
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupted_stream_reports_unsaved_output_without_reopening_the_run() {
    for cancel in [false, true] {
        let mut plan = Plan::sse(vec![chat(json!({"choices":[{"index":0,"delta":{"content":"partial evidence"}}]}))]);
        plan.expect_disconnect = true;
        let (base, requests, server) = server(vec![plan]).await;
        let (_temp, harness, _, writer) = harness(base);
        harness.inner.store.mutate_state("retained-reply", |_, snapshot| {
            snapshot.spec.model.provider_options.insert("streaming".into(), json!(true));
            Ok(())
        }).unwrap();
        writer.execute_batch("CREATE TRIGGER reject_stream BEFORE INSERT ON events
            WHEN json_extract(NEW.event,'$.kind')='model_delta'
            BEGIN SELECT RAISE(ABORT, 'partial output persistence unavailable'); END;").unwrap();
        let owner = harness.clone();
        let driven = tokio::spawn(async move { owner.drive("retained-reply").await });
        requests_arrive(&requests, 1).await;
        let attempt: String = writer.query_row("SELECT attempt_id FROM model_attempts", [], |row| row.get(0)).unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        if cancel {
            harness.cancel("retained-reply").unwrap();
        } else {
            harness.interrupt_model_attempt("retained-reply", &attempt, aros_protocol::ControlRequest {
                command_id: "interrupt".into(), ..Default::default()
            }).unwrap();
        }
        let result = tokio::time::timeout(Duration::from_secs(3), driven).await.unwrap().unwrap();
        assert!(result.unwrap_err().to_string().contains("partial output persistence unavailable"));
        server.await.unwrap();
        let snapshot = harness.get_run("retained-reply").unwrap();
        assert_eq!(snapshot.status, if cancel { RunStatus::Cancelled } else { RunStatus::Paused });
        if !cancel {
            let error = snapshot.error.as_ref().unwrap();
            assert!(error.message.contains("partial output persistence unavailable"));
            assert_eq!(error.details.get("attempt_id"), Some(&json!(attempt)));
        }
        let recorded = harness.read_model_attempt("retained-reply", &attempt).unwrap();
        assert_eq!(recorded.status, "interrupted");
        assert!(recorded.error["message"].as_str().unwrap().contains("partial output persistence unavailable"));
        assert!(!harness.read_events("retained-reply", 0, 100).unwrap().iter()
            .any(|event| event.kind == aros_protocol::RunEventKind::ModelDelta));
        assert_eq!(harness.run_usage_summary("retained-reply").unwrap().unknown_attempt_ids, vec![attempt]);
        assert_eq!(requests.lock().unwrap().len(), 1);
        assert!(!harness.inner.driving.lock().unwrap().contains("retained-reply"));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn accepted_reply_survives_temporary_database_contention_without_another_request() {
    let release = Arc::new(Notify::new());
    let mut plan = Plan::json(final_chat());
    plan.first_delta = Some(release.clone());
    let (base, requests, server) = server(vec![plan]).await;
    let (_temp, harness, _, lock) = harness(base);
    let driver = harness.clone();
    let driven = tokio::spawn(async move { driver.drive("retained-reply").await });
    requests_arrive(&requests, 1).await;
    lock.execute_batch("BEGIN IMMEDIATE").unwrap();
    release.notify_one();
    server.await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    lock.execute_batch("COMMIT").unwrap();
    let result = tokio::time::timeout(Duration::from_secs(5), driven)
        .await
        .unwrap()
        .unwrap();
    let snapshot = harness.get_run("retained-reply").unwrap();
    let attempts: (u64, u64) = lock
        .query_row(
            "SELECT COUNT(*),COUNT(CASE WHEN status='requesting' THEN 1 END) FROM model_attempts",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert!(
        result.is_ok(),
        "result={result:?}, status={:?}, attempts={attempts:?}, driving={:?}",
        snapshot.status,
        harness.inner.driving.lock().unwrap()
    );
    assert_eq!(snapshot.status, RunStatus::Completed);
    assert_eq!(attempts, (1, 0));
    assert_eq!(requests.lock().unwrap().len(), 1);
    assert_eq!(
        snapshot
            .messages
            .iter()
            .filter(|message| message.role == MessageRole::Assistant)
            .count(),
        1
    );
    assert_eq!(snapshot.turn_count, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provider_error_is_settled_after_contention_without_overriding_pause() {
    for control in ["continue", "pause", "shutdown"] {
        let paused = control == "pause";
        let release = Arc::new(Notify::new());
        let mut plan = Plan::json(
            json!({"error":{"message":"Unknown fixture model","code":"model_not_found"}}),
        );
        plan.status = 400;
        plan.first_delta = Some(release.clone());
        let (base, requests, server) = server(vec![plan]).await;
        let (temp, harness, executor, lock) = harness(base);
        let driver = harness.clone();
        let driven = tokio::spawn(async move { driver.drive("retained-reply").await });
        requests_arrive(&requests, 1).await;
        if paused {
            harness.pause("retained-reply").unwrap();
        } else if control == "shutdown" {
            harness.begin_shutdown().unwrap();
        }
        lock.execute_batch("BEGIN IMMEDIATE").unwrap();
        release.notify_one();
        server.await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!driven.is_finished());
        lock.execute_batch("COMMIT").unwrap();
        let done = tokio::time::timeout(Duration::from_secs(5), driven)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(
            done.status,
            if paused {
                RunStatus::Paused
            } else {
                RunStatus::Waiting
            }
        );
        if !paused {
            assert_eq!(done.waiting_reason.as_deref(), Some("model_error"));
        }
        let (turn, attempt, status, error): (String, String, String, String) = lock
            .query_row(
                "SELECT turn_id,attempt_id,status,error FROM model_attempts",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(status, "failed");
        let info: aros_protocol::ErrorInfo = serde_json::from_str(&error).unwrap();
        assert_eq!(info.code, "invalid_request");
        let error = crate::HarnessError::Model {
            code: info.code,
            message: info.message,
            retryable: info.retryable,
            details: info.details,
            retry_after_ms: None,
        };
        harness
            .record_attempt_error("retained-reply", &turn, &attempt, &error, "failed")
            .unwrap();
        assert_eq!(harness.get_run("retained-reply").unwrap(), done);
        if control == "shutdown" {
            harness.shutdown().await.unwrap();
            drop(harness);
            let reopened = Harness::open(temp.path().join("harness.sqlite"), executor).unwrap();
            let waiting = reopened.drive("retained-reply").await.unwrap();
            assert_eq!(waiting.waiting_reason.as_deref(), Some("model_error"));
            assert_eq!(waiting.error, done.error);
        }
        assert_eq!(requests.lock().unwrap().len(), 1);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_keeps_the_response_owner_until_storage_recovers() {
    let release = Arc::new(Notify::new());
    let mut plan = Plan::json(final_chat());
    plan.first_delta = Some(release.clone());
    let (base, requests, server) = server(vec![plan]).await;
    let (_temp, harness, _, lock) = harness(base);
    let driver = harness.clone();
    let driven = tokio::spawn(async move { driver.drive("retained-reply").await });
    requests_arrive(&requests, 1).await;
    harness.begin_shutdown().unwrap();
    let owner = harness.clone();
    let shutdown = tokio::spawn(async move { owner.shutdown().await });
    lock.execute_batch("BEGIN IMMEDIATE").unwrap();
    release.notify_one();
    server.await.unwrap();
    tokio::time::sleep(Duration::from_millis(5_200)).await;
    let retained = (
        !driven.is_finished(),
        !shutdown.is_finished(),
        harness.inner.driving.lock().unwrap().contains("retained-reply"),
    );
    lock.execute_batch("COMMIT").unwrap();
    let result = tokio::time::timeout(Duration::from_secs(5), driven)
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), shutdown)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(retained, (true, true, true), "accepted response lost its owner during shutdown");
    let done = result.unwrap();
    assert_eq!(done.waiting_reason.as_deref(), Some("host_shutdown"));
    assert_eq!(
        done.messages
            .iter()
            .filter(|message| message.role == MessageRole::Assistant)
            .count(),
        1
    );
    let status: String = lock
        .query_row("SELECT status FROM model_attempts", [], |row| row.get(0))
        .unwrap();
    assert_eq!(status, "completed");
    assert_eq!(requests.lock().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_shutdown_state_write_still_drains_the_received_response() {
    let release = Arc::new(Notify::new());
    let mut plan = Plan::json(final_chat());
    plan.first_delta = Some(release.clone());
    let (base, requests, server) = server(vec![plan]).await;
    let (_temp, harness, _, lock) = harness(base);
    let driver = harness.clone();
    let driven = tokio::spawn(async move { driver.drive("retained-reply").await });
    requests_arrive(&requests, 1).await;
    lock.execute_batch("BEGIN IMMEDIATE").unwrap();
    let owner = harness.clone();
    let shutdown = tokio::spawn(async move { owner.shutdown().await });
    tokio::time::timeout(Duration::from_secs(2), async {
        while !harness.inner.shutting_down.load(std::sync::atomic::Ordering::Acquire) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }).await.unwrap();
    release.notify_one();
    server.await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let drain_pending = !shutdown.is_finished();
    lock.execute_batch("ROLLBACK").unwrap();
    let done = tokio::time::timeout(Duration::from_secs(5), driven).await.unwrap().unwrap().unwrap();
    let error = tokio::time::timeout(Duration::from_secs(5), shutdown).await.unwrap().unwrap().unwrap_err();
    assert!(drain_pending, "failed shutdown admission skipped the active response owner");
    assert!(matches!(error, crate::HarnessError::Database(source) if source.is_transaction_contention()));
    assert_eq!(done.messages.iter().filter(|message| message.role == MessageRole::Assistant).count(), 1);
    let completed: u64 = lock.query_row("SELECT COUNT(*) FROM model_attempts WHERE status='completed'", [], |row| row.get(0)).unwrap();
    assert_eq!(completed, 1);
    assert_eq!(requests.lock().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejected_stream_events_preserve_the_complete_response_and_usage() {
    let (base, requests, server) = server(vec![Plan::json(final_chat())]).await;
    let (_temp, harness, _, db) = harness(base);
    db.execute_batch("CREATE TRIGGER reject_stream BEFORE INSERT ON events WHEN json_extract(NEW.event,'$.kind')='model_delta' BEGIN SELECT RAISE(ABORT,'fixture stream append rejected'); END;").unwrap();
    let done = harness.drive("retained-reply").await.unwrap();
    server.await.unwrap();
    assert_eq!(done.status, RunStatus::Completed);
    assert_eq!(done.result.as_ref().unwrap().usage.total_tokens, Some(3));
    assert_eq!(done.messages.iter().filter(|message| message.role == MessageRole::Assistant).count(), 1);
    let attempts = db.prepare("SELECT attempt_id FROM model_attempts").unwrap()
        .query_map([], |row| row.get::<_, String>(0)).unwrap().collect::<std::result::Result<Vec<_>, _>>().unwrap();
    assert_eq!(attempts.len(), 1);
    assert_eq!(harness.read_model_attempt("retained-reply", &attempts[0]).unwrap().response, final_chat());
    assert!(!harness.read_events("retained-reply", 0, 100).unwrap().iter().any(|event| event.kind == aros_protocol::RunEventKind::ModelDelta));
    assert_eq!(requests.lock().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejected_context_commit_retains_native_response_across_restart_and_resume() {
    let tool = Plan::json(
        json!({"choices":[{"message":{"role":"assistant","content":"","tool_calls":[
        {"id":"write-once","type":"function","function":{"name":"write_file","arguments":"{\"path\":\"note.txt\",\"content\":\"original\"}"}}
    ]},"finish_reason":"tool_calls"}]}),
    );
    let release = Arc::new(Notify::new());
    let mut reply = Plan::json(final_chat());
    reply.first_delta = Some(release.clone());
    let (base, requests, server) = server(vec![tool, reply]).await;
    let (temp, harness, executor, connection) = harness(base);
    let driver = harness.clone();
    let driven = tokio::spawn(async move { driver.drive("retained-reply").await });
    requests_arrive(&requests, 2).await;
    assert_eq!(
        executor
            .workspace()
            .read_text("note.txt", 0, 100)
            .unwrap()
            .text,
        "original"
    );
    connection.execute_batch("CREATE TRIGGER reject_reply BEFORE INSERT ON run_messages WHEN json_extract(NEW.body,'$.content[0].text')='done' BEGIN SELECT RAISE(ABORT,'fixture context append rejected'); END;").unwrap();
    release.notify_one();
    server.await.unwrap();
    let error = tokio::time::timeout(Duration::from_secs(5), driven)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert!(error
        .to_string()
        .contains("fixture context append rejected"));
    let waiting = harness.get_run("retained-reply").unwrap();
    assert_eq!(waiting.status, RunStatus::Waiting);
    assert_eq!(waiting.waiting_reason.as_deref(), Some("harness_error"));
    assert!(!waiting.error.as_ref().unwrap().retryable);
    let (attempt, status, response): (String, String, String) = connection
        .query_row(
            "SELECT attempt_id,status,response FROM model_attempts ORDER BY rowid DESC LIMIT 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(status, "completed");
    assert_eq!(
        serde_json::from_str::<Value>(&response).unwrap(),
        final_chat()
    );
    harness.pause("retained-reply").unwrap();
    executor
        .workspace()
        .write("note.txt", b"later author edit", None)
        .unwrap();
    drop(harness);
    let harness = Harness::open(temp.path().join("harness.sqlite"), executor.clone()).unwrap();
    assert_eq!(
        harness.drive("retained-reply").await.unwrap().status,
        RunStatus::Paused
    );
    assert_eq!(
        harness
            .read_model_attempt("retained-reply", &attempt)
            .unwrap()
            .status,
        "completed"
    );
    connection
        .execute_batch("DROP TRIGGER reject_reply")
        .unwrap();
    harness.resume("retained-reply").unwrap();
    let done = tokio::time::timeout(Duration::from_secs(5), harness.drive("retained-reply"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(done.status, RunStatus::Completed);
    assert_eq!(done.turn_count, 2);
    assert_eq!(
        done.messages
            .iter()
            .filter(|message| message.role == MessageRole::Tool)
            .count(),
        1
    );
    assert_eq!(
        executor
            .workspace()
            .read_text("note.txt", 0, 100)
            .unwrap()
            .text,
        "later author edit"
    );
    assert_eq!(requests.lock().unwrap().len(), 2);
    let attempts: u64 = connection
        .query_row("SELECT COUNT(*) FROM model_attempts", [], |row| row.get(0))
        .unwrap();
    assert_eq!(attempts, 2);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "isolated PostgreSQL fixture; set AROS_TEST_PG_BIN and AROS_TEST_PG_SHARE"]
async fn postgres_prepared_inputs_complete_native_and_restored_answers() {
    use aros_protocol::RunBudget;
    use aros_storage::{BackendConfig, PostgresConfig, StoreConfig, TlsMode};
    let pg = postgres::Pg::launch();
    let variable = "AROS_PREPARED_INPUT_FIXTURE";
    std::env::set_var(variable, format!("host=localhost port={} user=aros_fixture dbname=postgres", pg.port));
    let storage = StoreConfig {
        namespace: "prepared_input_fixture".into(),
        backend: BackendConfig::Postgres(PostgresConfig {
            connection_ref: variable.into(),
            tls_mode: TlsMode::VerifyFull,
            tls_ca_file: Some(pg.directory.path().join("server.crt")),
            connect_timeout_ms: 3000,
            operation_timeout_ms: 10000,
        }),
    };
    let response = |message: Value, finish: &str| json!({
        "choices":[{"message":message,"finish_reason":finish}],
        "usage":{"prompt_tokens":2,"completion_tokens":1,"total_tokens":3}
    });
    let (base, requests, server) = server(vec![
        Plan::json(response(json!({"role":"assistant","tool_calls":[{
            "id":"saved-tool","type":"function","function":{"name":"write_file",
            "arguments":json!({"path":"note.txt","content":"retained"}).to_string()}
        }]}), "tool_calls")),
        Plan::json(response(json!({"role":"assistant","content":"Research "}), "length")),
        Plan::json(response(json!({"role":"assistant","content":"complete."}), "stop")),
    ]).await;
    let temp = tempfile::tempdir().unwrap();
    let executor = Arc::new(LocalExecutor::open(temp.path().join("workspace"), temp.path().join("execution")).unwrap());
    let harness = Harness::open_with_storage(temp.path().join("harness.sqlite"), executor.clone(), Default::default(), storage.clone()).unwrap();
    let mut run = spec("openai_compatible", base);
    run.run_id = "prepared-answer".into();
    run.scope = Scope { user_id:"fixture".into(),workspace_id:"fixture".into(),..Default::default() };
    run.workspace_root = executor.workspace().root().to_string_lossy().into();
    run.budget = RunBudget { max_turns:Some(8),..Default::default() };
    harness.submit_run(run).unwrap();
    let completed = tokio::time::timeout(Duration::from_secs(10), harness.drive("prepared-answer")).await.unwrap().unwrap();
    server.await.unwrap();
    assert_eq!(completed.status, RunStatus::Completed);
    assert_eq!(completed.turn_count, 3);
    assert_eq!(completed.result.as_ref().unwrap().content, vec![ContentBlock::Text { text:"Research complete.".into() }]);
    assert_eq!(executor.workspace().read_text("note.txt", 0, 100).unwrap().text, "retained");
    assert!(completed.messages.iter().any(|message| message.provider_extensions.contains_key(crate::runtime_observation::USAGE_EXTENSION)));
    assert!(completed.messages.iter().any(crate::output_continuation::runtime_instruction));
    assert_eq!(requests.lock().unwrap().len(), 3);
    let db = harness.inner.store.reader().unwrap();
    let completed_tools: u64 = db.query_row(Sql::new("completed fixture tools", "", "SELECT COUNT(*) FROM tool_calls WHERE run_id=$1 AND status='completed'"), ["prepared-answer"], |row| row.get(0)).unwrap();
    assert_eq!(completed_tools, 1);
    drop(db);
    assert_eq!(harness.drive("prepared-answer").await.unwrap().status, RunStatus::Completed);
    assert_eq!(requests.lock().unwrap().len(), 3);

    let mut legacy = spec("anthropic", "http://127.0.0.1:9".into());
    legacy.run_id = "restored-answer".into();
    legacy.scope = completed.spec.scope.clone();
    legacy.workspace_root = completed.spec.workspace_root.clone();
    let facts = json!({"kind":"runtime_usage","source":"harness","run_id":legacy.run_id,"turn_count":0});
    let mut sent = legacy.messages.clone();
    sent.last_mut().unwrap().content.push(ContentBlock::Text { text:format!("\nRuntime usage observation\n{facts}") });
    let request = ModelClient::request_body(&legacy, &sent).unwrap();
    harness.submit_run(legacy.clone()).unwrap();
    assert!(!harness.should_stop(&legacy.run_id).unwrap());
    let before = harness.get_run(&legacy.run_id).unwrap();
    let (turn, attempt) = harness.begin_attempt(&legacy.run_id, before.revision, None, &request, &legacy.model).unwrap().unwrap();
    let raw = json!({"id":"legacy-answer","type":"message","role":"assistant",
        "content":[{"type":"text","text":"Original answer"}],"stop_reason":"end_turn",
        "usage":{"input_tokens":2,"output_tokens":1}});
    let reply = ModelClient::restore_reply("anthropic", raw.clone()).unwrap();
    harness.commit_reply(&legacy.run_id, &turn, &attempt, &reply).unwrap();
    let authored = harness.get_run(&legacy.run_id).unwrap();
    assert!(harness.restore_legacy_prepared_context(&authored).unwrap());
    let restored = harness.get_run(&legacy.run_id).unwrap();
    assert!(restored.messages.iter().any(|message| message.provider_extensions.contains_key(crate::runtime_observation::USAGE_EXTENSION)));
    assert_eq!(restored.messages.last(), authored.messages.last());
    assert!(harness.has_final_answer(&restored).unwrap());
    assert!(!harness.inner.store.completion_input(&legacy.run_id).unwrap().1.is_empty());
    harness.inner.store.connection.lock().unwrap().execute(Sql::new("retained missing input index", "",
        "UPDATE run_messages SET index_data=NULL WHERE run_id=$1 AND ordinal=1"), [&legacy.run_id]).unwrap();
    let error = harness.drive(&legacy.run_id).await.unwrap_err();
    assert!(error.to_string().contains("Null at index: 1"), "{error}");
    let waiting = harness.get_run(&legacy.run_id).unwrap();
    assert_eq!(waiting.waiting_reason.as_deref(), Some("harness_error"));
    assert_eq!(waiting.messages, restored.messages);
    assert_eq!(harness.read_model_attempt(&legacy.run_id, &attempt).unwrap().response, raw);
    harness.pause(&legacy.run_id).unwrap();
    assert_eq!(harness.drive(&legacy.run_id).await.unwrap().status, RunStatus::Paused);
    let observed = Mutex::new(Vec::new());
    Harness::prepare_postgres_content_index(&storage, &|progress| {
        observed.lock().unwrap().push(progress);
        Ok(())
    }).unwrap();
    assert_eq!(observed.lock().unwrap().last().unwrap().rows_indexed, 1);
    assert!(observed.lock().unwrap().iter().all(|progress| progress.table.as_deref() == Some("run_messages")));
    assert_eq!(harness.get_run(&legacy.run_id).unwrap().status, RunStatus::Paused);
    harness.resume(&legacy.run_id).unwrap();
    let finished = tokio::time::timeout(Duration::from_secs(5), harness.drive(&legacy.run_id)).await.unwrap().unwrap();
    assert_eq!(finished.status, RunStatus::Completed);
    assert_eq!(finished.turn_count, 1);
    assert_eq!(finished.result.as_ref().unwrap().content, reply.message.content);
    assert_eq!(finished.messages, restored.messages);
    assert_eq!(harness.read_model_attempt(&legacy.run_id, &attempt).unwrap().response, raw);
    let attempts: u64 = harness.inner.store.reader().unwrap().query_row(Sql::new("retained answer attempts", "",
        "SELECT COUNT(*) FROM model_attempts WHERE turn_id=$1"), [&turn], |row| row.get(0)).unwrap();
    assert_eq!(attempts, 1);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "isolated PostgreSQL fixture; set AROS_TEST_PG_BIN and AROS_TEST_PG_SHARE"]
async fn postgres_retains_original_response_after_lock_conflict_and_rejected_context_commit() {
    use aros_storage::{BackendConfig, Connection, PostgresConfig, StoreConfig, TlsMode};
    let pg = postgres::Pg::launch();
    let variable = "AROS_RESPONSE_STORAGE_FIXTURE";
    std::env::set_var(
        variable,
        format!(
            "host=localhost port={} user=aros_fixture dbname=postgres",
            pg.port
        ),
    );
    let storage = StoreConfig {
        namespace: "response_fixture".into(),
        backend: BackendConfig::Postgres(PostgresConfig {
            connection_ref: variable.into(),
            tls_mode: TlsMode::VerifyFull,
            tls_ca_file: Some(pg.directory.path().join("server.crt")),
            connect_timeout_ms: 3000,
            operation_timeout_ms: 10000,
        }),
    };
    let release = Arc::new(Notify::new());
    let mut plan = Plan::json(final_chat());
    plan.first_delta = Some(release.clone());
    let (base, requests, server) = server(vec![plan]).await;
    let temp = tempfile::tempdir().unwrap();
    let database = temp.path().join("harness.sqlite");
    let executor = Arc::new(
        LocalExecutor::open(temp.path().join("workspace"), temp.path().join("execution")).unwrap(),
    );
    let harness = Harness::open_with_storage(
        &database,
        executor.clone(),
        Default::default(),
        storage.clone(),
    )
    .unwrap();
    harness
        .inner
        .store
        .connection
        .lock()
        .unwrap()
        .execute_batch(Sql::new(
            "fixture short write timeout",
            "",
            "SET lock_timeout='10ms'",
        ))
        .unwrap();
    let mut spec = spec("openai_compatible", base);
    spec.run_id = "pg-response".into();
    spec.scope = Scope {
        user_id: "fixture".into(),
        workspace_id: "fixture".into(),
        ..Default::default()
    };
    spec.workspace_root = executor.workspace().root().to_string_lossy().into();
    spec.model
        .provider_options
        .insert("streaming".into(), json!(false));
    harness.submit_run(spec).unwrap();
    let driver = harness.clone();
    let driven = tokio::spawn(async move { driver.drive("pg-response").await });
    requests_arrive(&requests, 1).await;
    let mut connection = Connection::open(temp.path().join("fixture.sqlite"), &storage.domain("harness")).unwrap();
    connection.execute_batch(Sql::new("reject authored context append", "", r#"
        CREATE FUNCTION reject_reply() RETURNS TRIGGER LANGUAGE plpgsql AS $$
        BEGIN
            IF NEW.body::jsonb#>>'{content,0,text}'='done' THEN
                RAISE EXCEPTION 'fixture context append rejected' USING ERRCODE='23514';
            END IF;
            RETURN NEW;
        END $$;
        CREATE TRIGGER reject_reply BEFORE INSERT ON run_messages FOR EACH ROW EXECUTE FUNCTION reject_reply();
    "#)).unwrap();
    let lock = connection.transaction().unwrap();
    lock.execute_batch(Sql::new(
        "block accepted response persistence",
        "",
        "LOCK TABLE events IN ACCESS EXCLUSIVE MODE",
    ))
    .unwrap();
    release.notify_one();
    server.await.unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(!driven.is_finished());
    lock.commit().unwrap();
    let error = tokio::time::timeout(Duration::from_secs(5), driven)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert!(error.to_string().contains("23514"), "{error}");
    let waiting = harness.get_run("pg-response").unwrap();
    assert_eq!(waiting.status, RunStatus::Waiting);
    assert_eq!(waiting.waiting_reason.as_deref(), Some("harness_error"));
    let attempt = waiting.error.as_ref().unwrap().details["attempt_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let turn = waiting.error.as_ref().unwrap().details["turn_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        harness
            .read_model_attempt("pg-response", &attempt)
            .unwrap()
            .response,
        final_chat()
    );
    harness.pause("pg-response").unwrap();
    drop(harness);
    let harness =
        Harness::open_with_storage(&database, executor, Default::default(), storage).unwrap();
    assert_eq!(
        harness.drive("pg-response").await.unwrap().status,
        RunStatus::Paused
    );
    connection
        .execute_batch(Sql::new(
            "allow authored context append",
            "",
            "DROP TRIGGER reject_reply ON run_messages; DROP FUNCTION reject_reply()",
        ))
        .unwrap();
    harness.resume("pg-response").unwrap();
    let done = harness.drive("pg-response").await.unwrap();
    assert_eq!(done.status, RunStatus::Completed);
    let parsed = ModelClient::restore_reply("openai_compatible", final_chat()).unwrap();
    assert!(!harness
        .commit_reply("pg-response", &turn, &attempt, &parsed)
        .unwrap());
    assert_eq!(harness.get_run("pg-response").unwrap(), done);
    assert_eq!(requests.lock().unwrap().len(), 1);
    let usage: (u64, u64) = connection
        .query_row(
            Sql::new(
                "retained receipt count",
                "",
                "SELECT COUNT(*),SUM(total_tokens)::bigint FROM attempt_usage",
            ),
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(usage, (1, 3));
    let settled: bool = connection
        .query_row(
            crate::store::queries::ATTEMPT_ERROR_SETTLED,
            aros_storage::params!["pg-response", turn, attempt, "failed", "{}"],
            |row| row.get(0),
        )
        .unwrap();
    assert!(!settled);
}
