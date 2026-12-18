//! Seed the original persisted ledger boundary, as legacy import does, then
//! exercise public commands against genuine MCP/process receipts.
use super::*;
use aros_execution::LocalExecutor;
use aros_mcp::{McpRequest, McpServerConfig, McpTaskInput};
use std::{path::Path, sync::Arc, time::Duration};

const INSERT_TURN: Sql<'static> = Sql::new(
    "fixture_tool_turn",
    "INSERT INTO turns(turn_id,run_id,ordinal,status,request) VALUES(?1,?2,1,'tools','{}')",
    "INSERT INTO turns(turn_id,run_id,ordinal,status,request) VALUES($1,$2,1,'tools','{}')",
);
const INSERT_CALL: Sql<'static> = Sql::new("fixture_unknown_tool",
    "INSERT INTO tool_calls(tool_call_id,run_id,turn_id,position,call,execution_id,status) VALUES(?1,?2,?3,0,?4,?5,'uncertain')",
    "INSERT INTO tool_calls(tool_call_id,run_id,turn_id,position,call,execution_id,status) VALUES($1,$2,$3,0,$4,$5,'uncertain')");
fn open(root: &Path) -> Harness {
    let executor =
        Arc::new(LocalExecutor::open(root.join("workspace"), root.join("execution")).unwrap());
    Harness::open(root.join("harness.sqlite"), executor).unwrap()
}
fn seed(h: &Harness, id: &str, name: &str, execution_id: Option<&str>) -> ToolCall {
    let call = ToolCall {
        tool_call_id: format!("call-{id}"),
        name: name.into(),
        arguments: json!({}),
        ..Default::default()
    };
    h.submit_run(RunSpec {
        run_id: id.into(),
        scope: Scope {
            user_id: "fixture".into(),
            workspace_id: "workspace".into(),
            ..Default::default()
        },
        workspace_root: h.inner.executor.workspace().root().to_string_lossy().into(),
        model: ModelConfig {
            base_url: "http://127.0.0.1:1/v1".into(),
            model: "never-called".into(),
            ..Default::default()
        },
        messages: vec![Message::text(
            format!("goal-{id}"),
            MessageRole::User,
            "Continue the original work.",
        )],
        budget: RunBudget {
            max_turns: Some(1),
            max_total_tokens: Some(100),
        },
        ..Default::default()
    })
    .unwrap();
    h.inner
        .store
        .mutate(id, |tx, snapshot| {
            let turn = format!("turn-{id}");
            tx.execute(INSERT_TURN, params![turn, id])?;
            tx.execute(
                INSERT_CALL,
                params![
                    call.tool_call_id,
                    id,
                    turn,
                    serde_json::to_string(&call)?,
                    execution_id
                ],
            )?;
            snapshot.messages.push(Message {
                message_id: format!("assistant-{id}"),
                role: MessageRole::Assistant,
                tool_calls: vec![call.clone()],
                ..Default::default()
            });
            snapshot.turn_count = 1;
            snapshot.status = RunStatus::Waiting;
            snapshot.waiting_reason = Some("uncertain_tool".into());
            Ok(())
        })
        .unwrap();
    call
}
fn confirmation(call: &ToolCall) -> ToolResultRequest {
    ToolResultRequest {
        command_id: format!("confirm-{}", call.tool_call_id),
        result: ToolResult {
            tool_call_id: call.tool_call_id.clone(),
            content: vec![ContentBlock::Text {
                text: "Confirmed from the original operation record.".into(),
            }],
            ..Default::default()
        },
    }
}
fn configure(h: &Harness, root: &Path) {
    h.save_mcp_server(McpServerConfig {
        server_id: "fixture".into(),
        command: Some("python3".into()),
        args: vec![
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../mcp/tests/fixtures/server.py")
                .to_string_lossy()
                .into(),
            "--state".into(),
            root.join("peer").to_string_lossy().into(),
        ],
        timeout_ms: 3000,
        ..Default::default()
    })
    .unwrap();
}
fn native_request(call: &ToolCall, run: &str, name: &str) -> McpRequest {
    McpRequest {
        invocation_id: format!("mcp-{}", call.tool_call_id),
        method: "tools/call".into(),
        params: json!({"name":name,"arguments":{}})
            .as_object()
            .unwrap()
            .clone()
            .into_iter()
            .collect(),
        run_id: Some(run.into()),
        tool_call_id: Some(call.tool_call_id.clone()),
    }
}

