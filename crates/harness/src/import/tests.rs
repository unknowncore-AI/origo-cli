use super::*;
use aros_execution::LocalExecutor;
use aros_storage::Sql;
use std::sync::Arc;
use tempfile::TempDir;

fn fixture() -> (TempDir, Arc<LocalExecutor>, Harness, RunImportRequest) {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let executor =
        Arc::new(LocalExecutor::open(&workspace, root.path().join("execution")).unwrap());
    let harness = Harness::open(root.path().join("harness.sqlite"), executor.clone()).unwrap();
    let request: RunImportRequest = serde_json::from_value(json!({
        "command_id":"import-one", "source":{"identity":"origin/session/step/7", "sha256":"a".repeat(64),
            "record":{"step_id":7,"status":"running","runner_pid":8765}},
        "spec":{"run_id":"imported-run","scope":{"user_id":"user","workspace_id":"space"},
            "domain":{"kind":"research_step","id":"step-seven","session_id":"session","step_id":"step-seven"},
            "workspace_root":workspace,"working_directory":".","messages":[],
            "model":{"provider":"openai_compatible","model":"fixture","base_url":"http://127.0.0.1:1/v1"},
            "budget":{"max_turns":64,"max_total_tokens":17}},
        "status":"paused", "turn_count":9, "created_at":"2026-10-20T00:00:00Z",
        "messages":[{"message_id":"original-human","role":"user","content":[{"type":"text","text":"Keep the original difficult goal."}]}],
        "turns":[{"turn_id":"exact-turn","ordinal":9,"request":{"source":"exact canonical request"},"source":{"turn_number":9}}],
        "attempts":[
            {"attempt_id":"associated","source_attempt_id":"native-physical","turn_id":"exact-turn","status":"completed",
             "started_at":"2026-10-20T01:00:00Z","usage":{"input_tokens":5,"output_tokens":2,"total_tokens":7},"source":{"exact_join":true}},
            {"attempt_id":"old-physical","source_attempt_id":"llm_calls:12","status":"failed",
             "usage":{"input_tokens":8,"output_tokens":2,"total_tokens":10},"source":{"step_id":7,"component":"core","attempt_no":2}},
            {"attempt_id":"unknown-physical","source_attempt_id":"llm_calls:13","status":"unknown",
             "usage":{},"source":{"usage_complete":0,"input_tokens":0}}
        ]
    })).unwrap();
    (root, executor, harness, request)
}

