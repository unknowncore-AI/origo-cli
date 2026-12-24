use super::*;
use aros_execution::LocalExecutor;
use serde_json::json;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

fn spec(executor: &LocalExecutor, id: &str, agent_loop: &str, project: &str) -> RunSpec {
    RunSpec {
        run_id: id.into(),
        scope: Scope {
            user_id: "user".into(),
            workspace_id: "workspace".into(),
            project_id: Some(project.into()),
        },
        domain: DomainRef {
            kind: DomainKind::ResearchStep,
            id: id.into(),
            session_id: Some("session".into()),
            loop_id: Some(agent_loop.into()),
            ..Default::default()
        },
        model: ModelConfig {
            base_url: "http://127.0.0.1:9/v1".into(),
            model: "never-called".into(),
            ..Default::default()
        },
        workspace_root: executor.workspace().root().to_string_lossy().into(),
        messages: vec![Message::text(
            format!("goal-{id}"),
            MessageRole::User,
            "Preserve the original Loop",
        )],
        ..Default::default()
    }
}

fn watch(harness: &Harness, executor: &LocalExecutor, run: &str, id: &str, command: &str) {
    harness
        .watch_job(
            run,
            &ToolCall {
                tool_call_id: format!("call-{id}"),
                ..Default::default()
            },
            id,
        )
        .unwrap();
    executor
        .start(ExecutionRequest {
            execution_id: id.into(),
            run_id: Some(run.into()),
            tool_call_id: Some(format!("call-{id}")),
            command: vec!["sh".into(), "-c".into(), command.into()],
            ..Default::default()
        })
        .unwrap();
}