#[tokio::test]
async fn imported_mcp_without_receipt_can_be_resolved_but_does_not_release_pause_cancel_or_budget()
{
    let root = tempfile::tempdir().unwrap();
    let h = open(root.path());
    let call = seed(&h, "imported", "mcp_legacy", None);
    assert_eq!(
        h.tool_reconciliations("imported", 0, 64).unwrap().items[0].mcp_invocation_id,
        None
    );
    assert!(matches!(
        h.mcp_receipt(&format!("mcp-{}", call.tool_call_id)),
        Err(HarnessError::McpNotFound(_))
    ));
    h.pause("imported").unwrap();
    let request = confirmation(&call);
    let paused = h
        .reconcile_tool_command("imported", request.clone())
        .unwrap();
    assert_eq!(paused.status, RunStatus::Paused);
    let mut mismatch = request.clone();
    mismatch.result.is_error = true;
    assert!(matches!(
        h.reconcile_tool_command("imported", mismatch),
        Err(HarnessError::Conflict(_))
    ));
    h.resume("imported").unwrap();
    // Replaying the older Paused command receipt does not overwrite Ready.
    assert_eq!(
        h.reconcile_tool_command("imported", request.clone())
            .unwrap(),
        paused
    );
    assert_eq!(h.get_run("imported").unwrap().status, RunStatus::Ready);
    let capped = h.drive("imported").await.unwrap();
    assert_eq!(capped.waiting_reason.as_deref(), Some("budget"));
    assert_eq!(capped.turn_count, 1);
    assert!(matches!(
        h.mcp_receipt(&format!("mcp-{}", call.tool_call_id)),
        Err(HarnessError::McpNotFound(_))
    ));
    let cancelled_call = seed(&h, "cancelled", "write_file", None);
    h.cancel("cancelled").unwrap();
    h.drive("cancelled").await.unwrap();
    assert_eq!(
        h.reconcile_tool_command("cancelled", confirmation(&cancelled_call))
            .unwrap()
            .status,
        RunStatus::Cancelled
    );
    drop(h);
    let h = open(root.path());
    assert_eq!(
        h.reconcile_tool_command("imported", request).unwrap(),
        paused
    );
    assert!(h
        .tool_reconciliations("imported", 0, 64)
        .unwrap()
        .items
        .is_empty());
    assert_eq!(
        h.get_run("imported").unwrap().waiting_reason.as_deref(),
        Some("budget")
    );
    assert_eq!(
        h.read_events("imported", 0, 100)
            .unwrap()
            .iter()
            .filter(|event| event.kind == RunEventKind::ToolCompleted)
            .count(),
        1
    );
}