#[tokio::test]
async fn old_spent_and_unknown_usage_survive_restart_and_block_new_admission() {
    let (root, executor, harness, mut request) = fixture();
    harness
        .write_budget_group(
            "original-allowance",
            BudgetGroupWrite {
                command_id: "group-one".into(),
                scope: request.spec.scope.clone(),
                max_total_tokens: Some(17),
                expected_revision: None,
                session_id: None,
            },
        )
        .unwrap();
    request.spec.budget_group_id = Some("original-allowance".into());
    let imported = harness.import_run(request.clone()).unwrap();
    assert_eq!(imported.status, RunStatus::Paused);
    assert_eq!(imported.turn_count, 9);
    let mut usage = harness.run_usage_summary("imported-run").unwrap();
    let work = usage.work.take().expect("Run work observation");
    assert!(work.active_ms.is_none());
    assert!(work.messages.is_empty());
    assert_eq!(usage.known_total_tokens, 17);
    assert_eq!(usage.total_tokens, None);
    assert_eq!(usage.unknown_attempt_ids, ["unknown-physical"]);
    assert_eq!(usage.costs.unpriced_attempt_ids.len(), 3);
    assert_eq!(
        harness.budget_group("original-allowance").unwrap().usage,
        usage
    );
    assert_eq!(
        harness.attempt_costs("imported-run", 0, 100).unwrap().len(),
        3
    );
    assert_eq!(harness.import_run(request.clone()).unwrap(), imported);
    drop(harness);
    let harness = Harness::open(root.path().join("harness.sqlite"), executor).unwrap();
    request.command_id = "second-delivery-same-source".into();
    assert_eq!(harness.import_run(request.clone()).unwrap(), imported);
    let mut reopened_usage = harness.run_usage_summary("imported-run").unwrap();
    assert!(reopened_usage.work.take().is_some());
    assert_eq!(reopened_usage, usage);
    harness.resume("imported-run").unwrap();
    harness.drive("imported-run").await.unwrap();
    let stopped = harness.get_run("imported-run").unwrap();
    assert_eq!(stopped.waiting_reason.as_deref(), Some("budget"));
    assert_eq!(stopped.turn_count, 9);
    request.source.sha256 = "b".repeat(64);
    assert!(matches!(
        harness.import_run(request),
        Err(HarnessError::Conflict(_))
    ));
    let db = harness.inner.store.connection.lock().unwrap();
    let counts: (u32, u32) = db
        .query_row(
            Sql::new(
                "import_test_counts",
                "SELECT (SELECT COUNT(*) FROM turns),(SELECT COUNT(*) FROM model_attempts)",
                "SELECT (SELECT COUNT(*) FROM turns),(SELECT COUNT(*) FROM model_attempts)",
            ),
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(counts, (1, 1)); // Nine real prior turns do not fabricate nine attempts.
}

#[tokio::test]
async fn partial_usage_retains_known_consumption_without_inventing_a_total() {
    let (root, executor, harness, mut request) = fixture();
    request.attempts[0].usage.total_tokens = None;
    request.attempts[2].usage.input_tokens = Some(4);
    request.spec.budget.max_total_tokens = None;
    harness.write_budget_group("partial-allowance", BudgetGroupWrite {
        command_id: "partial-group".into(), scope: request.spec.scope.clone(),
        max_total_tokens: Some(20), expected_revision: None,
        session_id: None,
    }).unwrap();
    request.spec.budget_group_id = Some("partial-allowance".into());
    harness.import_run(request).unwrap();
    let mut usage = harness.run_usage_summary("imported-run").unwrap();
    let work = usage.work.take().expect("Run work observation");
    assert!(work.active_ms.is_none());
    assert!(work.messages.is_empty());
    assert_eq!(usage.known_input_tokens, 17);
    assert_eq!(usage.known_output_tokens, 4);
    assert_eq!(usage.known_total_tokens, 21);
    assert_eq!(usage.total_tokens, None);
    assert_eq!(usage.unknown_attempt_ids.len(), 2);
    assert!(usage.unknown_attempt_ids.iter().any(|id| id == "associated"));
    assert!(usage.unknown_attempt_ids.iter().any(|id| id == "unknown-physical"));
    assert_eq!(harness.budget_group("partial-allowance").unwrap().usage, usage);
    drop(harness);
    let harness = Harness::open(root.path().join("harness.sqlite"), executor).unwrap();
    let mut reopened_usage = harness.run_usage_summary("imported-run").unwrap();
    assert!(reopened_usage.work.take().is_some());
    assert_eq!(reopened_usage, usage);
    harness.resume("imported-run").unwrap();
    harness.drive("imported-run").await.unwrap();
    let stopped = harness.get_run("imported-run").unwrap();
    assert_eq!(stopped.waiting_reason.as_deref(), Some("budget_group"));
    assert_eq!(stopped.turn_count, 9);
}

#[tokio::test]
async fn missing_tool_receipt_cannot_replay_after_import_or_resume() {
    let (root, _executor, harness, mut request) = fixture();
    request.attempts.clear();
    request.tools = vec![RunImportTool {
        turn_id: "exact-turn".into(),
        position: 0,
        status: "uncertain".into(),
        result: None,
        call: ToolCall {
            tool_call_id: "old-write".into(),
            name: "write_file".into(),
            arguments: json!({"path":"result.txt","text":"wrong replay"}),
            provider_call_id: Some("original-call".into()),
        },
        source: json!({"state":"running","receipt":null}),
    }];
    let path = root.path().join("workspace/result.txt");
    std::fs::write(&path, "already executed before the missing receipt").unwrap();
    harness.import_run(request).unwrap();
    assert!(matches!(
        harness.resume("imported-run"),
        Err(HarnessError::Conflict(_))
    ));
    harness.drive("imported-run").await.unwrap();
    assert_eq!(
        std::fs::read_to_string(path).unwrap(),
        "already executed before the missing receipt"
    );
    assert_eq!(
        harness.get_run("imported-run").unwrap().status,
        RunStatus::Paused
    );
}

#[test]
fn failed_transaction_does_not_publish_a_partial_import() {
    let (_root, _executor, harness, request) = fixture();
    harness.import_run(request.clone()).unwrap();
    let mut next = request;
    next.command_id = "another-command".into();
    next.spec.run_id = "another-run".into();
    next.source.identity = "another-source".into();
    // Collision in a real imported Turn occurs after the new Run insert.
    assert!(harness.import_run(next).is_err());
    assert!(matches!(
        harness.get_run("another-run"),
        Err(HarnessError::NotFound(_))
    ));
    assert_eq!(harness.list_runs(100).unwrap().len(), 1);
}

#[test]
fn tool_receipt_and_input_state_are_not_execution_authority() {
    let (_root, _executor, harness, mut request) = fixture();
    request.tools = vec![RunImportTool {
        turn_id: "exact-turn".into(),
        position: 0,
        status: "completed".into(),
        call: ToolCall {
            tool_call_id: "finished".into(),
            name: "shell".into(),
            arguments: json!({"command":"not rerun"}),
            ..Default::default()
        },
        result: Some(ToolResult {
            tool_call_id: "finished".into(),
            content: vec![ContentBlock::Text {
                text: "original output".into(),
            }],
            ..Default::default()
        }),
        source: json!({"result_path":"retained/original.txt"}),
    }];
    request.inputs = vec![RunImportInput {
        message: Message::text(
            "pending-human",
            MessageRole::User,
            "Continue the proof, not a report",
        ),
        applied: false,
        ordinal: 1,
    }];
    assert!(harness.import_run(request.clone()).is_ok());
    request.command_id = "different-executor".into();
    request.tools[0].result.as_mut().unwrap().execution_id =
        Some("old-pid-is-not-an-execution".into());
    assert!(matches!(
        harness.import_run(request),
        Err(HarnessError::InvalidRequest(_))
    ));
}

#[test]
fn imported_session_uses_the_existing_domain_pause_owner() {
    let (_root, _executor, harness, mut request) = fixture();
    request.session_pause = true;
    assert!(harness.import_run(request.clone()).is_err());
    harness
        .control_domain(RunDomainControlRequest {
            command_id: "domain-pause".into(),
            scope: request.spec.scope.clone(),
            session_id: "session".into(),
            action: RunDomainAction::Pause,
            expected_revision: Some(0),
        })
        .unwrap();
    let imported = harness.import_run(request.clone()).unwrap();
    assert_eq!(imported.waiting_reason.as_deref(), Some("domain_pause"));
    harness
        .control_domain(RunDomainControlRequest {
            command_id: "domain-resume".into(),
            scope: request.spec.scope.clone(),
            session_id: "session".into(),
            action: RunDomainAction::Resume,
            expected_revision: Some(1),
        })
        .unwrap();
    assert_eq!(
        harness.get_run("imported-run").unwrap().status,
        RunStatus::Ready
    );
    assert_eq!(harness.import_run(request).unwrap(), imported);
    assert_eq!(
        harness.get_run("imported-run").unwrap().status,
        RunStatus::Ready
    );
}

#[test]
fn cache_usage_reads_current_and_historical_unpriced_attempts_without_rewriting_them() {
    let (root, executor, harness, mut request) = fixture();
    harness.write_budget_group("cache-group", BudgetGroupWrite {
        command_id: "cache-budget".into(), scope: request.spec.scope.clone(),
        ..Default::default()
    }).unwrap();
    request.spec.budget_group_id = Some("cache-group".into());
    request.attempts[0].model = Some(ModelConfig {provider: "anthropic".into(), ..Default::default()});
    request.attempts[0].usage = Usage {input_tokens: Some(115), output_tokens: Some(2), total_tokens: Some(117)};
    request.attempts[0].response = Some(json!({"usage":{"input_tokens":5,"output_tokens":2,
        "cache_read_input_tokens":80,"cache_creation_input_tokens":30,
        "cache_creation":{"ephemeral_5m_input_tokens":10,"ephemeral_1h_input_tokens":20}}}));
    request.attempts[1].model = Some(ModelConfig {provider: "openai_responses".into(), ..Default::default()});
    request.attempts[1].response = Some(json!({"usage":{"input_tokens_details":{"cached_tokens":0}}}));
    harness.import_run(request).unwrap();
    let check = |h: &Harness| {
        let entries = h.run_usage_summaries(&["imported-run".into()]).unwrap();
        let usage = &entries[0].usage;
        assert_eq!(usage.known_cache_read_tokens, Some(80));
        assert_eq!(usage.known_cache_write_tokens, Some(30));
        assert_eq!(usage.cache_read_unknown_attempt_count, Some(1));
        assert_eq!(usage.cache_write_unknown_attempt_count, Some(2));
        assert!(usage.costs.currencies.is_empty());
        assert_eq!(usage.costs.unpriced_attempt_ids.len(), 3);
        assert_eq!(usage.known_total_tokens, 127);
        let group = h.budget_group("cache-group").unwrap().usage;
        assert_eq!(group.known_cache_read_tokens, usage.known_cache_read_tokens);
        assert_eq!(group.known_cache_write_tokens, usage.known_cache_write_tokens);
        assert_eq!(group.cache_read_unknown_attempt_count, usage.cache_read_unknown_attempt_count);
        assert_eq!(group.cache_write_unknown_attempt_count, usage.cache_write_unknown_attempt_count);
    };
    check(&harness);
    {
        let db = harness.inner.store.connection.lock().unwrap();
        db.execute(Sql::new("old cost projections", "UPDATE attempt_costs SET projection=json_remove(projection,'$.cache')", ""), []).unwrap();
        db.execute(Sql::new("old imported cost projections", "UPDATE imported_attempt_usage SET projection=json_remove(projection,'$.cache')", ""), []).unwrap();
    }
    check(&harness); // Original response metadata fills pre-update projections on read.
    {
        let db = harness.inner.store.connection.lock().unwrap();
        db.execute(Sql::new("old terminal stream", "UPDATE model_attempts SET response=NULL WHERE attempt_id='associated'", ""), []).unwrap();
        db.execute(Sql::new("old stream owner", "UPDATE attempt_usage SET usage_source='stream' WHERE attempt_id='associated'", ""), []).unwrap();
        let event = json!({"kind":"model_delta","data":{"attempt_id":"associated","data":{
            "message":{"usage":{"cache_read_input_tokens":80,"cache_creation_input_tokens":30}}}}});
        db.execute(Sql::new("retained stream meter", "INSERT INTO events(run_id,seq,event) VALUES('imported-run',1000,?1)", ""), [event.to_string()]).unwrap();
    }
    check(&harness); // One scoped stream metadata read also recovers terminal streams.
    drop(harness);
    let harness = Harness::open(root.path().join("harness.sqlite"), executor).unwrap();
    check(&harness);
    let db = harness.inner.store.connection.lock().unwrap();
    let old: u64 = db.query_row(Sql::new("projection unchanged", "SELECT COUNT(*) FROM attempt_costs WHERE json_extract(projection,'$.cache') IS NULL", ""), [], |r|r.get(0)).unwrap();
    assert_eq!(old, 1);
}