fn wait_status(executor: &LocalExecutor, id: &str, expected: ExecutionStatus) {
    let limit = Instant::now() + Duration::from_secs(5);
    loop {
        let receipt = executor.receipt(id).unwrap().unwrap();
        if receipt.status == expected {
            return;
        }
        assert!(
            Instant::now() < limit,
            "expected {expected:?}, got {receipt:?}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn task_jobs_keep_successors_and_bind_pagination_to_the_original_selection() {
    let root = tempfile::tempdir().unwrap();
    let executor = Arc::new(LocalExecutor::open(root.path().join("workspace"), root.path().join("execution")).unwrap());
    let harness = Harness::open(root.path().join("harness.sqlite"), executor.clone()).unwrap();
    let scope = spec(&executor, "first", "agent_loop-one", "project").scope;
    for (run, domain, agent_loop, project) in [
        ("first", "memory-original", "agent_loop-one", "project"),
        ("successor", "memory-original", "agent_loop-one", "project"),
        ("other-task", "memory-other", "agent_loop-one", "project"),
        ("other-agent_loop", "memory-original", "agent_loop-two", "project"),
        ("other-project", "memory-original", "agent_loop-one", "another-project"),
    ] {
        let mut request = spec(&executor, run, agent_loop, project);
        request.domain.kind = DomainKind::ResearchTask;
        request.domain.id = domain.into();
        harness.submit_run(request).unwrap();
        harness.pause(run).unwrap();
        watch(&harness, &executor, run, &format!("job-{run}"), "printf 'kept result'");
        wait_status(&executor, &format!("job-{run}"), ExecutionStatus::Completed);
    }
    harness.refresh_jobs().unwrap();
    let first = harness.jobs_in_domain(&scope, "session", Some("agent_loop-one"), "memory-original", false, None, 1).unwrap();
    assert!(first.has_more);
    assert_eq!(first.items[0].origin_run_id, "first");
    assert_eq!(first.producer_runs.len(), 2);
    assert!(first.producer_runs.iter().all(|run| run.domain.as_ref().is_some_and(|domain| domain.kind == DomainKind::ResearchTask && domain.id == "memory-original")));
    assert!(first.producer_runs.iter().all(|run| ["first", "successor"].contains(&run.run_id.as_str())));
    assert!(harness.jobs_in_domain(&scope, "session", Some("agent_loop-one"), "memory-other", false,
        first.next_after.as_deref(), 1).is_err());
    assert!(harness.jobs_in_domain(&scope, "session", Some("agent_loop-two"), "memory-original", false,
        first.next_after.as_deref(), 1).is_err());
    let second = harness.jobs_in_domain(&scope, "session", Some("agent_loop-one"), "memory-original", false,
        first.next_after.as_deref(), 1).unwrap();
    assert!(!second.has_more);
    assert_eq!(second.items.len(), 1);
    assert_eq!(second.items[0].origin_run_id, "successor");
    assert_eq!(harness.jobs(&scope, "session", Some("agent_loop-one"), false, None, 100).unwrap().items.len(), 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_job_output_keeps_terminal_delivery_and_available_stream() {
    let root = tempfile::tempdir().unwrap();
    let executor = Arc::new(LocalExecutor::open(root.path().join("workspace"), root.path().join("execution")).unwrap());
    let path = root.path().join("harness.sqlite");
    let harness = Harness::open(&path, executor.clone()).unwrap();
    for (run, job) in [("owner", "a-original"), ("independent", "b-other")] {
        harness.submit_run(spec(&executor, run, "loop", "project")).unwrap();
        harness.pause(run).unwrap();
        watch(&harness, &executor, run, job, "printf preserved; printf detail >&2");
        wait_status(&executor, job, ExecutionStatus::Completed);
    }
    let original_receipt = executor.receipt_snapshot("a-original").unwrap().unwrap();
    let stderr_path = root.path().join("execution/executions/a-original/stderr");
    std::fs::remove_file(&stderr_path).unwrap();
    harness.refresh_jobs().unwrap();
    let inbox = harness.job_inbox(Some("session"), 0, 10).unwrap();
    assert_eq!(inbox.items.len(), 2);
    let original = inbox.items.iter().find(|result| result.receipt.execution_id == "a-original").unwrap();
    assert_eq!(original.receipt, original_receipt);
    assert_eq!(original.stdout.data, b"preserved");
    assert_eq!(original.origin_run_id, "owner");
    assert!(!original.output_errors.as_ref().unwrap()["stderr"].retryable);
    assert!(inbox.items.iter().find(|result| result.receipt.execution_id == "b-other").unwrap().output_errors.is_none());
    for arguments in [json!({"action":"collect", "execution_id":"a-original"}),
        json!({"action":"output", "execution_id":"a-original", "stream":"stderr"})] {
        let result = crate::job_tools::invoke(&harness, "owner", &ToolCall {
            tool_call_id: "read-original".into(), name: "job".into(), arguments, ..Default::default()
        }).await.unwrap();
        assert!(result.is_error);
        assert_eq!(result.execution_id.as_deref(), Some("a-original"));
        let ContentBlock::Text { text } = &result.content[0] else { panic!("missing result") };
        let value: serde_json::Value = serde_json::from_str(text).unwrap();
        assert_eq!(value["status"], "completed");
        assert_eq!(value["exit_code"], 0);
        assert_eq!(value["output_errors"]["stderr"]["retryable"], false);
        if value["action"] == "collect" {
            assert_eq!(value["stdout_output"]["text"], "preserved");
            assert!(value["stderr_output"].is_null());
        }
    }
    harness.deliver_own_jobs("owner").unwrap();
    harness.deliver_own_jobs("owner").unwrap();
    let events = harness.read_events("owner", 0, 100).unwrap();
    assert_eq!(events.iter().filter(|event| event.data["job_delivery_id"] == original.delivery_id).count(), 1);
    assert_eq!(harness.get_run("owner").unwrap().status, RunStatus::Paused);
    drop(harness);
    let reopened = Harness::open(&path, executor.clone()).unwrap();
    assert_eq!(reopened.get_run("owner").unwrap().status, RunStatus::Paused);
    reopened.resume("owner").unwrap();
    reopened.apply_inputs("owner").unwrap();
    let current = reopened.get_run("owner").unwrap();
    let messages: Vec<_> = current.messages.iter().filter(|message| message.message_id == original.delivery_id).collect();
    assert_eq!(messages.len(), 1);
    let ContentBlock::Text { text } = &messages[0].content[0] else { panic!("missing delivery") };
    let value: serde_json::Value = serde_json::from_str(text).unwrap();
    assert_eq!(value["stdout"]["text"], "preserved");
    assert!(value["stderr"].get("text").is_none());
    assert_eq!(value["stderr"]["error"]["code"], "execution_output_unavailable");
    assert_eq!(current.turn_count, 0);
    std::fs::write(stderr_path, b"detail").unwrap();
    let result = crate::job_tools::invoke(&reopened, "owner", &ToolCall {
        tool_call_id: "reread-original".into(), name: "job".into(),
        arguments: value["stderr"]["error"]["details"]["read"]["arguments"].clone(), ..Default::default()
    }).await.unwrap();
    assert!(!result.is_error);
    assert_eq!(result.execution_id.as_deref(), Some("a-original"));
    let ContentBlock::Text { text } = &result.content[0] else { panic!("missing reread") };
    let value: serde_json::Value = serde_json::from_str(text).unwrap();
    assert_eq!(value["output"]["text"], "detail");
    assert_eq!(executor.receipt_snapshot("a-original").unwrap().unwrap(), original_receipt);
    assert_eq!(reopened.job_result(&original.delivery_id).unwrap().delivered_to_run_id.as_deref(), Some("owner"));
    let pending = reopened.job_inbox(Some("session"), 0, 10).unwrap();
    assert_eq!(pending.items.len(), 1);
    assert_eq!(pending.items[0].receipt.execution_id, "b-other");
}

#[test]
fn loop_jobs_keep_ownership_and_pending_consumption_until_applied() {
    let root = tempfile::tempdir().unwrap();
    let executor = Arc::new(
        LocalExecutor::open(root.path().join("workspace"), root.path().join("execution")).unwrap(),
    );
    let harness = Harness::open(root.path().join("harness.sqlite"), executor.clone()).unwrap();
    let scope = spec(&executor, "owner", "agent_loop-one", "project").scope;
    for (run, agent_loop, project) in [
        ("owner", "agent_loop-one", "project"),
        ("next-step", "agent_loop-one", "project"),
        ("next-agent_loop", "agent_loop-two", "project"),
        ("foreign", "agent_loop-one", "another-project"),
    ] {
        harness
            .submit_run(spec(&executor, run, agent_loop, project))
            .unwrap();
        harness.pause(run).unwrap();
    }
    watch(
        &harness,
        &executor,
        "owner",
        "finished",
        "printf 'retained measurement'",
    );
    watch(
        &harness,
        &executor,
        "foreign",
        "foreign-result",
        "printf 'other project'",
    );
    wait_status(&executor, "finished", ExecutionStatus::Completed);
    wait_status(&executor, "foreign-result", ExecutionStatus::Completed);
    harness.refresh_jobs().unwrap();
    assert!(harness
        .jobs(&scope, "session", Some("agent_loop-two"), true, None, 1)
        .unwrap()
        .items
        .is_empty());
    let page = harness
        .jobs(&scope, "session", Some("agent_loop-one"), true, None, 1)
        .unwrap();
    {
        let db = harness.inner.store.reader().unwrap();
        let sql = format!(
            "EXPLAIN QUERY PLAN {}",
            crate::store::queries::SCOPED_JOBS.sqlite
        );
        let mut query = db
            .prepare(Sql::new("scope job query plan", &sql, ""))
            .unwrap();
        let plan = query
            .query_map(
                params![
                    "user",
                    "workspace",
                    "project",
                    "session",
                    "agent_loop-one",
                    true,
                    Option::<String>::None,
                    100,
                    Option::<String>::None,
                    Option::<String>::None
                ],
                |row| row.get::<_, String>(3),
            )
            .unwrap()
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap()
            .join("\n");
        assert!(plan.contains("job_watches_by_run"), "{plan}");
        assert!(
            !plan.contains("SCAN n") && !plan.contains("SCAN w"),
            "{plan}"
        );
        let sql = format!(
            "EXPLAIN QUERY PLAN {}",
            crate::store::queries::JOB_PRODUCERS.sqlite
        );
        let mut query = db
            .prepare(Sql::new("scope producer query plan", &sql, ""))
            .unwrap();
        let plan = query
            .query_map(
                params!["user", "workspace", "project", "session", "agent_loop-one", Option::<String>::None, Option::<String>::None],
                |row| row.get::<_, String>(3),
            )
            .unwrap()
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap()
            .join("\n");
        assert!(plan.contains("job_producers_by_domain"), "{plan}");
    }
    assert_eq!(page.items.len(), 1);
    assert!(!page.has_more);
    assert_eq!(page.producer_runs.len(), 2);
    let delivery = page.items[0].delivery.as_ref().unwrap();
    assert_eq!(delivery.stdout.data, b"retained measurement");
    assert_eq!(
        harness
            .job_inbox_scoped(&scope, "session", Some("agent_loop-one"), 0, 100)
            .unwrap()
            .items
            .len(),
        1
    );
    harness.cancel("owner").unwrap();
    assert_eq!(
        harness.get_run("owner").unwrap().status,
        RunStatus::Cancelled
    );
    assert!(harness
        .deliver_job(
            &delivery.delivery_id,
            JobDeliveryRequest {
                command_id: "wrong-agent_loop".into(),
                target_run_id: "next-agent_loop".into()
            }
        )
        .is_err());
    harness
        .deliver_job(
            &delivery.delivery_id,
            JobDeliveryRequest {
                command_id: "next-step-delivery".into(),
                target_run_id: "next-step".into(),
            },
        )
        .unwrap();
    let pending = harness
        .jobs(&scope, "session", Some("agent_loop-one"), true, None, 100)
        .unwrap();
    assert_eq!(pending.items.len(), 1);
    assert!(pending.items[0].delivery_pending);
    harness.cancel("next-step").unwrap();
    harness
        .submit_run(spec(&executor, "recovery", "agent_loop-one", "project"))
        .unwrap();
    harness.pause("recovery").unwrap();
    let forwarded = harness
        .deliver_job(
            &delivery.delivery_id,
            JobDeliveryRequest {
                command_id: "recover-undelivered".into(),
                target_run_id: "recovery".into(),
            },
        )
        .unwrap();
    assert_eq!(forwarded.delivered_to_run_id.as_deref(), Some("recovery"));
    assert_eq!(
        harness.get_run("next-step").unwrap().status,
        RunStatus::Cancelled
    );
    harness.apply_inputs("recovery").unwrap();
    assert!(harness
        .jobs(&scope, "session", Some("agent_loop-one"), true, None, 100)
        .unwrap()
        .items
        .is_empty());
    // The final producer still prevents Loop End, independently of pagination.
    assert_eq!(
        harness
            .jobs(&scope, "session", Some("agent_loop-one"), true, None, 1)
            .unwrap()
            .producer_runs
            .len(),
        1
    );
}

#[test]
fn preparation_results_reach_explicit_loop_recipients_without_moving_execution() {
    let root = tempfile::tempdir().unwrap();
    let executor = Arc::new(LocalExecutor::open(root.path().join("workspace"), root.path().join("execution")).unwrap());
    let path = root.path().join("harness.sqlite");
    let harness = Harness::open(&path, executor.clone()).unwrap();
    let mut preparation = spec(&executor, "preparation", "first-loop", "project");
    preparation.domain.kind = DomainKind::ResearchTask;
    preparation.domain.loop_id = None;
    harness.submit_run(preparation.clone()).unwrap();
    harness.pause("preparation").unwrap();
    for id in ["prepared-data", "prepared-notes"] {
        watch(&harness, &executor, "preparation", id, "printf 'original observation'");
        wait_status(&executor, id, ExecutionStatus::Completed);
    }
    harness.refresh_jobs().unwrap();
    let results = harness.job_inbox(Some("session"), 0, 10).unwrap().items;
    assert_eq!(results.len(), 2);
    let request = CreateRunRequest {
        command_id: "first-core-with-preparation".into(),
        spec: spec(&executor, "first-core", "first-loop", "project"),
        initial_job_deliveries: vec![results[0].delivery_id.clone()],
        initial_context_refresh: None,
    };
    assert!(harness.submit_command(request.clone()).is_err());
    let original = harness.cancel("preparation").unwrap();
    let mut foreign = request.clone();
    foreign.command_id = "foreign-project".into();
    foreign.spec.scope.project_id = Some("another-project".into());
    assert!(harness.submit_command(foreign).is_err());
    let core = harness.submit_command(request.clone()).unwrap();
    assert_eq!(core.messages.iter().filter(|message| message.message_id == results[0].delivery_id).count(), 1);
    assert_eq!(harness.submit_command(request).unwrap().spec, core.spec);
    harness.pause("first-core").unwrap();
    drop(harness);
    let reopened = Harness::open(&path, executor.clone()).unwrap();
    let delivery = JobDeliveryRequest { command_id: "late-preparation".into(), target_run_id: "first-core".into() };
    let received = reopened.deliver_job(&results[1].delivery_id, delivery.clone()).unwrap();
    assert_eq!(reopened.deliver_job(&results[1].delivery_id, delivery).unwrap(), received);
    assert_eq!(reopened.get_run("first-core").unwrap().status, RunStatus::Paused);
    for result in results {
        let saved = reopened.job_result(&result.delivery_id).unwrap();
        assert_eq!(saved.origin_run_id, "preparation");
        assert_eq!(saved.domain, preparation.domain);
        assert_eq!(saved.receipt, result.receipt);
        assert_eq!(saved.stdout, result.stdout);
    }
    assert_eq!(reopened.get_run("preparation").unwrap(), original);
    assert!(!same_loop(&preparation.domain, &core.spec.domain));
}

// A failed assertion must leave the execution directory in place until the
// supervisors have seen the cancellations, including for paused children.
struct CancelOnPanic<'a>(&'a LocalExecutor, &'a [&'a str]);

impl Drop for CancelOnPanic<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            for id in self.1 {
                if self.0.cancel(id).is_ok() {
                    let _ = self.0.wait(id, Duration::from_secs(5));
                }
            }
        }
    }
}

