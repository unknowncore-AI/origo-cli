use super::*;
use aros_execution::{ExecutorOptions, LocalExecutor};
use std::{collections::BTreeMap, fs, sync::Arc};

fn submit_tools(harness: &Harness, executor: &LocalExecutor, id: &str, calls: Vec<ToolCall>, max_turns: Option<u32>) {
    harness
        .submit_run(RunSpec {
            run_id: id.into(),
            scope: Scope {
                user_id: "owner".into(),
                workspace_id: "research".into(),
                ..Default::default()
            },
            domain: DomainRef {
                kind: DomainKind::ResearchStep,
                id: id.into(),
                session_id: Some(id.into()),
                loop_id: Some("agent_loop".into()),
                ..Default::default()
            },
            model: ModelConfig {
                base_url: "http://127.0.0.1:9/v1".into(),
                model: "never-called".into(),
                ..Default::default()
            },
            workspace_root: executor.workspace().root().to_string_lossy().into_owned(),
            working_directory: format!("Sessions/{id}/workspace"),
            tools: crate::builtin_tools(),
            budget: RunBudget { max_turns, ..Default::default() },
            messages: vec![Message::text(
                format!("goal-{id}"),
                MessageRole::User,
                "Preserve this Session's work",
            )],
            ..Default::default()
        })
        .unwrap();
    assert!(!harness.should_stop(id).unwrap());
    let before = harness.get_run(id).unwrap();
    let (turn, attempt) = harness
        .begin_attempt(id, before.revision, None, &json!({}), &before.spec.model)
        .unwrap()
        .unwrap();
    let mut message = Message::text(format!("calls-{id}"), MessageRole::Assistant, "");
    message.tool_calls = calls;
    harness
        .commit_reply(
            id,
            &turn,
            &attempt,
            &crate::model::ModelReply {
                raw: json!({"fixture":"accepted tool calls"}),
                message,
                usage: Usage::default(),
                finish_reason: "tool_calls".into(),
            },
        )
        .unwrap();
}

