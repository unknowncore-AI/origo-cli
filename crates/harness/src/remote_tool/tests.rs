use super::*;
use aros_protocol::{
    ComputeTargetWrite, ContentBlock, ExecutionStatus, Message, MessageRole, ModelConfig,
    RunEventKind, RunSpec, Scope, SessionExecutionTarget, Usage, WorkspaceWriteScope,
};
use std::{fs, sync::Arc};

#[path = "../../../execution/tests/support/managed_compute.rs"]
mod support;

fn call(id: &str, arguments: Value) -> ToolCall {
    ToolCall {
        tool_call_id: id.into(),
        name: "remote_compute".into(),
        arguments,
        ..Default::default()
    }
}

fn value(result: &ToolResult) -> Value {
    let ContentBlock::Text { text } = &result.content[0] else {
        panic!("expected tool text")
    };
    serde_json::from_str(text).unwrap()
}

async fn dispatch(
    harness: &Harness,
    run: &str,
    id: &str,
    name: &str,
    arguments: Value,
) -> ToolResult {
    assert!(!harness.should_stop(run).unwrap());
    let before = harness.get_run(run).unwrap();
    let (turn, attempt) = harness
        .begin_attempt(run, before.revision, None, &json!({}), &before.spec.model)
        .unwrap()
        .unwrap();
    let mut message = Message::text(format!("reply-{id}"), MessageRole::Assistant, "");
    message.tool_calls.push(ToolCall {
        tool_call_id: id.into(),
        name: name.into(),
        arguments,
        ..Default::default()
    });
    harness
        .commit_reply(
            run,
            &turn,
            &attempt,
            &crate::model::ModelReply {
                raw: json!({}),
                message,
                usage: Usage::default(),
                finish_reason: "tool_calls".into(),
            },
        )
        .unwrap();
    assert!(harness.process_pending_tools(run).await.unwrap());
    harness
        .read_events(run, before.last_event_seq, 100)
        .unwrap()
        .into_iter()
        .filter(|event| event.kind == RunEventKind::ToolCompleted)
        .map(|event| serde_json::from_value::<ToolResult>(event.data["result"].clone()).unwrap())
        .find(|result| result.tool_call_id == id)
        .unwrap()
}

fn transfer_fixture() -> (tempfile::TempDir, Arc<aros_execution::LocalExecutor>, Harness) {
    transfer_fixture_with_alias(false)
}

fn transfer_fixture_with_alias(alias: bool) -> (tempfile::TempDir, Arc<aros_execution::LocalExecutor>, Harness) {
    transfer_fixture_with_options(alias, Default::default())
}

fn transfer_fixture_with_options(
    alias: bool,
    mut options: aros_execution::ExecutorOptions,
) -> (tempfile::TempDir, Arc<aros_execution::LocalExecutor>, Harness) {
    use aros_execution::{BackendConfig, LocalExecutor};
    use aros_protocol::RunBudget;
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::tempdir().unwrap();
    let program = root.path().join("file-transport");
    fs::create_dir(root.path().join("remote")).unwrap();
    fs::create_dir(root.path().join("remote-state")).unwrap();
    fs::write(&program, r#"#!/usr/bin/python3
import json, pathlib, sys, time
root = pathlib.Path(__file__).parent
payload = json.load(sys.stdin)
with (root / 'operations').open('a') as log:
    log.write(json.dumps({key: payload.get(key) for key in ['op', 'offset', 'path', 'upload_id']}) + '\n')
gate = root / 'hold-first'
if gate.exists() and payload.get('offset') == 0 and all(payload.get(key) == value for key, value in json.loads(gate.read_text()).items()):
    (root / 'first-chunk').write_text('accepted')
    while not (root / 'release').exists():
        time.sleep(.005)
worker = payload.pop('_worker')
exec(compile(worker, '<aros-file-fixture>', 'exec'), {'__name__': '__main__', 'control_payload': payload})
"#).unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    let mut backends = vec![BackendConfig::Ssh { managed: None, backend_id: "remote".into(),
        target: "isolated-fixture".into(), workspace_root: root.path().join("remote").to_string_lossy().into_owned(),
        state_root: root.path().join("remote-state").to_string_lossy().into_owned(),
        program: program.to_string_lossy().into_owned(), options: vec![], python: "python3".into(), max_concurrent: 1 }];
    if alias {
        let mut aliased = backends[0].clone();
        if let BackendConfig::Ssh { backend_id, workspace_root, .. } = &mut aliased {
            *backend_id = "alias".into();
            workspace_root.push_str("/./");
        }
        backends.push(aliased);
    }
    options.backends.extend(backends);
    let executor = Arc::new(LocalExecutor::open_with_options(
        root.path().join("workspace"), root.path().join("execution"), options).unwrap());
    let harness = Harness::open(root.path().join("harness.sqlite"), executor.clone()).unwrap();
    harness.submit_run(RunSpec { run_id: "transfer".into(),
        scope: Scope { user_id: "owner".into(), workspace_id: "research".into(), ..Default::default() },
        model: ModelConfig { model: "not-called".into(), base_url: "http://127.0.0.1:9".into(), ..Default::default() },
        tools: crate::builtin_tools(), budget: RunBudget { max_turns: Some(1), ..Default::default() },
        workspace_root: executor.workspace().root().to_string_lossy().into_owned(), ..Default::default()
    }).unwrap();
    (root, executor, harness)
}