#[tokio::test]
async fn real_mcp_task_and_input_receipts_reattach_and_terminal_results_win() {
    let root = tempfile::tempdir().unwrap();
    let h = open(root.path());
    configure(&h, root.path());
    h.discover_mcp("fixture").await.unwrap();
    for (run, tool, state) in [
        ("working", "task", "task"),
        ("input", "input", "input_required"),
    ] {
        let call = seed(&h, run, "mcp", None);
        let receipt = h
            .request_mcp("fixture", native_request(&call, run, tool))
            .await
            .unwrap();
        assert_eq!(receipt.status, state);
        assert!(matches!(
            h.reconcile_tool_command(run, confirmation(&call)),
            Err(HarnessError::Conflict(_))
        ));
        assert!(h.tool_reconciliations(run, 0, 64).unwrap().items.is_empty());
        assert_eq!(h.get_run(run).unwrap().status, RunStatus::Ready);
        assert!(h
            .get_run(run)
            .unwrap()
            .messages
            .iter()
            .all(|message| message.role != MessageRole::Tool));
        if tool == "input" {
            assert_eq!(
                h.mcp_receipt(&receipt.invocation_id).unwrap().status,
                "input_required"
            );
            h.input_mcp(
                &receipt.invocation_id,
                McpTaskInput {
                    input_responses: json!({"answer":{"action":"accept","content":{}}})
                        .as_object()
                        .unwrap()
                        .clone()
                        .into_iter()
                        .collect(),
                },
            )
            .await
            .unwrap();
        }
        tokio::time::sleep(Duration::from_millis(110)).await;
        assert_eq!(
            h.poll_mcp(&receipt.invocation_id).await.unwrap().status,
            "completed"
        );
        assert!(matches!(
            h.reconcile_tool_command(run, confirmation(&call)),
            Err(HarnessError::Conflict(_))
        ));
        let result = h
            .get_run(run)
            .unwrap()
            .messages
            .into_iter()
            .find(|message| message.role == MessageRole::Tool)
            .unwrap();
        assert!(serde_json::to_string(&result)
            .unwrap()
            .contains("durable task done"));
    }
    // A terminal receipt already present at the reconciliation boundary wins
    // without a separate poll call through Harness.
    let call = seed(&h, "terminal", "mcp", None);
    let receipt = h
        .request_mcp("fixture", native_request(&call, "terminal", "echo"))
        .await
        .unwrap();
    assert_eq!(receipt.status, "completed");
    assert!(matches!(
        h.reconcile_tool_command("terminal", confirmation(&call)),
        Err(HarnessError::Conflict(_))
    ));
    assert_eq!(
        h.get_run("terminal")
            .unwrap()
            .messages
            .iter()
            .filter(|m| m.role == MessageRole::Tool)
            .count(),
        1
    );
    let state: serde_json::Value =
        serde_json::from_slice(&std::fs::read(root.path().join("peer/state.json")).unwrap())
            .unwrap();
    assert_eq!(state["count"], 3);
}

#[tokio::test]
async fn running_execution_is_reattached_and_its_real_output_cannot_be_replaced() {
    let root = tempfile::tempdir().unwrap();
    let h = open(root.path());
    let call = seed(&h, "process", "shell", Some("exec-call-process"));
    let command = vec!["python3".into(), "-c".into(), "from pathlib import Path\nimport time\nPath('started').write_text('one')\nwhile not Path('release').exists(): time.sleep(0.02)\nprint('native process result')".into()];
    let receipt = h
        .inner
        .executor
        .start(ExecutionRequest {
            execution_id: "exec-call-process".into(),
            run_id: Some("process".into()),
            tool_call_id: Some(call.tool_call_id.clone()),
            command,
            timeout_ms: Some(5000),
            ..Default::default()
        })
        .unwrap();
    assert!(!receipt.status.is_terminal());
    assert!(matches!(
        h.reconcile_tool_command("process", confirmation(&call)),
        Err(HarnessError::Conflict(_))
    ));
    assert!(h
        .tool_reconciliations("process", 0, 64)
        .unwrap()
        .items
        .is_empty());
    assert_eq!(h.get_run("process").unwrap().status, RunStatus::Ready);
    std::fs::write(h.inner.executor.workspace().root().join("release"), b"go").unwrap();
    let receipt = h
        .inner
        .executor
        .wait("exec-call-process", Duration::from_secs(5))
        .unwrap();
    assert_eq!(receipt.status, ExecutionStatus::Completed);
    // Simulate a restored old ledger flag while the native owner already has
    // a terminal receipt; confirmation must consume the native result instead.
    h.inner
        .store
        .mutate("process", |tx, snapshot| {
            tx.execute(
                queries::UPDATE_TOOL_STATUS,
                params![call.tool_call_id, "uncertain"],
            )?;
            snapshot.status = RunStatus::Waiting;
            snapshot.waiting_reason = Some("uncertain_tool".into());
            Ok(())
        })
        .unwrap();
    assert!(matches!(
        h.reconcile_tool_command("process", confirmation(&call)),
        Err(HarnessError::Conflict(_))
    ));
    let result = h
        .get_run("process")
        .unwrap()
        .messages
        .into_iter()
        .find(|m| m.role == MessageRole::Tool)
        .unwrap();
    assert!(serde_json::to_string(&result)
        .unwrap()
        .contains("native process result"));
    assert_eq!(
        h.read_events("process", 0, 100)
            .unwrap()
            .iter()
            .filter(|event| event.kind == RunEventKind::ToolCompleted)
            .count(),
        1
    );
}