async fn native_status(executor: &LocalExecutor, id: &str, expected: ExecutionStatus) {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let receipt = executor.receipt_snapshot(id).unwrap().unwrap();
        if receipt.status == expected {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "expected {expected:?}: {receipt:?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

// Panic cleanup keeps a failed regression from leaving paused native children.
struct Workloads(Arc<LocalExecutor>, Vec<String>);
impl Drop for Workloads {
    fn drop(&mut self) {
        for id in &self.1 {
            let _ = self.0.request_cancel(id);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg(unix)]
async fn tool_result_survives_temporary_sqlite_write_lock() {
    let root = tempfile::tempdir().unwrap();
    let executor = Arc::new(LocalExecutor::open(
        root.path().join("workspace"), root.path().join("execution"),
    ).unwrap());
    let path = root.path().join("harness.sqlite");
    let harness = Harness::open(&path, executor.clone()).unwrap();
    let id = "tool-result-lock";
    let call_id = "single-effect";
    let execution_id = format!("exec-{call_id}");
    let _workloads = Workloads(executor.clone(), vec![execution_id.clone()]);
    submit_tools(&harness, &executor, id, vec![ToolCall {
        tool_call_id: call_id.into(), name: "shell".into(),
        arguments: json!({"command":["/bin/sh", "-c",
            "printf once >> effects; touch ready; while [ ! -e release ]; do sleep .02; done; printf saved-output"],
            "timeout_ms":15000}),
        ..Default::default()
    }], Some(1));
    let directory = executor.workspace().root().join(format!("Sessions/{id}/workspace"));
    fs::create_dir_all(&directory).unwrap();
    let owner = harness.clone();
    let driver = tokio::spawn(async move { owner.drive(id).await });
    let deadline = Instant::now() + Duration::from_secs(5);
    while !directory.join("ready").exists() {
        if Instant::now() >= deadline {
            let snapshot = harness.get_run(id).unwrap();
            panic!("local tool did not start: status={:?}, wait={:?}, latest={:?}, execution={:?}",
                   snapshot.status, snapshot.waiting_reason, snapshot.messages.last(),
                   executor.receipt_snapshot(&execution_id));
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let lock = rusqlite::Connection::open(&path).unwrap();
    lock.execute_batch("BEGIN IMMEDIATE").unwrap();
    fs::write(directory.join("release"), b"finish").unwrap();
    native_status(&executor, &execution_id, ExecutionStatus::Completed).await;
    tokio::time::sleep(Duration::from_millis(5300)).await;
    let exited_while_locked = driver.is_finished();
    lock.execute_batch("ROLLBACK").unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(3), driver).await.unwrap().unwrap();
    let snapshot = harness.get_run(id).unwrap();
    let events = harness.read_events(id, 0, 100).unwrap();
    let results = snapshot.messages.iter().filter(|message|
        message.role == MessageRole::Tool && message.tool_call_id.as_deref() == Some(call_id)).count();
    let active = harness.inner.driving.lock().unwrap().contains(id);
    let effect = fs::read(directory.join("effects")).unwrap();
    let receipt = executor.receipt_snapshot(&execution_id).unwrap().unwrap();
    println!("{}", json!({"driver_exited_while_locked":exited_while_locked,
        "driver_error":outcome.as_ref().err().map(ToString::to_string), "active_driver":active,
        "run_status":snapshot.status,"waiting_reason":snapshot.waiting_reason,
        "tool_results":results,"tool_completed_events":events.iter().filter(|event|event.kind == RunEventKind::ToolCompleted).count(),
        "execution_status":receipt.status,"effect":String::from_utf8_lossy(&effect)}));
    assert_eq!(effect, b"once");
    assert_eq!(receipt.status, ExecutionStatus::Completed);
    assert!(outcome.is_ok(), "a completed tool must retain its driver until the result is saved: {outcome:?}");
    assert_eq!(results, 1);
    assert!(!active);
}

#[test]
fn concurrent_session_tools_leave_workers_for_files_controls_and_recovered_results() {
    tokio::runtime::Builder::new_multi_thread().worker_threads(2).max_blocking_threads(2)
        .enable_all().build().unwrap().block_on(async {
        let root = tempfile::tempdir().unwrap();
        let executor = Arc::new(LocalExecutor::open_with_options(
            root.path().join("workspace"), root.path().join("execution"),
            ExecutorOptions { max_concurrent: 8, ..Default::default() },
        ).unwrap());
        let path = root.path().join("harness.sqlite");
        let harness = Harness::open(&path, executor.clone()).unwrap();
        let mut workloads = Workloads(executor.clone(), Vec::new());
        for index in 0..8 {
            let id = format!("session-{index}");
            let call_id = format!("call-{index}");
            let execution_id = if index < 4 { format!("exec-{call_id}") } else { format!("background-{index}") };
            let command = vec!["/bin/sh".into(), "-c".into(),
                format!("printf once >> effects; touch ready; while [ ! -e release ]; do sleep .03; done; printf result-{index}")];
            let call = ToolCall {
                tool_call_id: call_id.clone(), name: if index < 4 { "shell" } else { "job" }.into(),
                arguments: if index < 4 { json!({"command":command,"timeout_ms":15000}) }
                    else { json!({"action":"wait","execution_id":execution_id,"wait_ms":15000}) },
                ..Default::default()
            };
            submit_tools(&harness, &executor, &id, vec![call], None);
            let source = if index < 4 { call_id } else { format!("source-{index}") };
            if index >= 4 {
                harness.watch_job(&id, &ToolCall { tool_call_id: source.clone(), ..Default::default() }, &execution_id).unwrap();
            }
            executor.start(ExecutionRequest {
                execution_id: execution_id.clone(), run_id: Some(id.clone()), tool_call_id: Some(source),
                command, cwd: format!("Sessions/{id}/workspace"), timeout_ms: Some(15000),
                ..Default::default()
            }).unwrap();
            workloads.1.push(execution_id);
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        // A child can write its marker before the supervisor publishes its PID.
        while !workloads.1.iter().enumerate().all(|(index, id)| {
            executor.workspace().root().join(format!("Sessions/session-{index}/workspace/ready")).exists()
                && executor.receipt_snapshot(id).unwrap().is_some_and(|r| r.status == ExecutionStatus::Running && r.pid.is_some())
        }) {
            assert!(Instant::now() < deadline, "native computations did not start");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let identities: Vec<_> = workloads.1.iter().map(|id| executor.receipt_snapshot(id).unwrap().unwrap().pid).collect();
        let mut workers = BTreeMap::new();
        for index in 0..8 {
            let owner = harness.clone();
            workers.insert(index, tokio::spawn(async move { owner.process_pending_tools(&format!("session-{index}")).await }));
        }
        // The earlier shell calls have entered their native wait before another
        // Session needs this same small blocking pool for filesystem/state IO.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !(0..2).all(|index| harness.read_events(&format!("session-{index}"), 0, 100).unwrap().iter().any(|e| e.kind == RunEventKind::ToolStarted)) {
            assert!(Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        submit_tools(&harness, &executor, "peer", vec![ToolCall {
            tool_call_id: "independent-write".into(), name: "write_file".into(),
            arguments: json!({"path":"progress.txt","content":"independent work","expected_sha256":""}),
            ..Default::default()
        }], None);
        let started = Instant::now();
        tokio::time::timeout(Duration::from_millis(500), harness.process_pending_tools("peer"))
            .await.expect("native waits occupied the shared blocking workers").unwrap();
        eprintln!("eight active Session tools, two blocking workers: independent file completed in {:?}", started.elapsed());
        assert_eq!(fs::read(executor.workspace().root().join("Sessions/peer/workspace/progress.txt")).unwrap(), b"independent work");

        let scope = harness.get_run("session-0").unwrap().spec.scope;
        for (index, action, expected) in [
            (0, RunDomainAction::Pause, ExecutionStatus::Running),
            (1, RunDomainAction::Cancel, ExecutionStatus::Cancelled),
            (4, RunDomainAction::Pause, ExecutionStatus::Running),
        ] {
            let request = RunDomainControlRequest { command_id: format!("control-{index}"), scope: scope.clone(), session_id: format!("session-{index}"), action, ..Default::default() };
            tokio::time::timeout(Duration::from_millis(500), harness.blocking(move |h| h.control_domain(request)))
                .await.expect("another Session's native wait delayed durable control").unwrap();
            native_status(&executor, &workloads.1[index], expected).await;
        }
        for id in &workloads.1[2..] { assert_eq!(executor.receipt_snapshot(id).unwrap().unwrap().status, ExecutionStatus::Running); }
        for index in [0, 4] {
            let session_id = format!("session-{index}");
            fs::write(executor.workspace().root().join(format!("Sessions/{session_id}/workspace/release")), b"finish").unwrap();
            native_status(&executor, &workloads.1[index], ExecutionStatus::Completed).await;
            tokio::time::timeout(Duration::from_secs(5), workers.remove(&index).unwrap()).await.unwrap().unwrap().unwrap();
            harness.refresh_jobs().unwrap();
            assert_eq!(harness.get_run(&session_id).unwrap().status, RunStatus::Paused);
            if index == 4 {
                let saved = harness.job_inbox(Some(&session_id), 0, 10).unwrap().items;
                assert_eq!(saved.len(), 1);
                assert_eq!(saved[0].origin_tool_call_id, "source-4");
                assert_eq!(saved[0].stdout.data, b"result-4");
            }
            harness.control_domain(RunDomainControlRequest {
                command_id: format!("resume-{index}"), scope: scope.clone(),
                session_id: session_id.clone(), action: RunDomainAction::Resume, ..Default::default()
            }).unwrap();
            let owner = harness.clone();
            workers.insert(index, tokio::spawn(async move { owner.process_pending_tools(&session_id).await }));
        }
        for index in [1, 2, 3, 5, 6, 7] {
            fs::write(executor.workspace().root().join(format!("Sessions/session-{index}/workspace/release")), b"finish").unwrap();
        }
        for (_, worker) in workers { tokio::time::timeout(Duration::from_secs(5), worker).await.unwrap().unwrap().unwrap(); }
        for (index, id) in workloads.1.iter().enumerate() {
            let expected = if index == 1 { ExecutionStatus::Cancelled } else { ExecutionStatus::Completed };
            native_status(&executor, id, expected).await;
            assert_eq!(executor.receipt_snapshot(id).unwrap().unwrap().pid, identities[index]);
            assert_eq!(fs::read(executor.workspace().root().join(format!("Sessions/session-{index}/workspace/effects"))).unwrap(), b"once");
        }
        harness.process_pending_tools("session-0").await.unwrap();
        let resumed = harness.get_run("session-0").unwrap();
        let replies: Vec<_> = resumed.messages.iter().filter(|message|
            message.role == MessageRole::Tool && message.tool_call_id.as_deref() == Some("call-0")).collect();
        assert_eq!(replies.len(), 1);
        assert!(serde_json::to_string(&replies[0].content).unwrap().contains("result-0"));
        harness.refresh_jobs().unwrap();
        let results = harness.job_inbox(None, 0, 100).unwrap().items;
        assert_eq!(results.len(), 4);
        for result in &results {
            assert_eq!(result.domain.session_id.as_deref(), Some(result.origin_run_id.as_str()));
            let delivery = JobDeliveryRequest { command_id: format!("deliver-{}", result.receipt.execution_id), target_run_id: result.origin_run_id.clone() };
            harness.deliver_job(&result.delivery_id, delivery.clone()).unwrap();
            harness.deliver_job(&result.delivery_id, delivery).unwrap();
        }
        drop(harness);
        let reopened = Harness::open(&path, executor.clone()).unwrap();
        assert!(reopened.pending_job_ids(None, 100).unwrap().is_empty());
        for result in results {
            let retained = reopened.job_result(&result.delivery_id).unwrap();
            assert_eq!(retained.receipt, result.receipt);
            assert_eq!(retained.delivered_to_run_id.as_deref(), Some(result.origin_run_id.as_str()));
            assert_eq!(retained.sequence, result.sequence);
        }
    });
}
