use super::*;

#[test]
fn filesystem_tools_finish_without_blocking_transport_on_busy_control_reads() {
    for action in ["search", "read_document", "read_pdf"] {
        filesystem_tool_with_busy_control_reads(action);
    }
}

fn filesystem_tool_with_busy_control_reads(action: &str) {
    use aros_protocol::{ModelConfig, RunSpec, RunStatus, Scope};
    use crate::Harness;
    use std::{sync::{mpsc, Arc}, time::Duration};

    let temporary = tempfile::tempdir().unwrap();
    let executor = Arc::new(LocalExecutor::open(
        temporary.path().join("workspace"), temporary.path().join("execution")).unwrap());
    executor.workspace().write("evidence.txt", b"needle\n", None).unwrap();
    let harness = Harness::open(temporary.path().join("harness.sqlite"), executor.clone()).unwrap();
    harness.submit_run(RunSpec {
        run_id: "search-busy-store".into(),
        workspace_root: executor.workspace().root().to_string_lossy().into_owned(),
        scope: Scope { user_id: "researcher".into(), workspace_id: "research".into(), ..Default::default() },
        model: ModelConfig { model: "not-called".into(), base_url: "http://127.0.0.1:1".into(), ..Default::default() },
        ..Default::default()
    }).unwrap();
    harness.inner.store.mutate_state("search-busy-store", |_, state| {
        state.status = RunStatus::Running;
        Ok(())
    }).unwrap();

    let (readers_ready, ready_readers) = mpsc::channel();
    let (release_readers, released_readers) = mpsc::channel();
    let store = harness.clone();
    let readers = std::thread::spawn(move || {
        let _readers: Vec<_> = (0..4).map(|_| store.inner.store.reader().unwrap()).collect();
        readers_ready.send(()).unwrap();
        released_readers.recv_timeout(Duration::from_secs(2)).is_ok()
    });
    ready_readers.recv().unwrap();

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all().max_blocking_threads(1).build().unwrap();
    let (worker_ready, ready_worker) = mpsc::channel();
    let (release_worker, released_worker) = mpsc::channel();
    let worker = runtime.spawn_blocking(move || {
        worker_ready.send(()).unwrap();
        released_worker.recv_timeout(Duration::from_secs(2)).is_ok()
    });
    ready_worker.recv().unwrap();

    let action = action.to_owned();
    let search_call = action == "search";
    let (result, worker_released) = runtime.block_on(async {
        let searched = tokio::spawn(async move {
            let stopped = harness.inner.store.tool_stop_signal("search-busy-store").unwrap();
            if search_call {
                search(&harness, "search-busy-store", &ToolCall {
                    tool_call_id: "search-busy-store".into(), name: "search".into(),
                    arguments: json!({"path":"evidence.txt", "pattern":"needle"}), ..Default::default()
                }, stopped).await
            } else {
                crate::file_ops::invoke_async(&harness, "search-busy-store", &ToolCall {
                    tool_call_id: "read-busy-store".into(), name: "files".into(),
                    arguments: json!({"action":action, "path":"missing"}), ..Default::default()
                }, stopped).await
            }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        let _ = release_worker.send(());
        let result = tokio::time::timeout(Duration::from_secs(1), searched).await;
        let _ = release_readers.send(());
        (result, worker.await.unwrap())
    });
    assert!(readers.join().unwrap(), "file tool control reads blocked the async transport worker");
    assert!(worker_released, "file tool control reads prevented async work from releasing a worker");
    let result = result.expect("completed file operation waited for a busy control reader").unwrap();
    if !search_call {
        assert!(matches!(result, Err(HarnessError::Execution(_))));
        return;
    }
    let result = result.unwrap();
    assert!(!result.is_error);
    let ContentBlock::Text { text } = &result.content[0] else { panic!("text result expected") };
    let page: Value = serde_json::from_str(text).unwrap();
    assert_eq!(page["matches"].as_array().unwrap().len(), 1);
}

#[test]
fn control_stop_cancels_search_queued_behind_other_blocking_work() {
    for control in ["pause", "cancel", "domain_pause", "domain_cancel", "shutdown"] {
        for action in ["search", "find"] {
            queued_search_stops(control, action);
        }
    }
}

fn queued_search_stops(control: &str, action: &str) {
    use crate::Harness;
    use aros_protocol::{DomainRef, ModelConfig, RunDomainAction, RunDomainControlRequest, RunSpec, RunStatus, Scope};
    use std::{sync::{atomic::Ordering, mpsc, Arc}, time::Duration};

    let temporary = tempfile::tempdir().unwrap();
    let executor = Arc::new(LocalExecutor::open(
        temporary.path().join("workspace"), temporary.path().join("execution")).unwrap());
    executor.workspace().write("evidence.txt", b"needle\n", None).unwrap();
    let harness = Harness::open(temporary.path().join("harness.sqlite"), executor.clone()).unwrap();
    harness.submit_run(RunSpec {
        run_id: "stopping".into(),
        workspace_root: executor.workspace().root().to_string_lossy().into_owned(),
        scope: Scope { user_id: "researcher".into(), workspace_id: "research".into(), ..Default::default() },
        domain: DomainRef { session_id: Some("session".into()), ..Default::default() },
        model: ModelConfig { model: "not-called".into(), base_url: "http://127.0.0.1:1".into(), ..Default::default() },
        ..Default::default()
    }).unwrap();
    harness.inner.store.mutate_state("stopping", |_, state| {
        state.status = RunStatus::Running;
        Ok(())
    }).unwrap();
    let stopping = harness.clone();

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all().max_blocking_threads(1).build().unwrap();
    let (worker_ready, ready_worker) = mpsc::channel();
    let (release_worker, released_worker) = mpsc::channel();
    let worker = runtime.spawn_blocking(move || {
        worker_ready.send(()).unwrap();
        released_worker.recv_timeout(Duration::from_secs(2)).is_ok()
    });
    ready_worker.recv().unwrap();

    let find = action == "find";
    let result = runtime.block_on(async {
        let searched = tokio::spawn(async move {
            let stopped = harness.inner.store.tool_stop_signal("stopping").unwrap();
            if find {
                crate::file_ops::invoke_async(&harness, "stopping", &ToolCall {
                    tool_call_id: "find-stopping".into(), name: "files".into(),
                    arguments: json!({"action":"find", "query":"evidence"}), ..Default::default()
                }, stopped).await
            } else {
                search(&harness, "stopping", &ToolCall {
                    tool_call_id: "search-stopping".into(), name: "search".into(),
                    arguments: json!({"path":"evidence.txt", "pattern":"needle"}), ..Default::default()
                }, stopped).await
            }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        match control {
            "pause" => { stopping.pause("stopping").unwrap(); }
            "cancel" => { stopping.cancel("stopping").unwrap(); }
            "domain_pause" | "domain_cancel" => {
                stopping.control_domain(RunDomainControlRequest {
                    command_id: control.into(),
                    scope: Scope { user_id: "researcher".into(), workspace_id: "research".into(), ..Default::default() },
                    session_id: "session".into(),
                    action: if control == "domain_pause" { RunDomainAction::Pause } else { RunDomainAction::Cancel },
                    expected_revision: None,
                }).unwrap();
            }
            _ => stopping.inner.shutting_down.store(true, Ordering::Release),
        }
        tokio::time::sleep(Duration::from_millis(120)).await;
        release_worker.send(()).unwrap();
        assert!(worker.await.unwrap());
        searched.await.unwrap().unwrap()
    });
    assert!(!result.is_error);
    let ContentBlock::Text { text } = &result.content[0] else { panic!("text result expected") };
    let page: Value = serde_json::from_str(text).unwrap();
    assert_eq!(page["incomplete"], true, "{control} did not reach the queued search");
    assert_eq!(page[if find { "entries" } else { "matches" }], json!([]));
    assert!(page["issues"].as_array().unwrap().iter().any(|issue| issue["kind"] == "cancelled"));
}

#[tokio::test]
async fn file_tool_errors_are_actionable_without_failing_other_calls_or_the_run() {
    use aros_protocol::{Message, MessageRole, ModelConfig, RunSpec, RunStatus, Scope, Usage};
    use crate::{Harness, model::ModelReply};
    use std::sync::Arc;

    let temporary = tempfile::tempdir().unwrap();
    let executor = Arc::new(LocalExecutor::open(
        temporary.path().join("workspace"), temporary.path().join("execution")).unwrap());
    executor.workspace().ensure_directory("study").unwrap();
    executor.workspace().write("study/evidence.txt", b"needle one\nneedle two\n", None).unwrap();
    executor.workspace().write("study/note.txt", b"draft text", None).unwrap();
    executor.workspace().write("study/evidence-empty.bin", b"", None).unwrap();
    executor.workspace().write("study/figure.PDF", b"\0\xff", None).unwrap();
    executor.workspace().write("figure.PDF", b"outside the Run directory", None).unwrap();
    let harness = Harness::open(temporary.path().join("harness.sqlite"), executor.clone()).unwrap();
    harness.submit_run(RunSpec {
        run_id: "discovery-errors".into(),
        workspace_root: executor.workspace().root().to_string_lossy().into_owned(),
        working_directory: "study".into(),
        scope: Scope { user_id: "researcher".into(), workspace_id: "research".into(), ..Default::default() },
        tools: crate::tools::default_tools(),
        model: ModelConfig { model: "not-called".into(), base_url: "http://127.0.0.1:1".into(), ..Default::default() },
        ..Default::default()
    }).unwrap();
    harness.inner.store.mutate_state("discovery-errors", |_, state| { state.status = RunStatus::Running; Ok(()) }).unwrap();
    let before = harness.get_run("discovery-errors").unwrap();
    let (turn, attempt) = harness.begin_attempt("discovery-errors", before.revision, None, &json!({}), &before.spec.model).unwrap().unwrap();
    let mut message = Message::text("discovery-calls", MessageRole::Assistant, "");
    message.tool_calls = [
        ("missing-list", "list", json!({"path":"missing"})),
        ("missing-search", "search", json!({"path":"missing", "pattern":"needle"})),
        ("missing-find", "files", json!({"action":"find", "path":"missing", "query":"evidence"})),
        ("invalid-document", "files", json!({"action":"read_document", "path":"evidence.txt", "start_page":1})),
        ("invalid-move", "files", json!({"action":"move", "source_id":"missing", "destination":"moved.txt"})),
        ("invalid-find", "files", json!({"action":"find", "query":"evidence", "start_page":1})),
        ("misnamed-new", "edit", json!({"path":"note.txt","old":"draft","new_string":"other"})),
        ("missing-new", "edit", json!({"path":"note.txt","old":"draft"})),
        ("number-new", "edit", json!({"path":"note.txt","old":"draft","new":1})),
        ("object-new", "edit", json!({"path":"note.txt","old":"draft","new":{}})),
        ("null-new", "edit", json!({"path":"note.txt","old":"draft","new":null})),
        ("delete-text", "edit", json!({"path":"note.txt","old":"draft ","new":""})),
        ("replace-text", "edit", json!({"path":"note.txt","old":"text","new":"final"})),
        ("existing-list", "list", json!({"path":"."})),
        ("bounded-search", "search", json!({"path":"evidence.txt", "pattern":"needle", "max_results":1})),
        ("cwd-find", "files", json!({"action":"find", "query":"figure.pdf"})),
        ("uri-find", "files", json!({"action":"find", "path":"workspace:///study", "query":"figure.pdf"})),
        ("bounded-find", "files", json!({"action":"find", "query":"evidence", "max_results":1})),
    ].into_iter().map(|(id, name, arguments)| ToolCall {
        tool_call_id: id.into(), name: name.into(), arguments, ..Default::default()
    }).collect();
    harness.commit_reply("discovery-errors", &turn, &attempt, &ModelReply {
        raw: json!({}), message, usage: Usage::default(), finish_reason: "tool_calls".into(),
    }).unwrap();
    assert!(harness.process_pending_tools("discovery-errors").await.unwrap());
    let after = harness.get_run("discovery-errors").unwrap();
    assert_eq!(after.status, RunStatus::Running);
    assert_eq!(after.turn_count, 1);
    let events = harness.read_events("discovery-errors", 0, 100).unwrap();
    let completed: std::collections::BTreeMap<_, _> = events.iter()
        .filter(|event| event.kind == aros_protocol::RunEventKind::ToolCompleted)
        .map(|event| {
            let result: ToolResult = serde_json::from_value(event.data["result"].clone()).unwrap();
            (result.tool_call_id.clone(), result)
        }).collect();
    assert_eq!(completed.len(), 18);
    let value = |result: &ToolResult| {
        let ContentBlock::Text { text } = &result.content[0] else { panic!("text result expected") };
        serde_json::from_str::<Value>(text).unwrap()
    };
    for (ids, error) in [
        (&["misnamed-new", "missing-new"][..], "new is required"),
        (&["number-new", "object-new", "null-new"][..], "new must be a string"),
    ] {
        for id in ids {
            let result = &completed[*id];
            assert!(result.is_error);
            assert_eq!(value(result)["error"], format!("invalid request: {error}"));
        }
    }
    assert!(!completed["delete-text"].is_error);
    assert!(!completed["replace-text"].is_error);
    assert_eq!(executor.workspace().read_text("study/note.txt", 0, 100).unwrap().text, "final");
    for id in ["invalid-document", "invalid-move", "invalid-find"] {
        assert!(completed[id].is_error);
        let error = value(&completed[id])["error"].as_str().unwrap().to_owned();
        assert!(error.starts_with("invalid request:"), "{error}");
        assert!(!error.contains("persisted data"));
    }
    for (id, operation) in [("missing-list", "list"), ("missing-search", "search"), ("missing-find", "files")] {
        let result = &completed[id];
        assert!(result.is_error);
        let page = value(result);
        assert_eq!(page["code"], "path_not_found");
        assert_eq!(page["operation"], operation);
        assert_eq!(page["path"], "missing");
        assert!(page["error"].as_str().unwrap().contains("execution error:"));
        assert!(page["next_action"].as_str().unwrap().contains("parent directory"));
        assert!(!page.to_string().contains(executor.workspace().root().to_str().unwrap()));
    }
    assert!(!completed["existing-list"].is_error);
    let bounded = &completed["bounded-search"];
    assert!(!bounded.is_error);
    let page = value(bounded);
    assert_eq!(page["matches"].as_array().unwrap().len(), 1);
    assert_eq!(page["incomplete"], true);
    assert_eq!(page["truncated"], true);
    assert_eq!(page["files_failed"], 0);
    assert_eq!(page["issues"], json!([]));
    for id in ["cwd-find", "uri-find"] {
        assert!(!completed[id].is_error);
        let found = value(&completed[id]);
        assert_eq!(found["entries"], json!([{"path":"figure.PDF", "kind":"file", "size_bytes":2}]));
        assert_eq!(found["incomplete"], false);
        assert_eq!(found["truncated"], false);
    }
    assert!(!completed["bounded-find"].is_error);
    let found = value(&completed["bounded-find"]);
    assert_eq!(found["entries"].as_array().unwrap().len(), 1);
    assert_eq!(found["incomplete"], true);
    assert_eq!(found["truncated"], true);
}

#[test]
fn default_write_edit_hide_hashes_while_legacy_version_checks_still_work() {
    let defaults = crate::tools::default_tools();
    let legacy = crate::tools::builtin_tools();
    let temporary = tempfile::tempdir().unwrap();
    let executor = LocalExecutor::open(temporary.path().join("workspace"), temporary.path().join("execution")).unwrap();
    let workspace = executor.workspace();

    for (name, old_name, mut arguments) in [
        (
            "write",
            "write_file",
            json!({"path":"note.txt","content":"accepted"}),
        ),
        (
            "edit",
            "edit_file",
            json!({"path":"note.txt","old":"concurrent","new":"accepted"}),
        ),
    ] {
        let spec = defaults.iter().find(|tool| tool.name == name).unwrap();
        assert!(spec.input_schema["properties"]
            .get("expected_sha256")
            .is_none());
        let spec = legacy.iter().find(|tool| tool.name == old_name).unwrap();
        assert!(spec.input_schema["properties"]
            .get("expected_sha256")
            .is_some());

        let original = workspace.write("note.txt", b"original", None).unwrap();
        let current = workspace.write("note.txt", b"concurrent", None).unwrap();
        arguments["expected_sha256"] = json!(original.sha256);
        let mut call = ToolCall {
            tool_call_id: old_name.into(),
            name: old_name.into(),
            arguments,
            ..Default::default()
        };
        assert!(invoke(&executor, workspace, &call).is_err());
        assert_eq!(
            workspace.read_text("note.txt", 0, 100).unwrap().text,
            "concurrent"
        );

        call.arguments["expected_sha256"] = json!(current.sha256);
        call.tool_call_id.push_str("-corrected");
        let result = invoke(&executor, workspace, &call).unwrap();
        assert!(result.assets[0].sha256.is_some());
        assert_eq!(
            workspace.read_text("note.txt", 0, 100).unwrap().text,
            "accepted"
        );
    }
}

#[test]
fn model_read_pages_bound_payload_and_reassemble_complete_utf8() {
    let temporary = tempfile::tempdir().unwrap();
    let executor = LocalExecutor::open(temporary.path().join("workspace"), temporary.path().join("execution")).unwrap();
    let workspace = executor.workspace();
    let source = format!(
        "{}研究🙂\n{}",
        "a".repeat(8191),
        "结论 β🙂 {\"sha256\":\"research evidence\",\"asset_id\":\"measurement\"}\n".repeat(1600),
    );
    workspace
        .write("evidence.txt", source.as_bytes(), None)
        .unwrap();

    let mut restored = String::new();
    let mut offset = 0;
    let mut page_count = 0;
    loop {
        let mut arguments = json!({"path":"evidence.txt","offset":offset});
        // A frozen legacy catalog can still request a large page. It must
        // receive a bounded, usable page rather than an error or lost suffix.
        if page_count > 0 {
            arguments["max_bytes"] = json!(1_048_576);
        }
        let result = invoke(
            &executor, workspace,
            &ToolCall {
                name: if page_count == 0 { "read" } else { "read_file" }.into(),
                arguments,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!result.is_error);
        let ContentBlock::Text { text } = &result.content[0] else {
            panic!("text page expected")
        };
        let page: Value = serde_json::from_str(text).unwrap();
        let text = page["text"].as_str().unwrap();
        assert_eq!(page["path"], "evidence.txt");
        assert_eq!(page["offset"], offset);
        assert!(text.len() <= 32_768);
        if page_count == 0 {
            assert_eq!(text.len(), 8191); // The next UTF-8 character crosses the default page.
        }
        let next = page["next_offset"].as_u64().unwrap();
        assert_eq!(next, offset + text.len() as u64);
        assert!(next > offset);
        restored.push_str(text);
        offset = next;
        page_count += 1;
        if !page["truncated"].as_bool().unwrap() {
            break;
        }
    }
    assert!(page_count > 2);
    assert_eq!(restored, source);
    assert_eq!(offset, source.len() as u64);
    // The byte reader used by full file/API consumers keeps its own limit.
    assert_eq!(
        workspace
            .read_text("evidence.txt", 0, source.len())
            .unwrap()
            .text,
        source
    );
}

#[tokio::test]
async fn committed_file_mutation_survives_result_transaction_failure_and_resume() {
    use aros_protocol::{Message, MessageRole, ModelConfig, RunBudget, RunSpec, RunStatus, Scope, Usage};
    use aros_storage::Sql;
    use crate::{Harness, model::ModelReply};
    use std::sync::Arc;

    for name in ["write_file", "edit_file"] {
        let temporary = tempfile::tempdir().unwrap();
        let executor = Arc::new(LocalExecutor::open(
            temporary.path().join("workspace"), temporary.path().join("execution")).unwrap());
        executor.workspace().write("note.txt", b"seed", None).unwrap();
        let harness = Harness::open(temporary.path().join("harness.sqlite"), executor.clone()).unwrap();
        let spec = RunSpec {
            run_id: "file-recovery".into(), workspace_root: executor.workspace().root().to_string_lossy().into_owned(),
            scope: Scope { user_id: "researcher".into(), workspace_id: "research".into(), ..Default::default() },
            tools: crate::tools::builtin_tools(),
            model: ModelConfig { model: "not-called".into(), base_url: "http://127.0.0.1:1".into(), ..Default::default() },
            // The admitted fixture Turn uses this budget. After redelivery drive
            // stops at the next model boundary without making any model request.
            budget: RunBudget { max_turns: Some(1), ..Default::default() },
            ..Default::default()
        };
        harness.submit_run(spec).unwrap();
        harness.inner.store.mutate_state("file-recovery", |_, state| { state.status = RunStatus::Running; Ok(()) }).unwrap();
        let before = harness.get_run("file-recovery").unwrap();
        let (turn, attempt) = harness.begin_attempt("file-recovery", before.revision, None, &json!({}), &before.spec.model).unwrap().unwrap();
        let call = ToolCall { tool_call_id: "file-action".into(), name: name.into(),
            arguments: if name == "write_file" { json!({"path":"note.txt","content":"seed revised"}) }
                else { json!({"path":"note.txt","old":"seed","new":"seed revised"}) }, ..Default::default() };
        let mut message = Message::text("file-action-message", MessageRole::Assistant, "");
        message.tool_calls.push(call);
        harness.commit_reply("file-recovery", &turn, &attempt, &ModelReply {
            raw: json!({}), message, usage: Usage::default(), finish_reason: "tool_calls".into(),
        }).unwrap();
        harness.inner.store.connection.lock().unwrap().execute_batch(Sql::new("fail result commit",
            "CREATE TRIGGER fail_file_result BEFORE UPDATE OF status ON tool_calls WHEN NEW.status='completed' BEGIN SELECT RAISE(ABORT,'fixture result store unavailable'); END;", "")).unwrap();
        assert!(harness.drive("file-recovery").await.unwrap_err().to_string().contains("fixture result store unavailable"));
        assert_eq!(executor.workspace().read_text("note.txt", 0, 100).unwrap().text, "seed revised");
        let stopped = harness.get_run("file-recovery").unwrap();
        assert_eq!(stopped.status, RunStatus::Waiting);
        assert_eq!(stopped.waiting_reason.as_deref(), Some("harness_error"));

        // A later author edit must survive redelivery of the original result.
        executor.workspace().write("note.txt", b"seed author edit", None).unwrap();
        harness.inner.store.connection.lock().unwrap().execute_batch(Sql::new("restore result store", "DROP TRIGGER fail_file_result;", "")).unwrap();
        harness.resume("file-recovery").unwrap();
        let recovered = harness.drive("file-recovery").await.unwrap();
        assert_eq!(recovered.waiting_reason.as_deref(), Some("budget"));
        assert_eq!(executor.workspace().read_text("note.txt", 0, 100).unwrap().text, "seed author edit");
        assert_eq!(recovered.messages.iter().filter(|message| message.role == MessageRole::Tool).count(), 1);
        assert!(executor.file_command_has_result("tool-file-action").unwrap());
        assert!(harness.get_run("file-recovery").unwrap().result.is_none());
    }
}