fn transfer_call(name: &str, action: &str) -> ToolCall {
    let mut arguments = json!({"action":action,"path":"evidence.txt","local_path":"evidence.txt"});
    arguments[if name == "files" { "backend_id" } else { "target_id" }] = json!("remote");
    ToolCall { tool_call_id: format!("transfer-{action}"), name: name.into(), arguments, ..Default::default() }
}

fn prepare_calls(harness: &Harness, calls: Vec<ToolCall>) {
    assert!(!harness.should_stop("transfer").unwrap());
    let before = harness.get_run("transfer").unwrap();
    let (turn, attempt) = harness.begin_attempt("transfer", before.revision, None, &json!({}), &before.spec.model).unwrap().unwrap();
    let mut message = Message::text("transfer", MessageRole::Assistant, "");
    message.tool_calls = calls;
    harness.commit_reply("transfer", &turn, &attempt, &crate::model::ModelReply {
        raw: json!({}), message, usage: Usage::default(), finish_reason: "tool_calls".into(),
    }).unwrap();
}

async fn first_chunk(root: &std::path::Path) -> bool {
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while !root.join("first-chunk").exists() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }).await.is_ok()
}

fn operations(root: &std::path::Path) -> Vec<Value> {
    fs::read_to_string(root.join("operations")).unwrap().lines()
        .map(|line| serde_json::from_str(line).unwrap()).collect()
}

#[test]
fn remote_claims_follow_the_selected_and_original_binding_without_observation() {
    let (root, executor, harness) = transfer_fixture_with_alias(true);
    let location = |arguments| file_location(&harness, "transfer", &call("claim", arguments)).unwrap();
    let explicit = location(json!({"action":"read","target_id":"remote","path":"folder/evidence.txt"}));
    let alias = location(json!({"action":"read","target_id":"alias","path":"./folder//evidence.txt"}));
    assert!(explicit.overlaps(&alias));
    let mut file = transfer_call("files", "download");
    file.arguments["path"] = json!("folder/evidence.txt");
    assert!(explicit.overlaps(&file_location(&harness, "transfer", &file).unwrap()));
    harness.inner.store.mutate("transfer", |_, snapshot| {
        snapshot.spec.execution_target = Some(SessionExecutionTarget {
            backend_id: Some("alias".into()), ..Default::default()
        });
        Ok(())
    }).unwrap();
    assert!(explicit.overlaps(&location(json!({"action":"read","path":"folder/evidence.txt"}))));
    let prepared = executor.prepare_start(ExecutionRequest {
        execution_id: "original-job".into(), run_id: Some("transfer".into()), tool_call_id: Some("job-tool".into()),
        backend_id: Some("remote".into()), command: vec!["true".into()], ..Default::default()
    }).unwrap();
    assert!(explicit.overlaps(&location(json!({"action":"read","execution_id":"original-job","path":"folder/evidence.txt"}))));
    assert!(explicit.overlaps(&location(json!({"action":"list","target_id":"remote","path":"folder"}))));
    assert!(!explicit.overlaps(&location(json!({"action":"read","target_id":"remote","path":"other/evidence.txt"}))));
    assert!(file_location(&harness, "transfer", &call("invalid", json!({
        "action":"read","execution_id":"original-job","target_id":"alias","path":"folder/evidence.txt"
    }))).is_err());
    let mut foreign = harness.get_run("transfer").unwrap().spec;
    foreign.run_id = "foreign".into();
    foreign.scope.user_id = "another-owner".into();
    harness.submit_run(foreign).unwrap();
    assert!(file_location(&harness, "foreign", &call("foreign", json!({
        "action":"read","execution_id":"original-job","path":"folder/evidence.txt"
    }))).err().unwrap().to_string().contains("different Run scope"));
    assert!(!root.path().join("operations").exists());
    drop(prepared);
}

