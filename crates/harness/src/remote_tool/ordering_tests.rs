use super::*;
use aros_protocol::{RunEvent, RunStatus};
use std::{path::Path, time::Duration};

fn named_call(id: &str, name: &str, arguments: Value) -> ToolCall {
    ToolCall {
        tool_call_id: id.into(),
        name: name.into(),
        arguments,
        ..Default::default()
    }
}

fn remote_call(id: &str, name: &str, mut arguments: Value) -> ToolCall {
    arguments[if name == "files" { "backend_id" } else { "target_id" }] = json!("remote");
    named_call(id, name, arguments)
}

fn tool_event(event: &RunEvent, kind: RunEventKind, id: &str) -> bool {
    event.kind == kind
        && if kind == RunEventKind::ToolStarted {
            event.data["tool_call"]["tool_call_id"] == id
        } else {
            event.data["result"]["tool_call_id"] == id
        }
}

fn sequence(events: &[RunEvent], kind: RunEventKind, id: &str) -> u64 {
    let matching = events.iter().filter(|event| tool_event(event, kind, id)).collect::<Vec<_>>();
    assert_eq!(matching.len(), 1, "expected one {kind:?} for {id}: {events:?}");
    matching[0].seq
}

fn completed_result(events: &[RunEvent], id: &str) -> ToolResult {
    sequence(events, RunEventKind::ToolCompleted, id);
    let event = events.iter().find(|event| tool_event(event, RunEventKind::ToolCompleted, id)).unwrap();
    let result: ToolResult = serde_json::from_value(event.data["result"].clone()).unwrap();
    assert!(!result.is_error, "{id}: {result:?}");
    result
}

async fn completed_while_held(harness: &Harness, id: &str) -> bool {
    let changed = harness.inner.store.event_notify_for("transfer").unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let notified = changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if harness.read_events("transfer", 0, 100).unwrap().iter()
                .any(|event| tool_event(event, RunEventKind::ToolCompleted, id))
            {
                return;
            }
            notified.await;
        }
    }).await.is_ok()
}

