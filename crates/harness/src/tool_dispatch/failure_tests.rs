#![cfg(unix)]

use super::*;
use aros_execution::LocalExecutor;
use std::{collections::BTreeMap, sync::Arc, time::Duration};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admission_failure_retains_every_already_admitted_result() {
    let root = tempfile::tempdir().unwrap();
    let executor = Arc::new(LocalExecutor::open(
        root.path().join("workspace"), root.path().join("execution"),
    ).unwrap());
    let database = root.path().join("harness.sqlite");
    let harness = Harness::open(&database, executor.clone()).unwrap();
    let run_id = "admission-failure";
    harness.submit_run(RunSpec {
        run_id: run_id.into(),
        scope: Scope { user_id: "owner".into(), workspace_id: "research".into(), ..Default::default() },
        model: ModelConfig {
            base_url: "http://127.0.0.1:9/v1".into(), model: "never-called".into(), ..Default::default()
        },
        tools: crate::builtin_tools(),
        workspace_root: executor.workspace().root().to_string_lossy().into_owned(),
        messages: vec![Message::text("goal", MessageRole::User, "Retain each completed computation")],
        ..Default::default()
    }).unwrap();
    let mut receipts = Vec::new();
    for index in 0..4 {
        let execution_id = format!("computation-{index}");
        executor.start(ExecutionRequest {
            execution_id: execution_id.clone(), run_id: Some(run_id.into()),
            tool_call_id: Some(format!("source-{index}")),
            command: vec!["/bin/sh".into(), "-c".into(),
                format!("printf 'once\\n' >> effect-{index}.txt; printf evidence-{index}")],
            ..Default::default()
        }).unwrap();
        let receipt = harness.wait_execution(&execution_id, Duration::from_secs(5)).await.unwrap();
        assert_eq!(receipt.status, ExecutionStatus::Completed);
        assert_eq!(executor.read_output(&execution_id, OutputStream::Stdout, 0, 100).unwrap().data,
            format!("evidence-{index}").as_bytes());
        receipts.push(receipt);
    }
    assert!(!harness.should_stop(run_id).unwrap());
    let state = harness.get_run(run_id).unwrap();
    let (turn, attempt) = harness.begin_attempt(run_id, state.revision, None, &json!({}), &state.spec.model)
        .unwrap().unwrap();
    let mut message = Message::text("wait-results", MessageRole::Assistant, "Collect completed computations");
    message.tool_calls = (0..5).map(|index| ToolCall {
        tool_call_id: format!("wait-{index}"), name: "job".into(),
        arguments: json!({"action":"wait","execution_id":format!("computation-{}", index % 4),"wait_ms":1000}),
        ..Default::default()
    }).collect();
    harness.commit_reply(run_id, &turn, &attempt, &crate::model::ModelReply {
        raw: json!({"fixture":"accepted parallel job waits"}), message,
        usage: Usage::default(), finish_reason: "tool_calls".into(),
    }).unwrap();
    let database = rusqlite::Connection::open(database).unwrap();
    database.execute_batch(
        "CREATE TRIGGER reject_queued_admission BEFORE UPDATE OF status ON tool_calls
         WHEN OLD.tool_call_id='wait-4' AND OLD.status='pending' AND NEW.status='running'
         BEGIN SELECT RAISE(ABORT, 'queued tool admission unavailable'); END;"
    ).unwrap();

    let error = harness.process_pending_tools(run_id).await.unwrap_err();
    assert!(matches!(&error, HarnessError::Database(_)), "{error}");
    assert!(error.to_string().contains("queued tool admission unavailable"), "{error}");
    let completed = || {
        let mut calls = BTreeMap::new();
        for event in harness.read_events(run_id, 0, 100).unwrap() {
            if event.kind == RunEventKind::ToolCompleted {
                let result: ToolResult = serde_json::from_value(event.data["result"].clone()).unwrap();
                assert!(!result.is_error, "{result:?}");
                let call_id = result.tool_call_id.clone();
                *calls.entry(call_id).or_insert(0usize) += 1;
            }
        }
        calls
    };
    let retained = completed();
    for index in 0..4 {
        assert_eq!(retained.get(&format!("wait-{index}")), Some(&1),
            "admission failure discarded an already admitted result: {retained:?}");
    }
    assert_eq!(retained.len(), 4);
    let pending: String = database.query_row(
        "SELECT status FROM tool_calls WHERE tool_call_id='wait-4'", [], |row| row.get(0),
    ).unwrap();
    assert_eq!(pending, "pending");
    assert!(!harness.read_events(run_id, 0, 100).unwrap().iter()
        .any(|event| event.kind == RunEventKind::ToolStarted && event.data["tool_call"]["tool_call_id"] == "wait-4"));

    database.execute_batch("DROP TRIGGER reject_queued_admission").unwrap();
    assert!(harness.process_pending_tools(run_id).await.unwrap());
    let retained = completed();
    assert_eq!(retained.len(), 5);
    for index in 0..5 {
        assert_eq!(retained.get(&format!("wait-{index}")), Some(&1));
    }
    assert_eq!(executor.list(Some(run_id), 10, None).unwrap().receipts.len(), 4);
    for (index, original) in receipts.iter().enumerate() {
        let current = executor.receipt_snapshot(&original.execution_id).unwrap().unwrap();
        assert_eq!(current.status, ExecutionStatus::Completed);
        assert_eq!(current.pid, original.pid);
        assert_eq!(current.started_at, original.started_at);
        assert_eq!(current.completed_at, original.completed_at);
        assert_eq!(std::fs::read(executor.workspace().root().join(format!("effect-{index}.txt"))).unwrap(), b"once\n");
        assert_eq!(executor.read_output(&original.execution_id, OutputStream::Stdout, 0, 100).unwrap().data,
            format!("evidence-{index}").as_bytes());
    }
}