#[tokio::test]
async fn received_download_is_recovered_without_overwriting_later_local_edits() {
    use aros_protocol::RunStatus;
    use aros_storage::Sql;

    for (name, cancel) in [("files", false), ("remote_compute", false), ("files", true), ("remote_compute", true)] {
        let (root, executor, harness) = transfer_fixture();
        fs::write(root.path().join("remote/evidence.txt"), "original evidence").unwrap();
        prepare_calls(&harness, vec![transfer_call(name, "download")]);
        harness.inner.store.connection.lock().unwrap().execute_batch(Sql::new("reject download result",
            "CREATE TRIGGER reject_download BEFORE UPDATE OF status ON tool_calls WHEN NEW.status='completed' BEGIN SELECT RAISE(ABORT,'download result persistence unavailable'); END;", "")).unwrap();
        assert!(harness.drive("transfer").await.unwrap_err().to_string().contains("download result persistence unavailable"));
        assert_eq!(executor.workspace().read_text("evidence.txt", 0, 100).unwrap().text, "original evidence");
        assert_eq!(harness.get_run("transfer").unwrap().status, RunStatus::Waiting);
        executor.workspace().write("evidence.txt", b"later local evidence", None).unwrap();
        fs::write(root.path().join("remote/evidence.txt"), "later remote evidence").unwrap();
        harness.inner.store.connection.lock().unwrap().execute_batch(Sql::new("restore download result",
            "DROP TRIGGER reject_download", "")).unwrap();
        if cancel {
            fs::remove_dir_all(root.path().join("remote")).unwrap();
            harness.cancel("transfer").unwrap();
        } else {
            harness.resume("transfer").unwrap();
        }
        let done = harness.drive("transfer").await.unwrap();
        if cancel {
            assert_eq!(done.status, RunStatus::Cancelled);
        } else {
            assert_eq!(done.waiting_reason.as_deref(), Some("budget"));
        }
        assert_eq!(executor.workspace().read_text("evidence.txt", 0, 100).unwrap().text, "later local evidence");
        assert_eq!(operations(root.path()).iter().filter(|op| op["op"] == "file_read").count(), 1);
        assert_eq!(done.messages.iter().filter(|message| message.role == MessageRole::Tool).count(), 1);
        let result = harness.read_events("transfer", 0, 100).unwrap().into_iter()
            .find(|event| event.kind == RunEventKind::ToolCompleted).unwrap();
        let result: ToolResult = serde_json::from_value(result.data["result"].clone()).unwrap();
        assert!(!result.is_error);
        assert_eq!(value(&result)[if name == "files" { "backend_id" } else { "target_id" }], "remote");
        assert_eq!(value(&result)["result"]["path"], "evidence.txt");
        assert_eq!(value(&result)["result"]["local_path"], "evidence.txt");
        assert_eq!(value(&result)["result"]["size_bytes"], "original evidence".len());
    }
}

