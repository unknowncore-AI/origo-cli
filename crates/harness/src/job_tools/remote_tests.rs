use super::*;
use aros_execution::{BackendConfig, ExecutorOptions};
use aros_protocol::*;
use std::{fs, os::unix::fs::PermissionsExt, sync::Arc};

fn call(action: &str) -> ToolCall {
    ToolCall {
        tool_call_id: format!("observe-{action}"),
        name: "job".into(),
        arguments: json!({"action":action,"execution_id":"slow-job","wait_ms":0}),
        ..Default::default()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_observation_keeps_wait_and_cancel_responsive_and_scoped() {
    let root = tempfile::tempdir().unwrap();
    let program = root.path().join("remote");
    fs::write(
        &program,
        r#"#!/usr/bin/python3
import json, pathlib, sys, time
payload=json.load(sys.stdin)
root=pathlib.Path(__file__).parent
job=root/'state'/'executions'/'slow-job'
receipt=json.loads((job/'receipt.json').read_text())
with (root/'operations').open('a') as log: log.write(payload['op']+'\n')
if payload['op']=='receipt':
    deadline=time.monotonic()+8
    while not (root/'release').exists() and time.monotonic()<deadline: time.sleep(.01)
if payload['op']=='cancel': receipt['status']='cancelled'
print(json.dumps({'ok':receipt}))
"#,
    )
    .unwrap();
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
    for (id, project) in [("owner", "project"), ("other", "another-project")] {
        harness
            .submit_run(RunSpec {
                run_id: id.into(),
                scope: Scope {
                    user_id: "user".into(),
                    workspace_id: "workspace".into(),
                    project_id: Some(project.into()),
                },
                model: ModelConfig {
                    base_url: "http://127.0.0.1:9/v1".into(),
                    model: "unused".into(),
                    ..Default::default()
                },
                messages: vec![Message::text(
                    "goal",
                    MessageRole::User,
                    "Preserve background scientific work",
                )],
                workspace_root: executor.workspace().root().to_string_lossy().into_owned(),
                ..Default::default()
            })
            .unwrap();
    }
    let directory = root.path().join("state/executions/slow-job");
    fs::create_dir(&directory).unwrap();
    let request = ExecutionRequest {
        execution_id: "slow-job".into(),
        run_id: Some("owner".into()),
        tool_call_id: Some("start-job".into()),
        command: vec!["original remote scientific work".into()],
        backend_id: Some("remote".into()),
        ..Default::default()
    };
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
            status: ExecutionStatus::Running,
            backend_id: Some("remote".into()),
            backend_execution_id: Some("slow-job".into()),
            ..Default::default()
        })
        .unwrap(),
    )
    .unwrap();
    let mut status = call("status");
    status.arguments.as_object_mut().unwrap().remove("wait_ms");
    assert!(invoke(&harness, "other", &status).await.is_err());
    assert!(
        !root.path().join("operations").exists(),
        "unrelated scope contacted the backend"
    );
    let before = Instant::now();
    let result = tokio::time::timeout(Duration::from_secs(1), invoke(&harness, "owner", &status))
        .await
        .unwrap()
        .unwrap();
    assert!(!result.is_error);
    assert!(before.elapsed() < Duration::from_secs(1));
    let deadline = Instant::now() + Duration::from_secs(2);
    while !root.path().join("operations").exists() {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let waited = tokio::time::timeout(
        Duration::from_secs(1),
        invoke(&harness, "owner", &call("wait")),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(!waited.is_error);
    harness.pause("owner").unwrap();
    let mut waiting = call("wait");
    waiting.arguments["wait_ms"] = json!(30_000);
    let paused = tokio::time::timeout(Duration::from_secs(1), invoke(&harness, "owner", &waiting))
        .await
        .unwrap()
        .unwrap();
    let ContentBlock::Text { text } = &paused.content[0] else {
        panic!("receipt")
    };
    assert_eq!(
        serde_json::from_str::<Value>(text).unwrap()["wait_interrupted"],
        true
    );
    let mut cancel = call("cancel");
    cancel.arguments.as_object_mut().unwrap().remove("wait_ms");
    tokio::time::timeout(Duration::from_secs(1), invoke(&harness, "owner", &cancel))
        .await
        .unwrap()
        .unwrap();
    assert!(directory.join("cancel").exists());
    assert_eq!(
        executor
            .receipt_snapshot("slow-job")
            .unwrap()
            .unwrap()
            .status,
        ExecutionStatus::Running
    );
    fs::write(root.path().join("release"), b"continue").unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if executor
            .receipt_snapshot("slow-job")
            .unwrap()
            .unwrap()
            .status
            == ExecutionStatus::Cancelled
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "durable cancellation was not delivered"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(
        fs::read_to_string(root.path().join("operations"))
            .unwrap()
            .lines()
            .filter(|line| *line == "cancel")
            .count(),
        1
    );
    assert_eq!(harness.get_run("owner").unwrap().turn_count, 0);
}
