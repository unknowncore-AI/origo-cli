use super::*;
use aros_execution::{BackendConfig, ExecutorOptions, LocalExecutor};
use aros_storage::params;
use std::{fs, os::unix::fs::PermissionsExt, sync::Arc, time::Instant};

fn interrupted_remote_shell() -> (tempfile::TempDir, Arc<LocalExecutor>, Harness, ToolCall) {
    let root = tempfile::tempdir().unwrap();
    let program = root.path().join("remote-control");
    fs::write(&program, r#"#!/usr/bin/python3
import json, pathlib, sys, time
payload = json.load(sys.stdin)
root = pathlib.Path(__file__).parent
job = root / 'state' / 'executions' / 'exec-remote'
with (root / 'operations').open('a') as log:
    log.write(payload['op'] + '\n')
if payload['op'] == 'receipt':
    if not (root / 'connected').exists():
        print(json.dumps({'error': 'connection unavailable'}))
    else:
        receipt = json.loads((job / 'receipt.json').read_text())
        exit_code = int((root / 'exit-code').read_text()) if (root / 'exit-code').exists() else 0
        receipt.update(status='completed' if exit_code == 0 else 'failed', exit_code=exit_code, error=None)
        print(json.dumps({'ok': receipt}))
elif payload['op'] == 'output':
    if (root / 'output-unavailable').exists():
        while (root / 'output-unavailable').exists(): time.sleep(.01)
    if payload['stream'] == 'stderr' and (root / 'output-permanent').exists():
        print(json.dumps({'error': 'permission denied reading retained stderr'}))
        sys.exit(0)
    data = b'completed original computation'
    offset = payload['offset']
    selected = data[offset:offset + payload['max_bytes']]
    print(json.dumps({'ok': {'data': list(selected), 'offset': offset,
        'next_offset': offset + len(selected), 'total_bytes': len(data), 'truncated': False}}))
else:
    raise RuntimeError('original execution must not be dispatched again')
"#).unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    let backend = BackendConfig::Ssh {
        managed: None,
        backend_id: "remote".into(),
        target: "isolated-fixture".into(),
        workspace_root: "/workspace".into(),
        state_root: "/state".into(),
        program: program.to_string_lossy().into_owned(),
        options: vec![],
        python: "python3".into(),
        max_concurrent: 1,
    };
    let executor = Arc::new(LocalExecutor::open_with_options(
        root.path().join("workspace"), root.path().join("state"),
        ExecutorOptions { backends: vec![backend.clone()], ..Default::default() },
    ).unwrap());
    let harness = Harness::open(root.path().join("harness.sqlite"), executor.clone()).unwrap();
    let snapshot = harness.submit_run(RunSpec {
        run_id: "remote-work".into(),
        scope: Scope { user_id: "owner".into(), workspace_id: "research".into(), ..Default::default() },
        messages: vec![Message::text("goal", MessageRole::User, "Continue the original computation")],
        tools: crate::builtin_tools(),
        budget: RunBudget { max_turns: Some(1), ..Default::default() },
        workspace_root: executor.workspace().root().to_string_lossy().into_owned(),
        ..Default::default()
    }).unwrap();
    assert!(!harness.should_stop("remote-work").unwrap());
    let snapshot = harness.get_run(&snapshot.spec.run_id).unwrap();
    let (turn, attempt) = harness.begin_attempt("remote-work", snapshot.revision, None,
        &json!({}), &snapshot.spec.model).unwrap().unwrap();
    let call = ToolCall {
        tool_call_id: "remote".into(), name: "shell".into(),
        arguments: json!({"command":["python3","simulation.py"],"backend_id":"remote"}),
        ..Default::default()
    };
    let request = ExecutionRequest {
        execution_id: "exec-remote".into(), run_id: Some("remote-work".into()),
        tool_call_id: Some("remote".into()), command: vec!["python3".into(), "simulation.py".into()],
        backend_id: Some("remote".into()), ..Default::default()
    };
    let directory = root.path().join("state/executions/exec-remote");
    fs::create_dir(&directory).unwrap();
    fs::write(directory.join("request.json"), serde_json::to_vec(&request).unwrap()).unwrap();
    fs::write(directory.join("backend.json"), serde_json::to_vec(&backend).unwrap()).unwrap();
    fs::write(directory.join("receipt.json"), serde_json::to_vec(&ExecutionReceipt {
        execution_id: request.execution_id, run_id: request.run_id, tool_call_id: request.tool_call_id,
        status: ExecutionStatus::Unknown, backend_id: Some("remote".into()),
        backend_execution_id: Some("exec-remote".into()), ..Default::default()
    }).unwrap()).unwrap();
    harness.commit_reply("remote-work", &turn, &attempt, &crate::model::ModelReply {
        raw: json!({"tool_calls":"accepted"}),
        message: Message { message_id: "requested".into(), role: MessageRole::Assistant,
            tool_calls: vec![call.clone()], ..Default::default() },
        usage: Usage::default(), finish_reason: "tool_calls".into(),
    }).unwrap();
    (root, executor, harness, call)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_shell_collects_the_original_result_after_connection_returns() {
    let (root, _executor, harness, _call) = interrupted_remote_shell();
    let owner = harness.clone();
    let work = tokio::spawn(async move { owner.process_pending_tools("remote-work").await });
    tokio::time::sleep(Duration::from_millis(150)).await;
    let stopped_while_disconnected = work.is_finished();
    fs::write(root.path().join("connected"), "restored").unwrap();
    let continued = tokio::time::timeout(Duration::from_secs(5), work).await.unwrap().unwrap().unwrap();
    let current = harness.get_run("remote-work").unwrap();
    assert!(!stopped_while_disconnected, "temporary connection loss abandoned the original shell: {current:?}");
    assert!(continued);
    assert_eq!(current.status, RunStatus::Running);
    assert_eq!(current.turn_count, 1);
    let results: Vec<_> = current.messages.iter()
        .filter(|message| message.tool_call_id.as_deref() == Some("remote")).collect();
    assert_eq!(results.len(), 1);
    let ContentBlock::Text { text } = &results[0].content[0] else { panic!("missing shell output") };
    let result: serde_json::Value = serde_json::from_str(text).unwrap();
    assert_eq!(result["execution_id"], "exec-remote");
    assert_eq!(result["stdout"], "completed original computation");
    let operations = fs::read_to_string(root.path().join("operations")).unwrap();
    assert!(operations.lines().all(|op| matches!(op, "receipt" | "output")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn terminal_remote_shell_returns_receipt_during_persistent_output_outage() {
    let (root, _executor, harness, _call) = interrupted_remote_shell();
    fs::write(root.path().join("connected"), "restored").unwrap();
    fs::write(root.path().join("output-unavailable"), "disconnected").unwrap();
    assert!(tokio::time::timeout(Duration::from_secs(35), harness.process_pending_tools("remote-work"))
        .await.unwrap().unwrap());
    let current = harness.get_run("remote-work").unwrap();
    assert_eq!(current.status, RunStatus::Running);
    assert_eq!(current.turn_count, 1);
    let results: Vec<_> = current.messages.iter()
        .filter(|message| message.tool_call_id.as_deref() == Some("remote")).collect();
    assert_eq!(results.len(), 1);
    let ContentBlock::Text { text } = &results[0].content[0] else { panic!("missing shell result") };
    let result: serde_json::Value = serde_json::from_str(text).unwrap();
    assert_eq!(result["execution_id"], "exec-remote");
    assert_eq!(result["status"], "completed");
    assert_eq!(result["exit_code"], 0);
    for stream in ["stdout", "stderr"] {
        assert!(result[stream].is_null());
        assert_eq!(result["output_errors"][stream]["retryable"], true);
    }
    let events: Vec<_> = harness.read_events("remote-work", 0, 100).unwrap().into_iter()
        .filter(|event| event.kind == RunEventKind::ToolCompleted).collect();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].data["result"]["is_error"], true);
    fs::remove_file(root.path().join("output-unavailable")).unwrap();
    let reread = crate::job_tools::invoke(&harness, "remote-work", &ToolCall {
        tool_call_id: "reread".into(), name: "job".into(),
        arguments: result["output_errors"]["stdout"]["details"]["read"]["arguments"].clone(),
        ..Default::default()
    }).await.unwrap();
    assert!(!reread.is_error);
    assert_eq!(reread.execution_id.as_deref(), Some("exec-remote"));
    let ContentBlock::Text { text } = &reread.content[0] else { panic!("missing original output") };
    let reread: serde_json::Value = serde_json::from_str(text).unwrap();
    assert_eq!(reread["output"]["text"], "completed original computation");
    harness.collect_recovered_executions("remote-work").await.unwrap();
    assert_eq!(harness.get_run("remote-work").unwrap().messages.len(), current.messages.len());
    assert!(fs::read_to_string(root.path().join("operations")).unwrap().lines()
        .all(|op| matches!(op, "receipt" | "output")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unreadable_terminal_stream_returns_receipt_and_available_output() {
    for mode in ["running", "cancelling", "paused"] {
        let (root, executor, harness, call) = interrupted_remote_shell();
        fs::write(root.path().join("connected"), "restored").unwrap();
        fs::write(root.path().join("output-permanent"), "denied").unwrap();
        fs::write(root.path().join("exit-code"), "7").unwrap();
        if mode != "running" {
            harness.inner.store.mutate_state("remote-work", |tx, snapshot| {
                tx.execute(crate::store::queries::START_TOOL, params![call.tool_call_id, "exec-remote"])?;
                snapshot.status = if mode == "paused" { RunStatus::Paused } else { RunStatus::Cancelling };
                snapshot.waiting_reason = (mode == "paused").then(|| "human_pause".into());
                Ok(())
            }).unwrap();
            executor.receipt("exec-remote").unwrap();
            if mode == "cancelling" {
                let current = tokio::time::timeout(Duration::from_secs(3), harness.settle_stopped("remote-work"))
                    .await.unwrap().unwrap();
                assert_eq!(current.status, RunStatus::Cancelled);
            } else {
                tokio::time::timeout(Duration::from_secs(3), harness.collect_recovered_executions("remote-work"))
                    .await.unwrap().unwrap();
                let current = harness.get_run("remote-work").unwrap();
                assert_eq!(current.status, RunStatus::Paused);
                assert_eq!(current.waiting_reason.as_deref(), Some("human_pause"));
            }
        } else {
            assert!(tokio::time::timeout(Duration::from_secs(3), harness.process_pending_tools("remote-work"))
                .await.unwrap().unwrap());
        }
        let current = harness.get_run("remote-work").unwrap();
        let results: Vec<_> = current.messages.iter()
            .filter(|message| message.tool_call_id.as_deref() == Some("remote")).collect();
        assert_eq!(results.len(), 1);
        let ContentBlock::Text { text } = &results[0].content[0] else { panic!("missing shell output") };
        let result: serde_json::Value = serde_json::from_str(text).unwrap();
        assert_eq!(result["execution_id"], "exec-remote");
        assert_eq!(result["status"], "failed");
        assert_eq!(result["exit_code"], 7);
        assert_eq!(result["stdout"], "completed original computation");
        assert_eq!(result["stderr"], serde_json::Value::Null);
        assert_eq!(result["stderr_next_offset"], serde_json::Value::Null);
        assert!(result["output_errors"]["stderr"]["message"].as_str().unwrap().contains("permission denied"));
        assert_eq!(result["output_errors"]["stderr"]["retryable"], false);
        assert_eq!(result["output_errors"]["stderr"]["details"]["read"], json!({
            "tool":"job", "arguments":{"action":"output", "execution_id":"exec-remote", "stream":"stderr", "offset":0}
        }));
        let events: Vec<_> = harness.read_events("remote-work", 0, 100).unwrap().into_iter()
            .filter(|event| event.kind == RunEventKind::ToolCompleted).collect();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].data["result"]["is_error"], true);
        assert_eq!(current.turn_count, 1);
        assert!(fs::read_to_string(root.path().join("operations")).unwrap().lines()
            .all(|op| matches!(op, "receipt" | "output")));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn terminal_remote_output_remains_collectable_after_shutdown() {
    let (root, executor, harness, call) = interrupted_remote_shell();
    fs::write(root.path().join("connected"), "restored").unwrap();
    fs::write(root.path().join("output-unavailable"), "disconnected").unwrap();
    harness.inner.store.mutate_state("remote-work", |tx, snapshot| {
        tx.execute(crate::store::queries::START_TOOL, params![call.tool_call_id, "exec-remote"])?;
        snapshot.status = RunStatus::Paused;
        snapshot.waiting_reason = Some("human_pause".into());
        Ok(())
    }).unwrap();
    assert_eq!(executor.receipt("exec-remote").unwrap().unwrap().status, ExecutionStatus::Completed);
    tokio::time::timeout(Duration::from_secs(1), harness.shutdown()).await.unwrap().unwrap();
    assert!(!harness.get_run("remote-work").unwrap().messages.iter().any(|message| message.role == MessageRole::Tool));
    assert!(!fs::read_to_string(root.path().join("operations")).unwrap().lines().any(|op| op == "output"));
    drop(harness);
    fs::remove_file(root.path().join("output-unavailable")).unwrap();
    let reopened = Harness::open(root.path().join("harness.sqlite"), executor).unwrap();
    assert_eq!(reopened.recovered_execution_run_ids().unwrap(), ["remote-work"]);
    tokio::time::timeout(Duration::from_secs(3), reopened.collect_recovered_executions("remote-work")).await.unwrap().unwrap();
    let current = reopened.get_run("remote-work").unwrap();
    assert_eq!(current.status, RunStatus::Paused);
    assert_eq!(current.waiting_reason.as_deref(), Some("human_pause"));
    assert_eq!(current.turn_count, 1);
    assert_eq!(current.messages.iter().filter(|message| message.tool_call_id.as_deref() == Some("remote")).count(), 1);
    assert!(fs::read_to_string(root.path().join("operations")).unwrap().lines()
        .all(|op| matches!(op, "receipt" | "output")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retained_remote_shell_wait_recovers_without_releasing_human_pause_or_local_unknown() {
    for (remote, paused) in [(true, false), (true, true), (false, false)] {
        let (root, executor, harness, call) = interrupted_remote_shell();
        harness.inner.store.mutate_state("remote-work", |tx, snapshot| {
            tx.execute(crate::store::queries::START_TOOL, params![call.tool_call_id, "exec-remote"])?;
            tx.execute(crate::store::queries::UPDATE_TOOL_STATUS, params![call.tool_call_id, "uncertain"])?;
            snapshot.status = if paused { RunStatus::Paused } else { RunStatus::Waiting };
            snapshot.waiting_reason = Some("uncertain_tool".into());
            Ok(())
        }).unwrap();
        if !remote {
            fs::write(root.path().join("state/executions/exec-remote/backend.json"),
                serde_json::to_vec(&BackendConfig::Local { max_concurrent: 1 }).unwrap()).unwrap();
        }
        let original = harness.get_run("remote-work").unwrap();
        drop(harness);
        let reopened = Harness::open(root.path().join("harness.sqlite"), executor).unwrap();
        let retained = reopened.get_run("remote-work").unwrap();
        assert_eq!(retained.spec, original.spec);
        assert_eq!(retained.turn_count, original.turn_count);
        assert_eq!(retained.messages, original.messages);
        assert!(!root.path().join("operations").exists());
        if paused || !remote {
            assert_eq!(retained.status, original.status);
            assert_eq!(reopened.tool_reconciliations("remote-work", 0, 64).unwrap().items.len(), usize::from(!remote));
            continue;
        }
        assert_eq!(retained.status, RunStatus::Ready);
        assert!(!reopened.should_stop("remote-work").unwrap());
        fs::write(root.path().join("connected"), "restored").unwrap();
        assert!(tokio::time::timeout(Duration::from_secs(5), reopened.process_pending_tools("remote-work"))
            .await.unwrap().unwrap());
        let completed = reopened.get_run("remote-work").unwrap();
        assert_eq!(completed.messages.iter().filter(|message|
            message.tool_call_id.as_deref() == Some("remote")).count(), 1);
        assert_eq!(completed.turn_count, 1);
        assert!(fs::read_to_string(root.path().join("operations")).unwrap().lines()
            .all(|op| matches!(op, "receipt" | "output")));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_shell_connection_loss_does_not_hold_host_shutdown() {
    let (root, executor, harness, _call) = interrupted_remote_shell();
    let owner = harness.clone();
    let work = tokio::spawn(async move { owner.process_pending_tools("remote-work").await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    harness.begin_shutdown().unwrap();
    assert!(!tokio::time::timeout(Duration::from_secs(1), work).await.unwrap().unwrap().unwrap());
    tokio::time::timeout(Duration::from_secs(1), harness.shutdown()).await.unwrap().unwrap();
    assert!(!root.path().join("state/executions/exec-remote/cancel").exists());
    drop(harness);
    let reopened = Harness::open(root.path().join("harness.sqlite"), executor).unwrap();
    fs::write(root.path().join("connected"), "restored").unwrap();
    let continued = tokio::time::timeout(Duration::from_secs(5), reopened.drive("remote-work"))
        .await.unwrap().unwrap();
    assert_eq!(continued.waiting_reason.as_deref(), Some("budget"));
    assert_eq!(continued.turn_count, 1);
    assert_eq!(continued.messages.iter()
        .filter(|message| message.tool_call_id.as_deref() == Some("remote")).count(), 1);
    assert!(fs::read_to_string(root.path().join("operations")).unwrap().lines()
        .all(|op| matches!(op, "receipt" | "output")));
}

#[test]
fn unreadable_execution_receipt_preserves_its_wait_and_other_runs() {
    let (root, executor, harness, call) = interrupted_remote_shell();
    harness.inner.store.mutate_state("remote-work", |tx, snapshot| {
        tx.execute(crate::store::queries::START_TOOL, params![call.tool_call_id, "exec-remote"])?;
        tx.execute(crate::store::queries::UPDATE_TOOL_STATUS, params![call.tool_call_id, "uncertain"])?;
        snapshot.status = RunStatus::Waiting;
        snapshot.waiting_reason = Some("uncertain_tool".into());
        Ok(())
    }).unwrap();
    harness.submit_run(RunSpec {
        run_id: "other-work".into(),
        scope: Scope { user_id: "owner".into(), workspace_id: "research".into(), ..Default::default() },
        workspace_root: executor.workspace().root().to_string_lossy().into_owned(),
        ..Default::default()
    }).unwrap();
    let original = harness.get_run("remote-work").unwrap();
    let receipt = root.path().join("state/executions/exec-remote/receipt.json");
    let saved = fs::read(&receipt).unwrap();
    fs::write(&receipt, "{").unwrap();
    drop(harness);
    let reopened = Harness::open(root.path().join("harness.sqlite"), executor.clone()).unwrap();
    let retained = reopened.get_run("remote-work").unwrap();
    assert_eq!(retained.status, original.status);
    assert_eq!(retained.messages, original.messages);
    assert_eq!(reopened.tool_reconciliations("remote-work", 0, 64).unwrap().items.len(), 1);
    assert!(!reopened.should_stop("other-work").unwrap());
    fs::write(receipt, saved).unwrap();
    drop(reopened);
    let restored = Harness::open(root.path().join("harness.sqlite"), executor).unwrap();
    assert_eq!(restored.get_run("remote-work").unwrap().status, RunStatus::Ready);
    assert!(!root.path().join("operations").exists());
}

fn cancellation_fixture(
    remote_status: ExecutionStatus,
) -> (tempfile::TempDir, Arc<LocalExecutor>, Harness) {
    let root = tempfile::tempdir().unwrap();
    let program = root.path().join("remote-control");
    fs::write(&program, r#"#!/usr/bin/python3
import json, pathlib, sys, time
payload = json.load(sys.stdin)
root = pathlib.Path(__file__).parent
job = root / 'state' / 'executions' / 'exec-remote'
receipt = json.loads((job / 'receipt.json').read_text())
with (job / 'operations').open('a') as log: log.write(payload['op'] + '\n')
if payload['op'] == 'output':
    data = b'retained remote result'
    offset = payload['offset']; selected = data[offset:offset + payload['max_bytes']]
    print(json.dumps({'ok': {'data': list(selected), 'offset': offset, 'next_offset': offset + len(selected), 'total_bytes': len(data), 'truncated': offset + len(selected) < len(data)}}))
    sys.exit(0)
if payload['op'] in ('receipt', 'cancel'):
    deadline = time.monotonic() + 8
    while not (root / 'release').exists() and time.monotonic() < deadline: time.sleep(.01)
if payload['op'] == 'cancel' and (root / 'fail-once').exists():
    (root / 'fail-once').unlink()
    print(json.dumps({'error':'temporary transport failure'}))
    sys.exit(0)
receipt['status'] = 'cancelled' if payload['op'] == 'cancel' else 'running'
print(json.dumps({'ok': receipt}))
"#).unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    let backend = BackendConfig::Ssh {
        managed: None,
        backend_id: "remote".into(),
        target: "isolated-fixture".into(),
        workspace_root: "/workspace".into(),
        state_root: "/state".into(),
        program: program.to_string_lossy().into_owned(),
        options: vec![],
        python: "python3".into(),
        max_concurrent: 1,
    };
    let executor = Arc::new(
        LocalExecutor::open_with_options(
            root.path().join("workspace"),
            root.path().join("state"),
            ExecutorOptions {
                backends: vec![backend.clone()],
                ..Default::default()
            },
        )
        .unwrap(),
    );
    let harness = Harness::open(root.path().join("harness.sqlite"), executor.clone()).unwrap();
    harness
        .submit_run(RunSpec {
            run_id: "continuity".into(),
            scope: Scope {
                user_id: "owner".into(),
                workspace_id: "research".into(),
                ..Default::default()
            },
            model: ModelConfig {
                base_url: "http://127.0.0.1:9/v1".into(),
                model: "unused".into(),
                ..Default::default()
            },
            messages: vec![Message::text(
                "goal",
                MessageRole::User,
                "Continue independent research work",
            )],
            workspace_root: executor.workspace().root().to_string_lossy().into_owned(),
            ..Default::default()
        })
        .unwrap();
    assert!(!harness.should_stop("continuity").unwrap());
    let before = harness.get_run("continuity").unwrap();
    let (turn, attempt) = harness
        .begin_attempt(
            "continuity",
            before.revision,
            None,
            &json!({}),
            &before.spec.model,
        )
        .unwrap()
        .unwrap();
    let mut calls = Vec::new();
    for (id, command) in [
        ("remote", "original remote work"),
        ("ready", "printf useful > useful.txt; printf ready"),
        ("active", "printf started > active.txt; sleep 30"),
    ] {
        let call = ToolCall {
            tool_call_id: id.into(),
            name: "shell".into(),
            arguments: json!({"command":["/bin/sh","-c",command]}),
            ..Default::default()
        };
        let request = ExecutionRequest {
            execution_id: format!("exec-{id}"),
            run_id: Some("continuity".into()),
            tool_call_id: Some(id.into()),
            command: vec!["/bin/sh".into(), "-c".into(), command.into()],
            backend_id: (id == "remote").then(|| "remote".into()),
            ..Default::default()
        };
        if id == "remote" {
            let directory = root.path().join("state/executions/exec-remote");
            fs::create_dir(&directory).unwrap();
            fs::write(
                directory.join("request.json"),
                serde_json::to_vec(&request).unwrap(),
            )
            .unwrap();
            fs::write(
                directory.join("backend.json"),
                serde_json::to_vec(&backend).unwrap(),
            )
            .unwrap();
            fs::write(
                directory.join("receipt.json"),
                serde_json::to_vec(&ExecutionReceipt {
                    execution_id: request.execution_id,
                    run_id: request.run_id,
                    tool_call_id: request.tool_call_id,
                    status: remote_status,
                    backend_id: Some("remote".into()),
                    backend_execution_id: Some("exec-remote".into()),
                    ..Default::default()
                })
                .unwrap(),
            )
            .unwrap();
        } else {
            executor.start(request).unwrap();
        }
        calls.push(call);
    }
    assert_eq!(
        executor
            .wait("exec-ready", Duration::from_secs(2))
            .unwrap()
            .status,
        ExecutionStatus::Completed
    );
    let mut response = Message::text("calls", MessageRole::Assistant, "");
    response.tool_calls = calls;
    harness
        .commit_reply(
            "continuity",
            &turn,
            &attempt,
            &crate::model::ModelReply {
                raw: json!({"tool_calls":"accepted"}),
                message: response,
                usage: Usage::default(),
                finish_reason: "tool_calls".into(),
            },
        )
        .unwrap();
    harness
        .inner
        .store
        .mutate_state("continuity", |tx, _| {
            for id in ["remote", "ready", "active"] {
                tx.execute(
                    crate::store::queries::START_TOOL,
                    params![id, format!("exec-{id}")],
                )?;
            }
            Ok(())
        })
        .unwrap();

    (root, executor, harness)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_remote_job_does_not_block_other_results_or_durable_cancellation() {
    let (root, executor, harness) = cancellation_fixture(ExecutionStatus::Running);
    let draining = harness.clone();
    let drain =
        tokio::spawn(async move { draining.drain_executions_for(Some("continuity")).await });
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let messages = harness.get_run("continuity").unwrap().messages;
        if messages
            .iter()
            .any(|message| message.tool_call_id.as_deref() == Some("ready"))
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "completed local work waited behind remote observation"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!drain.is_finished());
    while !root
        .path()
        .join("state/executions/exec-remote/operations")
        .exists()
    {
        assert!(
            Instant::now() < deadline,
            "fixture remote observation did not start"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let cancelling = harness.clone();
    let requested = tokio::time::timeout(
        Duration::from_secs(1),
        tokio::task::spawn_blocking(move || cancelling.cancel("continuity")),
    )
    .await
    .expect("cancel command waited for remote IO")
    .unwrap()
    .unwrap();
    assert_eq!(requested.status, RunStatus::Cancelling);
    for id in ["remote", "active"] {
        assert!(root
            .path()
            .join(format!("state/executions/exec-{id}/cancel"))
            .exists());
    }
    assert_eq!(
        fs::read(root.path().join("workspace/useful.txt")).unwrap(),
        b"useful"
    );
    fs::write(root.path().join("release"), b"continue").unwrap();
    tokio::time::timeout(Duration::from_secs(5), drain)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let final_state = harness.settle_stopped("continuity").await.unwrap();
    assert_eq!(final_state.status, RunStatus::Cancelled);
    for id in ["remote", "ready", "active"] {
        assert_eq!(
            final_state
                .messages
                .iter()
                .filter(|message| message.tool_call_id.as_deref() == Some(id))
                .count(),
            1
        );
    }
    assert_eq!(
        executor
            .receipt_snapshot("exec-remote")
            .unwrap()
            .unwrap()
            .status,
        ExecutionStatus::Cancelled
    );
    assert_eq!(
        executor
            .receipt_snapshot("exec-active")
            .unwrap()
            .unwrap()
            .status,
        ExecutionStatus::Cancelled
    );
    assert_eq!(
        executor
            .receipt_snapshot("exec-ready")
            .unwrap()
            .unwrap()
            .status,
        ExecutionStatus::Completed
    );
    assert_eq!(
        fs::read(root.path().join("workspace/active.txt")).unwrap(),
        b"started"
    );
}

#[tokio::test]
async fn published_background_results_leave_the_active_cancel_set_without_erasing_history() {
    for published in [true, false] {
        let root = tempfile::tempdir().unwrap();
        let executor = Arc::new(
            LocalExecutor::open(root.path().join("workspace"), root.path().join("state")).unwrap(),
        );
        let harness = Harness::open(root.path().join("harness.sqlite"), executor.clone()).unwrap();
        harness
            .submit_run(RunSpec {
                run_id: "history".into(),
                scope: Scope {
                    user_id: "owner".into(),
                    workspace_id: "research".into(),
                    ..Default::default()
                },
                model: ModelConfig {
                    base_url: "http://127.0.0.1:9/v1".into(),
                    model: "fixture".into(),
                    ..Default::default()
                },
                messages: vec![Message::text(
                    "goal",
                    MessageRole::User,
                    "Preserve completed scientific work",
                )],
                workspace_root: executor.workspace().root().to_string_lossy().into_owned(),
                ..Default::default()
            })
            .unwrap();
        assert!(!harness.should_stop("history").unwrap());
        let before = harness.get_run("history").unwrap();
        let (turn, attempt) = harness
            .begin_attempt(
                "history",
                before.revision,
                None,
                &json!({}),
                &before.spec.model,
            )
            .unwrap()
            .unwrap();
        let call = ToolCall {
            tool_call_id: "finished-work".into(),
            name: "job".into(),
            arguments: json!({"action":"start"}),
            ..Default::default()
        };
        let mut message = Message::text("start", MessageRole::Assistant, "");
        message.tool_calls.push(call.clone());
        harness
            .commit_reply(
                "history",
                &turn,
                &attempt,
                &crate::model::ModelReply {
                    raw: json!({"message":"start work"}),
                    message,
                    usage: Usage {
                        input_tokens: Some(1),
                        output_tokens: Some(1),
                        total_tokens: Some(2),
                        ..Default::default()
                    },
                    finish_reason: "tool_calls".into(),
                },
            )
            .unwrap();
        executor
            .start(ExecutionRequest {
                execution_id: "finished-work".into(),
                run_id: Some("history".into()),
                tool_call_id: Some(call.tool_call_id.clone()),
                command: vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    "printf preserved > result.txt; printf scientific-result".into(),
                ],
                ..Default::default()
            })
            .unwrap();
        let receipt = executor
            .wait("finished-work", Duration::from_secs(2))
            .unwrap();
        assert_eq!(receipt.status, ExecutionStatus::Completed);
        harness
            .inner
            .store
            .mutate_state("history", |tx, _| {
                tx.execute(
                    crate::store::queries::START_TOOL,
                    params![call.tool_call_id, "finished-work"],
                )?;
                Ok(())
            })
            .unwrap();
        let mut result = super::super::tool_value(&call, serde_json::to_value(&receipt).unwrap());
        result.execution_id = Some("finished-work".into());
        harness
            .commit_tool_result("history", &call, &result)
            .unwrap();
        harness
            .watch_job("history", &call, "finished-work")
            .unwrap();
        if published {
            harness.refresh_job("finished-work").unwrap();
        }
        let messages = harness.get_run("history").unwrap().messages;
        harness.pause("history").unwrap();
        let cancelled = harness.cancel("history").unwrap();
        if published {
            assert_eq!(
                cancelled.status,
                RunStatus::Cancelled,
                "an old published result was treated as active work"
            );
        } else {
            assert_eq!(
                cancelled.status,
                RunStatus::Cancelling,
                "unpublished job ownership was omitted from collection"
            );
            assert_eq!(
                harness.settle_stopped("history").await.unwrap().status,
                RunStatus::Cancelled
            );
            harness.refresh_job("finished-work").unwrap();
        }
        let after = harness.get_run("history").unwrap();
        assert_eq!(after.messages, messages);
        assert_eq!(after.turn_count, 1);
        assert_eq!(
            harness
                .run_usage_summary("history")
                .unwrap()
                .known_total_tokens,
            2
        );
        assert_eq!(
            executor
                .receipt_snapshot("finished-work")
                .unwrap()
                .unwrap()
                .status,
            ExecutionStatus::Completed
        );
        assert_eq!(
            fs::read(root.path().join("workspace/result.txt")).unwrap(),
            b"preserved"
        );
        let inbox = harness.job_inbox(None, 0, 50).unwrap();
        assert_eq!(inbox.items.len(), 1);
        assert_eq!(inbox.items[0].stdout.data, b"scientific-result");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_remote_cancellation_collects_recovered_unknown_outcome() {
    let (root, executor, harness) = cancellation_fixture(ExecutionStatus::Unknown);
    fs::write(root.path().join("fail-once"), b"first native cancel fails").unwrap();
    assert_eq!(
        harness.cancel("continuity").unwrap().status,
        RunStatus::Cancelling
    );
    let runner = harness.clone();
    let drive = tokio::spawn(async move { runner.drive("continuity").await });
    let deadline = Instant::now() + Duration::from_secs(2);
    while !root
        .path()
        .join("state/executions/exec-remote/operations")
        .exists()
    {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    let stopped_before_native_result = drive.is_finished();
    fs::write(root.path().join("release"), b"continue").unwrap();
    let result = tokio::time::timeout(Duration::from_secs(5), drive)
        .await
        .unwrap()
        .unwrap();
    assert!(
        !stopped_before_native_result,
        "cancellation owner exited before the native result recovered: {result:?}"
    );
    let done = result.unwrap();
    assert_eq!(done.status, RunStatus::Cancelled);
    assert_eq!(
        executor
            .receipt_snapshot("exec-remote")
            .unwrap()
            .unwrap()
            .status,
        ExecutionStatus::Cancelled
    );
    assert_eq!(done.turn_count, 1);
    assert!(!root.path().join("fail-once").exists());
    assert_eq!(
        fs::read_to_string(root.path().join("state/executions/exec-remote/operations"))
            .unwrap()
            .lines()
            .filter(|line| *line == "cancel")
            .count(),
        2
    );
    for id in ["remote", "ready", "active"] {
        assert_eq!(
            done.messages
                .iter()
                .filter(|message| message.tool_call_id.as_deref() == Some(id))
                .count(),
            1
        );
    }
    assert_eq!(
        fs::read(root.path().join("workspace/useful.txt")).unwrap(),
        b"useful"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopping_an_unknown_remote_cancellation_preserves_intent_for_the_next_owner() {
    let (root, executor, harness) = cancellation_fixture(ExecutionStatus::Unknown);
    assert_eq!(
        harness.cancel("continuity").unwrap().status,
        RunStatus::Cancelling
    );
    let runner = harness.clone();
    let drive = tokio::spawn(async move { runner.drive("continuity").await });
    let deadline = Instant::now() + Duration::from_secs(2);
    while !root
        .path()
        .join("state/executions/exec-remote/operations")
        .exists()
    {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    harness.begin_shutdown().unwrap();
    let stopped = tokio::time::timeout(Duration::from_secs(1), drive)
        .await
        .unwrap()
        .unwrap();
    assert!(stopped.is_err());
    assert_eq!(
        harness.get_run("continuity").unwrap().status,
        RunStatus::Cancelling
    );
    assert!(root
        .path()
        .join("state/executions/exec-remote/cancel")
        .exists());
    drop(harness);
    let reopened = Harness::open(root.path().join("harness.sqlite"), executor.clone()).unwrap();
    fs::write(root.path().join("release"), b"continue").unwrap();
    let finished = tokio::time::timeout(Duration::from_secs(5), reopened.drive("continuity"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(finished.status, RunStatus::Cancelled);
    assert_eq!(finished.turn_count, 1);
    for id in ["remote", "ready", "active"] {
        assert_eq!(
            finished
                .messages
                .iter()
                .filter(|message| message.tool_call_id.as_deref() == Some(id))
                .count(),
            1
        );
    }
    assert_eq!(
        fs::read(root.path().join("workspace/useful.txt")).unwrap(),
        b"useful"
    );
    assert_eq!(
        fs::read_to_string(root.path().join("state/executions/exec-remote/operations"))
            .unwrap()
            .lines()
            .filter(|line| *line == "cancel")
            .count(),
        1
    );
}