#[test]
fn manual_job_pause_survives_session_resume_and_an_old_job_resume() {
    let root = tempfile::tempdir().unwrap();
    let executor = Arc::new(
        LocalExecutor::open(root.path().join("workspace"), root.path().join("execution")).unwrap(),
    );
    let harness = Harness::open(root.path().join("harness.sqlite"), executor.clone()).unwrap();
    let run = spec(&executor, "owner", "agent_loop-one", "project");
    let scope = run.scope.clone();
    harness.submit_run(run).unwrap();
    harness
        .submit_run(spec(&executor, "foreign", "agent_loop-two", "other-project"))
        .unwrap();
    let _jobs = CancelOnPanic(&executor, &["owned", "foreign"]);
    watch(
        &harness,
        &executor,
        "owner",
        "owned",
        "while :; do echo tick; sleep 0.02; done",
    );
    watch(
        &harness,
        &executor,
        "foreign",
        "foreign",
        "while :; do echo tick; sleep 0.02; done",
    );
    wait_status(&executor, "owned", ExecutionStatus::Running);
    wait_status(&executor, "foreign", ExecutionStatus::Running);
    let domain = |id: &str, action| RunDomainControlRequest {
        command_id: id.into(),
        scope: scope.clone(),
        session_id: "session".into(),
        action,
        ..Default::default()
    };
    let manual = |id: &str, action| JobControlRequest {
        command_id: id.into(),
        scope: scope.clone(),
        session_id: "session".into(),
        execution_ids: Some(vec!["owned".into()]),
        action,
        ..Default::default()
    };
    harness
        .control_jobs(manual("pause-one", JobControlAction::Pause))
        .unwrap();
    wait_status(&executor, "owned", ExecutionStatus::Paused);
    assert_eq!(
        executor.receipt("foreign").unwrap().unwrap().status,
        ExecutionStatus::Running
    );
    let before = executor
        .read_output("owned", OutputStream::Stdout, 0, 65536)
        .unwrap()
        .total_bytes;
    std::thread::sleep(Duration::from_millis(120));
    assert_eq!(
        executor
            .read_output("owned", OutputStream::Stdout, 0, 65536)
            .unwrap()
            .total_bytes,
        before
    );
    let pid = executor.receipt("owned").unwrap().unwrap().pid;
    harness.control_domain(domain("session-pause", RunDomainAction::Pause)).unwrap();
    harness.control_domain(domain("session-resume", RunDomainAction::Resume)).unwrap();
    let receipt = executor.receipt("owned").unwrap().unwrap();
    assert_eq!(receipt.status, ExecutionStatus::Paused);
    assert_eq!(executor.job_control("owned", Some(&receipt)).unwrap().requested_action, Some(JobControlAction::Pause));
    harness
        .control_jobs(manual("resume-one", JobControlAction::Resume))
        .unwrap();
    wait_status(&executor, "owned", ExecutionStatus::Running);
    harness
        .control_jobs(manual("pause-two", JobControlAction::Pause))
        .unwrap();
    wait_status(&executor, "owned", ExecutionStatus::Paused);
    harness
        .control_jobs(manual("resume-one", JobControlAction::Resume))
        .unwrap();
    std::thread::sleep(Duration::from_millis(40));
    assert_eq!(
        executor.receipt("owned").unwrap().unwrap().status,
        ExecutionStatus::Paused
    );
    assert_eq!(executor.receipt("owned").unwrap().unwrap().pid, pid);
    harness
        .control_jobs(JobControlRequest {
            command_id: "cancel-agent_loop".into(),
            scope: scope.clone(),
            session_id: "session".into(),
            loop_id: Some("agent_loop-one".into()),
            origin_run_id: None,
            execution_ids: None,
            action: JobControlAction::Cancel,
        })
        .unwrap();
    wait_status(&executor, "owned", ExecutionStatus::Cancelled);
    assert_eq!(
        executor.receipt("foreign").unwrap().unwrap().status,
        ExecutionStatus::Running
    );
    executor.cancel("foreign").unwrap();
    wait_status(&executor, "foreign", ExecutionStatus::Cancelled);
}