async fn run_held(
    root: &Path,
    harness: &Harness,
    independent: &str,
) -> (bool, Vec<RunEvent>) {
    let owner = harness.clone();
    let driver = tokio::spawn(async move { owner.drive("transfer").await });
    let gate = first_chunk(root).await;
    let progressed = if gate {
        completed_while_held(harness, independent).await
    } else {
        false
    };
    let held = harness.read_events("transfer", 0, 100).unwrap();
    fs::write(root.join("release"), "continue").unwrap();
    let done = tokio::time::timeout(Duration::from_secs(2), driver).await.unwrap().unwrap().unwrap();
    assert!(gate, "first transfer never reached its chunk gate");
    assert_eq!(done.status, RunStatus::Waiting);
    assert_eq!(done.waiting_reason.as_deref(), Some("budget"));
    (progressed, held)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn downloads_order_local_mutations_and_release_independent_paths() {
    for name in ["remote_compute", "files"] {
        for operation in ["write_file", "edit_file"] {
            let (root, executor, harness) = transfer_fixture();
            fs::create_dir(executor.workspace().root().join("study")).unwrap();
            harness.inner.store.mutate_state("transfer", |_, state| {
                state.spec.working_directory = "study".into();
                state.spec.write_scope = Some(WorkspaceWriteScope { roots: vec!["study".into()] });
                Ok(())
            }).unwrap();
            fs::write(root.path().join("remote/source.txt"), "downloaded evidence").unwrap();
            executor.workspace().write("study/result.txt", b"previous local evidence", None).unwrap();
            fs::write(root.path().join("hold-first"),
                json!({"op":"file_read","path":"source.txt"}).to_string()).unwrap();
            let later = if operation == "write_file" {
                json!({"path":"result.txt","content":"later local evidence"})
            } else {
                json!({"path":"result.txt","old":"downloaded","new":"edited"})
            };
            prepare_calls(&harness, vec![
                remote_call("transfer-first", name,
                    json!({"action":"download","path":"source.txt","local_path":"result.txt"})),
                named_call("local-after", operation, later),
                named_call("local-independent", "write_file",
                    json!({"path":"other.txt","content":"independent progress"})),
            ]);

            let (progressed, held) = run_held(root.path(), &harness, "local-independent").await;
            assert!(progressed, "{name}/{operation} blocked an independent local path");
            let expected = if operation == "write_file" { "later local evidence" } else { "edited evidence" };
            assert_eq!(executor.workspace().read_text("study/result.txt", 0, 100).unwrap().text, expected);
            assert!(!held.iter().any(|event| tool_event(event, RunEventKind::ToolStarted, "local-after")),
                "{name}/{operation} admitted a write before the earlier download finished");
            let events = harness.read_events("transfer", 0, 100).unwrap();
            assert!(sequence(&events, RunEventKind::ToolCompleted, "transfer-first")
                < sequence(&events, RunEventKind::ToolStarted, "local-after"));
            for id in ["transfer-first", "local-after", "local-independent"] {
                completed_result(&events, id);
            }
            assert_eq!(executor.workspace().read_text("study/other.txt", 0, 100).unwrap().text,
                "independent progress");
            assert!(!executor.workspace().root().join("result.txt").exists());
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn uploads_order_remote_read_write_and_release_independent_paths() {
    for name in ["remote_compute", "files"] {
        let (root, executor, harness) = transfer_fixture();
        executor.workspace().write("source.txt", b"uploaded evidence", None).unwrap();
        executor.workspace().write("independent.txt", b"independent remote progress", None).unwrap();
        fs::write(root.path().join("remote/shared.txt"), "previous remote evidence").unwrap();
        fs::write(root.path().join("hold-first"),
            json!({"op":"file_upload_chunk","upload_id":"tool-transfer-first"}).to_string()).unwrap();
        prepare_calls(&harness, vec![
            remote_call("transfer-first", name,
                json!({"action":"upload","path":"shared.txt","local_path":"source.txt"})),
            remote_call("remote-after", "remote_compute",
                json!({"action":"write","path":"shared.txt","content":"later remote evidence"})),
            remote_call("remote-read", "remote_compute",
                json!({"action":"read","path":"shared.txt"})),
            remote_call("remote-independent", "files",
                json!({"action":"upload","path":"independent.txt","local_path":"independent.txt"})),
        ]);

        let (progressed, held) = run_held(root.path(), &harness, "remote-independent").await;
        assert!(progressed, "{name} blocked an independent remote path on the same target");
        assert_eq!(fs::read_to_string(root.path().join("remote/shared.txt")).unwrap(), "later remote evidence");
        for id in ["remote-after", "remote-read"] {
            assert!(!held.iter().any(|event| tool_event(event, RunEventKind::ToolStarted, id)),
                "{name} admitted {id} before the earlier upload finished");
        }
        let events = harness.read_events("transfer", 0, 100).unwrap();
        assert!(sequence(&events, RunEventKind::ToolCompleted, "transfer-first")
            < sequence(&events, RunEventKind::ToolStarted, "remote-after"));
        assert!(sequence(&events, RunEventKind::ToolCompleted, "remote-after")
            < sequence(&events, RunEventKind::ToolStarted, "remote-read"));
        for id in ["transfer-first", "remote-after", "remote-independent"] {
            completed_result(&events, id);
        }
        assert_eq!(value(&completed_result(&events, "remote-read"))["result"]["text"],
            "later remote evidence");
        assert_eq!(fs::read_to_string(root.path().join("remote/independent.txt")).unwrap(),
            "independent remote progress");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn container_transfer_paths_keep_file_ownership_and_original_addresses() {
    use aros_execution::{BackendConfig, ExecutionPolicy, ExecutorOptions};

    for name in ["files", "remote_compute"] {
        let (root, executor, harness) = transfer_fixture_with_options(false, ExecutorOptions {
            policy: ExecutionPolicy { default_backend: "research".into(), ..Default::default() },
            backends: vec![BackendConfig::Container {
                backend_id: "research".into(), image: "unused".into(), network: None,
                engine: "docker".into(), endpoint: "unix:///unused".into(), max_concurrent: 1,
            }],
            ..Default::default()
        });
        executor.workspace().initialize_user_research_space().unwrap();
        let cwd = "Sessions/study/workspace";
        executor.workspace().ensure_directory(cwd).unwrap();
        harness.inner.store.mutate_state("transfer", |_, state| {
            state.spec.working_directory = cwd.into();
            Ok(())
        }).unwrap();
        executor.workspace().write(&format!("{cwd}/input.txt"), b"uploaded evidence", None).unwrap();
        executor.workspace().write(&format!("{cwd}/result.txt"), b"previous evidence", None).unwrap();
        fs::write(root.path().join("remote/source.txt"), "downloaded evidence").unwrap();
        fs::write(root.path().join("hold-first"),
            json!({"op":"file_read","path":"source.txt"}).to_string()).unwrap();
        let calls = vec![
            remote_call("transfer-first", name, json!({"action":"download","path":"source.txt",
                "local_path":"/workspace/Sessions/study/workspace/result.txt"})),
            named_call("local-after", "edit_file",
                json!({"path":"result.txt","old":"downloaded","new":"edited"})),
            remote_call("independent-upload", name, json!({"action":"upload","path":"copied.txt",
                "local_path":"/Sessions/study/workspace/input.txt"})),
        ];
        prepare_calls(&harness, calls.clone());
        let (progressed, held) = run_held(root.path(), &harness, "independent-upload").await;
        assert!(progressed, "{name} held an independent upload");
        assert!(!held.iter().any(|event| tool_event(event, RunEventKind::ToolStarted, "local-after")));
        let events = harness.read_events("transfer", 0, 100).unwrap();
        assert!(sequence(&events, RunEventKind::ToolCompleted, "transfer-first")
            < sequence(&events, RunEventKind::ToolStarted, "local-after"));
        for call in calls {
            let started = events.iter().find(|event|
                tool_event(event, RunEventKind::ToolStarted, &call.tool_call_id)).unwrap();
            assert_eq!(started.data["tool_call"], serde_json::to_value(&call).unwrap());
            let result = completed_result(&events, &call.tool_call_id);
            if call.name == name {
                assert_eq!(value(&result)["result"]["local_path"], call.arguments["local_path"]);
                assert_eq!(value(&result)["result"]["path"], call.arguments["path"]);
            }
        }
        assert_eq!(executor.workspace().read_text(&format!("{cwd}/result.txt"), 0, 100).unwrap().text,
            "edited evidence");
        assert_eq!(fs::read_to_string(root.path().join("remote/copied.txt")).unwrap(), "uploaded evidence");
        assert_eq!(fs::read_to_string(root.path().join("remote/source.txt")).unwrap(), "downloaded evidence");
        assert_eq!(harness.get_run("transfer").unwrap().spec.working_directory, cwd);
        assert!(!executor.workspace().root().join("result.txt").exists());
    }
}