#[cfg(unix)]
#[path = "../../../storage/tests/support/postgres.rs"]
mod postgres;

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "isolated PostgreSQL fixture; set AROS_TEST_PG_BIN and AROS_TEST_PG_SHARE"]
async fn postgres_unknown_tool_page_and_confirmation_survive_reopen() {
    use aros_storage::{BackendConfig, PostgresConfig, StoreConfig, TlsMode};
    let pg = postgres::Pg::launch();
    let root = tempfile::tempdir().unwrap();
    std::env::set_var(
        "AROS_RECONCILIATION_PG",
        format!(
            "host=localhost port={} user=aros_fixture dbname=postgres",
            pg.port
        ),
    );
    let config = StoreConfig {
        namespace: "reconciliation".into(),
        backend: BackendConfig::Postgres(PostgresConfig {
            connection_ref: "AROS_RECONCILIATION_PG".into(),
            tls_mode: TlsMode::VerifyFull,
            tls_ca_file: Some(pg.directory.path().join("server.crt")),
            connect_timeout_ms: 2000,
            operation_timeout_ms: 3000,
        }),
    };
    let executor = Arc::new(
        LocalExecutor::open(root.path().join("workspace"), root.path().join("execution")).unwrap(),
    );
    let path = root.path().join("harness.sqlite");
    let open = || {
        Harness::open_with_storage(
            &path,
            executor.clone(),
            crate::HarnessOptions::default(),
            config.clone(),
        )
        .unwrap()
    };
    let h = open();
    let first = seed(&h, "pg", "mcp_imported", None);
    let mut second = first.clone();
    second.tool_call_id = "second-pg".into();
    h.inner
        .store
        .mutate("pg", |tx, snapshot| {
            tx.execute(
                INSERT_CALL,
                params![
                    second.tool_call_id,
                    "pg",
                    "turn-pg",
                    serde_json::to_string(&second)?,
                    Option::<String>::None
                ],
            )?;
            snapshot
                .messages
                .last_mut()
                .unwrap()
                .tool_calls
                .push(second.clone());
            Ok(())
        })
        .unwrap();
    let page = h.tool_reconciliations("pg", 0, 1).unwrap();
    let next = h
        .tool_reconciliations("pg", page.next_after.unwrap(), 1)
        .unwrap();
    assert_eq!(next.items[0].tool_call, second);
    assert_eq!(
        h.reconcile_tool_command("pg", confirmation(&first))
            .unwrap()
            .waiting_reason
            .as_deref(),
        Some("uncertain_tool")
    );
    let mut failed = confirmation(&second);
    failed.result.is_error = true;
    let receipt = h.reconcile_tool_command("pg", failed.clone()).unwrap();
    assert_eq!(receipt.status, RunStatus::Ready);
    drop(h);
    let h = open();
    assert_eq!(h.reconcile_tool_command("pg", failed).unwrap(), receipt);
    assert!(h
        .tool_reconciliations("pg", 0, 64)
        .unwrap()
        .items
        .is_empty());
    assert_eq!(
        h.read_events("pg", 0, 100)
            .unwrap()
            .iter()
            .filter(|event| event.kind == RunEventKind::ToolCompleted)
            .count(),
        2
    );
}