async fn cancelled_transfer(action: &str) {
    use aros_protocol::RunStatus;
    use std::time::Duration;

    for name in ["files", "remote_compute"] {
        let (root, executor, harness) = transfer_fixture();
        let remote = root.path().join("remote/evidence.txt");
        let local = executor.workspace().root().join("evidence.txt");
        let (source, destination) = if action == "download" { (&remote, &local) } else { (&local, &remote) };
        fs::write(source, vec![b'x'; 1024 * 1024 + 17]).unwrap();
        fs::write(destination, "previous published evidence").unwrap();
        let gate = if action == "download" { json!({"op":"file_read","path":"evidence.txt"}) }
            else { json!({"op":"file_upload_chunk","upload_id":"tool-transfer-upload"}) };
        fs::write(root.path().join("hold-first"), gate.to_string()).unwrap();
        prepare_calls(&harness, vec![transfer_call(name, action)]);
        let owner = harness.clone();
        let driven = tokio::spawn(async move { owner.drive("transfer").await });
        let entered = first_chunk(root.path()).await;
        let control = entered.then(|| harness.cancel("transfer"));
        fs::write(root.path().join("release"), "continue").unwrap();
        let done = tokio::time::timeout(Duration::from_secs(5), driven).await.unwrap().unwrap().unwrap();
        assert!(entered, "first transfer chunk was not reached: {done:?}");
        assert_eq!(control.unwrap().unwrap().status, RunStatus::Cancelling);
        assert_eq!(done.status, RunStatus::Cancelled);
        let operations = operations(root.path());
        let chunk = if action == "download" { "file_read" } else { "file_upload_chunk" };
        assert_eq!(operations.iter().filter(|op| op["op"] == chunk).count(), 1, "{name} {action}: cancellation allowed another chunk");
        assert_eq!(fs::read(destination).unwrap(), b"previous published evidence");
        assert!(!operations.iter().any(|op| op["op"] == "file_upload_finish"));
        let completed = harness.read_events("transfer", 0, 100).unwrap().into_iter()
            .filter(|event| event.kind == RunEventKind::ToolCompleted).collect::<Vec<_>>();
        assert_eq!(completed.len(), 1);
        assert_eq!(completed[0].data["result"]["is_error"], true);
    }
}

#[tokio::test]
async fn cancelling_a_download_stops_before_another_chunk_or_local_publication() {
    cancelled_transfer("download").await;
}

#[tokio::test]
async fn cancelling_an_upload_stops_before_another_chunk_or_remote_publication() {
    cancelled_transfer("upload").await;
}