#[test]
fn terminal_runs_keep_owned_native_work_visible_and_controllable() {
    let root = tempfile::tempdir().unwrap();
    let executor = Arc::new(
        LocalExecutor::open(root.path().join("workspace"), root.path().join("execution")).unwrap(),
    );
    let harness = Harness::open(root.path().join("harness.sqlite"), executor.clone()).unwrap();
    let run = spec(&executor, "finished-owner", "agent_loop-one", "project");
    let scope = run.scope.clone();
    harness.submit_run(run).unwrap();
    let _jobs = CancelOnPanic(&executor, &["native-one", "native-two", "human-terminal"]);
    for (id, run) in [
        ("native-one", Some("finished-owner")),
        ("native-two", Some("finished-owner")),
        ("human-terminal", None),
    ] {
        executor
            .start(ExecutionRequest {
                execution_id: id.into(),
                run_id: run.map(str::to_owned),
                command: vec![
                    "sh".into(),
                    "-c".into(),
                    "while :; do sleep .03; done".into(),
                ],
                ..Default::default()
            })
            .unwrap();
        wait_status(&executor, id, ExecutionStatus::Running);
    }
    // Existing Runs may have ended before their native children. Ownership
    // comes from the original Run, never today's current Loop or a watch.
    harness
        .inner
        .store
        .mutate_state("finished-owner", |tx, state| {
            state.status = RunStatus::Completed;
            crate::store::emit(
                tx,
                state,
                RunEventKind::Completed,
                serde_json::json!({"reason":"finished_step"}),
            )
        })
        .unwrap();
    assert_eq!(
        harness.get_run("finished-owner").unwrap().status,
        RunStatus::Completed
    );
    let view = || {
        harness
            .jobs(&scope, "session", Some("agent_loop-one"), true, Some("zzz"), 1)
            .unwrap()
    };
    let page = view();
    assert!(page.items.is_empty() && page.producer_runs.is_empty());
    assert_eq!(
        page.active_executions.len(),
        2,
        "native work is independent of background pagination"
    );
    assert!(harness
        .jobs(&scope, "session", Some("agent_loop-two"), true, None, 1)
        .unwrap()
        .active_executions
        .is_empty());
    let control = |command: &str, action| RunDomainControlRequest {
        command_id: command.into(),
        scope: scope.clone(),
        session_id: "session".into(),
        action,
        ..Default::default()
    };
    let select = |ids| JobControlRequest {
        command_id: "pause-one-native".into(),
        scope: scope.clone(),
        session_id: "session".into(),
        execution_ids: Some(ids),
        action: JobControlAction::Pause,
        ..Default::default()
    };
    let selected = select(vec!["native-one".into()]);
    let mut invalid = serde_json::to_value(&selected).unwrap();
    invalid["execution_ids"] = serde_json::Value::Null;
    assert!(serde_json::from_value::<JobControlRequest>(invalid).is_err());
    for ids in [vec![], vec!["native-two".into(), "human-terminal".into()]] {
        assert!(matches!(harness.control_jobs(select(ids)), Err(HarnessError::InvalidRequest(_))));
    }
    let first = harness.control_jobs(selected.clone()).unwrap();
    assert_eq!(harness.control_jobs(selected).unwrap(), first);
    assert!(matches!(
        harness.control_jobs(select(vec!["native-two".into()])),
        Err(HarnessError::Conflict(_))
    ));
    wait_status(&executor, "native-one", ExecutionStatus::Paused);
    let check_native = || {
        let native = view().active_executions;
        assert_eq!(native.len(), 2);
        for item in native {
            let expected = if item.execution_id == "native-one" {
                JobControlState::Paused
            } else {
                JobControlState::Running
            };
            assert_eq!(item.control.state, expected);
        }
    };
    harness
        .control_domain(control("pause-native", RunDomainAction::Pause))
        .unwrap();
    check_native();
    assert_eq!(
        executor.receipt("human-terminal").unwrap().unwrap().status,
        ExecutionStatus::Running
    );
    harness
        .control_domain(control("resume-native", RunDomainAction::Resume))
        .unwrap();
    check_native();
    assert_eq!(
        harness.get_run("finished-owner").unwrap().status,
        RunStatus::Completed
    );
    harness
        .control_domain(control("cancel-native", RunDomainAction::Cancel))
        .unwrap();
    for id in ["native-one", "native-two"] {
        wait_status(&executor, id, ExecutionStatus::Cancelled);
    }
    assert!(view().active_executions.is_empty());
    // The rebuildable active index excludes only native terminal receipts.
    assert!(executor
        .owned_execution_ids(&["finished-owner".into()])
        .unwrap()
        .is_empty());
    assert_eq!(
        executor.receipt("human-terminal").unwrap().unwrap().status,
        ExecutionStatus::Running
    );
    executor.cancel("human-terminal").unwrap();
    wait_status(&executor, "human-terminal", ExecutionStatus::Cancelled);
}

#[test]
fn native_registration_precedes_launch_and_obeys_later_session_pause() {
    let root = tempfile::tempdir().unwrap();
    let executor = Arc::new(
        LocalExecutor::open(root.path().join("workspace"), root.path().join("execution")).unwrap(),
    );
    let harness = Harness::open(root.path().join("harness.sqlite"), executor.clone()).unwrap();
    let run = spec(&executor, "owner", "agent_loop-one", "project");
    let scope = run.scope.clone();
    let original = harness.submit_run(run).unwrap();
    let request = ExecutionRequest {
        execution_id: "admitted-native".into(),
        run_id: Some("owner".into()),
        command: vec!["sh".into(), "-c".into(), "echo once >> admitted".into()],
        ..Default::default()
    };
    let prepared = harness
        .prepare_owned_execution(request.clone(), None)
        .unwrap();
    assert!(prepared.is_new());
    assert!(harness.run_control_state("owner").unwrap().revision > original.revision);
    let page = harness
        .jobs(&scope, "session", Some("agent_loop-one"), true, None, 1)
        .unwrap();
    assert_eq!(page.active_executions.len(), 1);
    assert_eq!(
        page.active_executions[0].receipt.as_ref().unwrap().status,
        ExecutionStatus::Queued
    );
    assert!(!executor.workspace().root().join("admitted").exists());
    let observer_work = |id: &str, follow| {
        let mut observer = spec(&executor, id, "agent_loop-one", "project");
        observer.domain.kind = DomainKind::Observer;
        observer.domain.follow_session_control = follow;
        harness.submit_run(observer).unwrap();
        harness.prepare_owned_execution(ExecutionRequest {
            execution_id: id.into(),
            run_id: Some(id.into()),
            command: vec!["sh".into(), "-c".into(), format!("printf once >> {id}")],
            ..Default::default()
        }, None).unwrap()
    };
    let automatic = observer_work("automatic", Some(true));
    let manual = observer_work("manual", None);
    harness
        .control_domain(RunDomainControlRequest {
            command_id: "pause-after-native-admission".into(),
            scope: scope.clone(),
            session_id: "session".into(),
            action: RunDomainAction::Pause,
            ..Default::default()
        })
        .unwrap();
    prepared.launch().unwrap();
    automatic.launch().unwrap();
    manual.launch().unwrap();
    wait_status(&executor, "admitted-native", ExecutionStatus::Paused);
    wait_status(&executor, "automatic", ExecutionStatus::Paused);
    wait_status(&executor, "manual", ExecutionStatus::Completed);
    assert!(!executor.workspace().root().join("automatic").exists());
    assert!(!executor.workspace().root().join("admitted").exists());
    let mut new_request = request.clone();
    new_request.execution_id = "too-late".into();
    assert!(matches!(
        harness.prepare_owned_execution(new_request.clone(), None),
        Err(HarnessError::Conflict(_))
    ));
    let retry = harness.prepare_owned_execution(request, None).unwrap();
    assert!(!retry.is_new());
    assert_eq!(retry.launch().unwrap().status, ExecutionStatus::Paused);
    harness
        .control_domain(RunDomainControlRequest {
            command_id: "resume-admitted-native".into(),
            scope: scope.clone(),
            session_id: "session".into(),
            action: RunDomainAction::Resume,
            ..Default::default()
        })
        .unwrap();
    wait_status(&executor, "admitted-native", ExecutionStatus::Completed);
    for id in ["automatic", "manual"] {
        wait_status(&executor, id, ExecutionStatus::Completed);
        assert_eq!(std::fs::read(executor.workspace().root().join(id)).unwrap(), b"once");
    }
    assert_eq!(
        std::fs::read_to_string(executor.workspace().root().join("admitted")).unwrap(),
        "once\n"
    );
    let abandoned = harness
        .prepare_owned_execution(new_request.clone(), None)
        .unwrap();
    drop(abandoned);
    assert_eq!(
        executor.receipt("too-late").unwrap().unwrap().status,
        ExecutionStatus::Cancelled
    );
    new_request.execution_id = "after-terminal-run".into();
    harness.cancel("owner").unwrap();
    assert!(matches!(
        harness.prepare_owned_execution(new_request, None),
        Err(HarnessError::Conflict(_))
    ));
    harness
        .submit_run(spec(&executor, "cancel-owner", "agent_loop-one", "project"))
        .unwrap();
    let cancelled = harness
        .prepare_owned_execution(
            ExecutionRequest {
                execution_id: "cancel-before-launch".into(),
                run_id: Some("cancel-owner".into()),
                command: vec![
                    "sh".into(),
                    "-c".into(),
                    "echo should-not-run > cancelled".into(),
                ],
                ..Default::default()
            },
            None,
        )
        .unwrap();
    harness.cancel("cancel-owner").unwrap();
    cancelled.launch().unwrap();
    wait_status(
        &executor,
        "cancel-before-launch",
        ExecutionStatus::Cancelled,
    );
    assert!(!executor.workspace().root().join("cancelled").exists());
}