#[path = "ordering_tests.rs"]
mod ordering_tests;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Docker transport image and local OpenSSH server"]
async fn selected_compute_tool_keeps_local_files_and_scoped_transfers_distinct() {
    let mut fixture = support::Fixture::new();
    let (network, gateway) = fixture.network();
    let (username, port) = fixture.ssh(&[&gateway]);
    let (executor, _) = fixture.executor("researcher", &network);
    let executor = Arc::new(executor);
    let root = fixture.root.path();
    fs::create_dir(root.join("remote")).unwrap();
    let target = ComputeTargetWrite {
        target_id: "computer".into(),
        label: "Test computer".into(),
        host: gateway,
        port,
        username,
        workspace_root: root.join("remote").to_string_lossy().into_owned(),
        state_root: Some(root.join("remote-state").to_string_lossy().into_owned()),
        credential_ref: "secret:must-not-enter-model".into(),
        ..Default::default()
    };
    let key = fs::read_to_string(root.join("client")).unwrap();
    executor.save_compute_target(target.clone(), &key).unwrap();
    let harness = Harness::open(root.join("harness.sqlite"), executor.clone()).unwrap();
    let defaults = crate::tools::default_tools();
    assert!(!defaults.iter().any(|tool| tool.name == "remote_compute"));
    for name in ["shell", "files", "job"] {
        assert!(defaults.iter().any(|tool| tool.name == name));
    }
    assert!(crate::tools::builtin_tools()
        .iter()
        .any(|tool| tool.name == "remote_compute"));
    for (run, directory, scope) in [
        ("main", "Sessions/study/workspace", None),
        ("unified", "Sessions/study/workspace", None),
        (
            "child",
            "Sessions/study/scaling",
            Some(WorkspaceWriteScope {
                roots: vec!["Sessions/study/scaling".into()],
            }),
        ),
    ] {
        fs::create_dir_all(executor.workspace().root().join(directory)).unwrap();
        harness
            .submit_run(RunSpec {
                run_id: run.into(),
                scope: Scope {
                    user_id: "researcher".into(),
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
                    "Use the configured computer",
                )],
                tools: if run == "unified" {
                    defaults.clone()
                } else {
                    vec![spec()]
                },
                workspace_root: executor.workspace().root().to_string_lossy().into_owned(),
                working_directory: directory.into(),
                write_scope: scope,
                execution_target: (run == "child").then(|| SessionExecutionTarget {
                    backend_id: Some("computer".into()),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .unwrap();
    }
    assert_eq!(
        harness.get_run("main").unwrap().spec.tools[0].name,
        "remote_compute"
    );
    let targets = invoke(
        &harness,
        "main",
        &call("targets", json!({"action":"targets"})),
    )
    .await
    .unwrap();
    assert!(!serde_json::to_string(&targets).unwrap().contains("secret:"));
    assert_eq!(value(&targets)["selected_target"], "computer");
    executor
        .workspace()
        .write("Sessions/study/workspace/input.txt", b"five", None)
        .unwrap();
    invoke(
        &harness,
        "main",
        &call(
            "upload",
            json!({"action":"upload","local_path":"input.txt","path":"input.txt"}),
        ),
    )
    .await
    .unwrap();
    let request = call(
        "compute",
        json!({"action":"run","command":["python3","-c","from pathlib import Path; Path('result.txt').write_text(Path('input.txt').read_text()+' units'); print('finished')"]}),
    );
    let started = invoke(&harness, "main", &request).await.unwrap();
    assert_eq!(value(&started)["backend_id"], "computer");
    assert_eq!(value(&started)["execution_id"], "job-compute");
    assert_eq!(
        support::finish(&executor, "job-compute").status,
        ExecutionStatus::Completed
    );
    let receipt = crate::job_tools::invoke(
        &harness,
        "main",
        &ToolCall {
            tool_call_id: "collect".into(),
            name: "job".into(),
            arguments: json!({"action":"collect","execution_id":"job-compute"}),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(!receipt.is_error);
    assert_eq!(value(&receipt)["status"], "completed");
    assert_eq!(value(&receipt)["exit_code"], 0);
    let text = invoke(
        &harness,
        "main",
        &call(
            "read",
            json!({"action":"read","path":"result.txt","execution_id":"job-compute"}),
        ),
    )
    .await
    .unwrap();
    assert!(serde_json::to_string(&text).unwrap().contains("five units"));
    invoke(
        &harness,
        "main",
        &call(
            "download",
            json!({"action":"download","path":"result.txt","local_path":"result.txt"}),
        ),
    )
    .await
    .unwrap();
    assert_eq!(
        fs::read(
            executor
                .workspace()
                .root()
                .join("Sessions/study/workspace/result.txt")
        )
        .unwrap(),
        b"five units"
    );
    assert!(!executor.workspace().root().join("input.txt").exists());
    invoke(
        &harness,
        "child",
        &call(
            "child-download",
            json!({"action":"download","path":"result.txt","local_path":"result.txt"}),
        ),
    )
    .await
    .unwrap();
    assert!(invoke(
        &harness,
        "child",
        &call(
            "outside-download",
            json!({"action":"download","path":"result.txt","local_path":"../workspace/outside.txt"})
        )
    )
    .await
    .is_err());
    assert!(invoke(
        &harness,
        "child",
        &call(
            "child-write",
            json!({"action":"write","path":"child.txt","content":"should not be written"})
        )
    )
    .await
    .is_err());
    assert!(invoke(
        &harness,
        "child",
        &call(
            "child-run",
            json!({"action":"run","command":["touch","child.txt"]})
        )
    )
    .await
    .is_err());
    assert!(!root.join("remote/child.txt").exists());

    let local_root = executor.workspace().root().join("Sessions/study/workspace");
    let local = dispatch(
        &harness,
        "unified",
        "local-shell",
        "shell",
        json!({"command":["python3","-c","from pathlib import Path; Path('local-only.txt').write_text('local'); print(Path.cwd())"]}),
    )
    .await;
    assert!(!local.is_error, "{}", value(&local));
    assert_eq!(value(&local)["backend_id"], "local");
    assert_eq!(value(&local)["cwd"], ".");
    assert_eq!(
        value(&local)["stdout"].as_str().unwrap().trim(),
        local_root.to_str().unwrap()
    );
    assert_eq!(
        executor.execution_request("exec-local-shell").unwrap().cwd,
        "Sessions/study/workspace"
    );
    assert_eq!(
        fs::read(local_root.join("local-only.txt")).unwrap(),
        b"local"
    );
    assert!(!root.join("remote/local-only.txt").exists());

    fs::create_dir(root.join("remote/analysis")).unwrap();
    let upload = dispatch(
        &harness,
        "unified",
        "files-upload",
        "files",
        json!({"action":"upload","backend_id":"computer","local_path":"input.txt","path":"analysis/input.txt"}),
    )
    .await;
    assert!(!upload.is_error, "{}", value(&upload));
    assert_eq!(value(&upload)["backend_id"], "computer");
    assert_eq!(value(&upload)["result"]["path"], "analysis/input.txt");
    assert_eq!(value(&upload)["result"]["local_path"], "input.txt");
    assert_eq!(
        fs::read(root.join("remote/analysis/input.txt")).unwrap(),
        b"five"
    );

    let remote = dispatch(
        &harness,
        "unified",
        "remote-shell",
        "shell",
        json!({"backend_id":"computer","cwd":"analysis","command":["python3","-c","from pathlib import Path; Path('result.txt').write_text(Path('input.txt').read_text()+' unified'); print(Path.cwd())"]}),
    )
    .await;
    assert!(!remote.is_error, "{}", value(&remote));
    assert_eq!(value(&remote)["execution_id"], "exec-remote-shell");
    assert_eq!(value(&remote)["backend_id"], "computer");
    assert_eq!(value(&remote)["cwd"], "analysis");
    assert_eq!(value(&remote)["exit_code"], 0);
    assert_eq!(
        value(&remote)["stdout"].as_str().unwrap().trim(),
        root.join("remote/analysis").to_str().unwrap()
    );
    assert_eq!(
        executor.execution_request("exec-remote-shell").unwrap().cwd,
        "analysis"
    );
    assert_eq!(
        fs::read(root.join("remote/analysis/result.txt")).unwrap(),
        b"five unified"
    );
    assert!(!local_root.join("analysis").exists());

    let collected = dispatch(
        &harness,
        "unified",
        "collect-shell",
        "job",
        json!({"action":"collect","execution_id":"exec-remote-shell"}),
    )
    .await;
    assert!(!collected.is_error, "{}", value(&collected));
    assert_eq!(value(&collected)["backend_id"], "computer");
    assert_eq!(value(&collected)["stdout_output"]["text"], value(&remote)["stdout"]);
    assert_eq!(value(&collected)["status"], "completed");
    assert_eq!(value(&collected)["exit_code"], 0);

    let download = dispatch(
        &harness,
        "unified",
        "files-download",
        "files",
        json!({"action":"download","backend_id":"computer","path":"analysis/result.txt","local_path":"downloaded-unified.txt"}),
    )
    .await;
    assert!(!download.is_error, "{}", value(&download));
    assert_eq!(value(&download)["result"]["path"], "analysis/result.txt");
    assert_eq!(
        value(&download)["result"]["local_path"],
        "downloaded-unified.txt"
    );
    assert_eq!(
        fs::read(local_root.join("downloaded-unified.txt")).unwrap(),
        b"five unified"
    );
    assert!(!executor
        .workspace()
        .root()
        .join("downloaded-unified.txt")
        .exists());

    let second_root = root.join("other-remote");
    fs::create_dir(&second_root).unwrap();
    fs::write(second_root.join("result.txt"), "other server").unwrap();
    fs::create_dir(second_root.join("analysis")).unwrap();
    fs::write(second_root.join("analysis/result.txt"), "new workspace").unwrap();
    executor
        .save_compute_target(
            ComputeTargetWrite {
                target_id: "other".into(),
                label: "Other computer".into(),
                workspace_root: second_root.to_string_lossy().into_owned(),
                state_root: Some(root.join("other-state").to_string_lossy().into_owned()),
                ..target.clone()
            },
            &key,
        )
        .unwrap();
    assert!(invoke(
        &harness,
        "main",
        &call("choose", json!({"action":"read","path":"result.txt"}))
    )
    .await
    .unwrap_err()
    .to_string()
    .contains("target_id"));
    let other = invoke(
        &harness,
        "main",
        &call(
            "other",
            json!({
                "action":"read","target_id":"other","path":"result.txt"
            }),
        ),
    )
    .await
    .unwrap();
    assert_eq!(value(&other)["target_id"], "other");
    assert_eq!(value(&other)["result"]["text"], "other server");

    executor
        .save_compute_target(
            ComputeTargetWrite {
                workspace_root: second_root.to_string_lossy().into_owned(),
                ..target
            },
            &key,
        )
        .unwrap();
    let original = invoke(&harness, "main", &call("original", json!({
        "action":"download","execution_id":"job-compute","path":"result.txt","local_path":"retained.txt"
    }))).await.unwrap();
    assert_eq!(value(&original)["target_id"], "computer");
    assert_eq!(
        fs::read(
            executor
                .workspace()
                .root()
                .join("Sessions/study/workspace/retained.txt")
        )
        .unwrap(),
        b"five units"
    );

    let retained = dispatch(
        &harness,
        "unified",
        "files-retained",
        "files",
        json!({"action":"download","execution_id":"exec-remote-shell","path":"analysis/result.txt","local_path":"retained-unified.txt"}),
    )
    .await;
    assert!(!retained.is_error, "{}", value(&retained));
    assert_eq!(value(&retained)["backend_id"], "computer");
    assert_eq!(value(&retained)["result"]["path"], "analysis/result.txt");
    assert_eq!(
        value(&retained)["result"]["local_path"],
        "retained-unified.txt"
    );
    assert_eq!(
        fs::read(local_root.join("retained-unified.txt")).unwrap(),
        b"five unified"
    );
    assert_eq!(fs::read(local_root.join("input.txt")).unwrap(), b"five");

    let failed_shell = dispatch(
        &harness,
        "unified",
        "failed-shell",
        "shell",
        json!({"backend_id":"other","command":["python3","-c","raise SystemExit(7)"]}),
    )
    .await;
    assert!(failed_shell.is_error);
    assert_eq!(value(&failed_shell)["backend_id"], "other");
    assert_eq!(value(&failed_shell)["cwd"], ".");
    assert_eq!(value(&failed_shell)["exit_code"], 7);
    let failed_collect = dispatch(
        &harness,
        "unified",
        "collect-failed-shell",
        "job",
        json!({"action":"collect","execution_id":"exec-failed-shell"}),
    )
    .await;
    assert!(failed_collect.is_error);
    assert_eq!(value(&failed_collect)["backend_id"], "other");
    assert_eq!(value(&failed_collect)["exit_code"], 7);

    invoke(
        &harness,
        "main",
        &call(
            "failed-command",
            json!({
                "action":"run","target_id":"other","command":["python3","-c","raise SystemExit(7)"]
            }),
        ),
    )
    .await
    .unwrap();
    assert_eq!(
        support::finish(&executor, "job-failed-command").exit_code,
        Some(7)
    );
    let failed = crate::job_tools::invoke(
        &harness,
        "main",
        &ToolCall {
            tool_call_id: "collect-failed".into(),
            name: "job".into(),
            arguments: json!({"action":"collect","execution_id":"job-failed-command"}),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(failed.is_error);
    assert_eq!(value(&failed)["exit_code"], 7);
}