#[test]
fn waiting_external_tool_keeps_its_native_admission_until_result_or_control() {
    let root = tempfile::tempdir().unwrap();
    let executor = Arc::new(
        LocalExecutor::open(root.path().join("workspace"), root.path().join("execution")).unwrap(),
    );
    let harness = Harness::open(root.path().join("harness.sqlite"), executor.clone()).unwrap();
    let scope = spec(&executor, "owner", "agent_loop-one", "project").scope;
    for run in ["owner", "other"] {
        harness
            .submit_run(spec(&executor, run, "agent_loop-one", "project"))
            .unwrap();
    }
    let calls = [
        ToolCall {
            tool_call_id: "external-call".into(),
            name: "experiment".into(),
            ..Default::default()
        },
        ToolCall {
            tool_call_id: "human-call".into(),
            name: "ask".into(),
            ..Default::default()
        },
    ];
    // Recovered model output: exercise normal defer/result handling without a
    // model or provider, including a simultaneous human question.
    harness
        .inner
        .store
        .mutate("owner", |tx, state| {
            state.status = RunStatus::Running;
            state.messages.push(Message {
                message_id: "calls".into(),
                role: MessageRole::Assistant,
                tool_calls: calls.to_vec(),
                ..Default::default()
            });
            tx.execute(
                crate::store::queries::INSERT_TURN,
                params!["turn", "owner", 1, "{}"],
            )?;
            tx.execute(
                crate::store::queries::RESPOND_TURN,
                params!["turn", "{}", "{}"],
            )?;
            for (index, call) in calls.iter().enumerate() {
                tx.execute(
                    crate::store::queries::INSERT_TOOL,
                    params![
                        call.tool_call_id,
                        "owner",
                        "turn",
                        index as u64,
                        serde_json::to_string(call)?,
                        crate::store::content_index::tool(call, None)?
                    ],
                )?;
                tx.execute(
                    crate::store::queries::START_TOOL,
                    params![call.tool_call_id, Option::<String>::None],
                )?;
            }
            Ok(())
        })
        .unwrap();
    harness.defer_tool("owner", &calls[0], false).unwrap();
    harness.defer_tool("owner", &calls[1], true).unwrap();
    harness.settle_tool_wait("owner").unwrap();
    assert_eq!(
        harness
            .run_control_state("owner")
            .unwrap()
            .waiting_reason
            .as_deref(),
        Some("human")
    );
    harness
        .inner
        .store
        .mutate_state("other", |_, state| {
            state.status = RunStatus::Waiting;
            state.waiting_reason = Some("external_tools".into());
            Ok(())
        })
        .unwrap();
    let request = |id: &str, run: &str, call: Option<&str>| ExecutionRequest {
        execution_id: id.into(),
        run_id: Some(run.into()),
        tool_call_id: call.map(str::to_owned),
        command: vec![
            "sh".into(),
            "-c".into(),
            "echo measured >> external-native".into(),
        ],
        ..Default::default()
    };
    for (id, run, call) in [
        ("unbound", "owner", None),
        ("unknown", "owner", Some("missing")),
        ("human", "owner", Some("human-call")),
        ("wrong-owner", "other", Some("external-call")),
    ] {
        assert!(matches!(
            harness.prepare_owned_execution(request(id, run, call), None),
            Err(HarnessError::Conflict(_))
        ));
        assert!(executor.receipt_snapshot(id).unwrap().is_none());
    }
    harness
        .prepare_owned_execution(
            request("external-pipes", "owner", Some("external-call")),
            None,
        )
        .unwrap()
        .launch()
        .unwrap();
    wait_status(&executor, "external-pipes", ExecutionStatus::Completed);
    assert_eq!(
        std::fs::read_to_string(executor.workspace().root().join("external-native")).unwrap(),
        "measured\n"
    );
    let denied = request("new-external", "owner", Some("external-call"));
    harness
        .control_domain(RunDomainControlRequest {
            command_id: "pause-external".into(),
            scope: scope.clone(),
            session_id: "session".into(),
            action: RunDomainAction::Pause,
            ..Default::default()
        })
        .unwrap();
    assert!(matches!(
        harness.prepare_owned_execution(denied.clone(), None),
        Err(HarnessError::Conflict(_))
    ));
    harness
        .control_domain(RunDomainControlRequest {
            command_id: "resume-external".into(),
            scope,
            session_id: "session".into(),
            action: RunDomainAction::Resume,
            ..Default::default()
        })
        .unwrap();
    harness
        .inner
        .store
        .mutate_state("owner", |_, state| {
            state.finalization = Some(RunFinalizationState {
                stage: RunFinalizationStage::Finalizing,
                ..Default::default()
            });
            Ok(())
        })
        .unwrap();
    assert!(matches!(
        harness.prepare_owned_execution(denied.clone(), None),
        Err(HarnessError::Conflict(_))
    ));
    harness
        .inner
        .store
        .mutate_state("owner", |_, state| {
            state.finalization = None;
            Ok(())
        })
        .unwrap();
    let result = harness
        .complete_tool_command(
            "owner",
            ToolResultRequest {
                command_id: "external-result".into(),
                result: ToolResult {
                    tool_call_id: "external-call".into(),
                    content: vec![ContentBlock::Text {
                        text: "measurement retained".into(),
                    }],
                    ..Default::default()
                },
            },
        )
        .unwrap();
    assert_eq!(result.status, RunStatus::Waiting);
    assert!(matches!(
        harness.prepare_owned_execution(denied, None),
        Err(HarnessError::Conflict(_))
    ));
    let retry = harness
        .prepare_owned_execution(
            request("external-pipes", "owner", Some("external-call")),
            None,
        )
        .unwrap();
    assert!(!retry.is_new());
    assert_eq!(retry.launch().unwrap().status, ExecutionStatus::Completed);
}
