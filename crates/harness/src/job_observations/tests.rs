#![cfg(target_os = "linux")]
use super::*;
use aros_execution::{BackendConfig, ExecutorOptions, LocalExecutor};
use aros_protocol::*;
use serde_json::json;
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

async fn model() -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        let header = loop {
            let mut data = [0; 4096];
            let count = socket.read(&mut data).await.unwrap();
            assert!(count > 0);
            request.extend_from_slice(&data[..count]);
            if let Some(index) = request.windows(4).position(|value| value == b"\r\n\r\n") {
                break index + 4;
            }
        };
        let size: usize = String::from_utf8_lossy(&request[..header])
            .lines()
            .find_map(|line| {
                line.to_ascii_lowercase()
                    .strip_prefix("content-length:")
                    .map(|size| size.trim().parse().unwrap())
            })
            .unwrap();
        while request.len() < header + size {
            let mut data = [0; 4096];
            let count = socket.read(&mut data).await.unwrap();
            assert!(count > 0);
            request.extend_from_slice(&data[..count]);
        }
        let body = json!({"choices":[{"message":{"role":"assistant","content":"The foreground research can proceed."},"finish_reason":"stop"}],"usage":{"prompt_tokens":7,"completion_tokens":3,"total_tokens":10}}).to_string();
        socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).as_bytes()).await.unwrap();
    });
    (url, server)
}

fn fixture(url: &str) -> (tempfile::TempDir, Arc<LocalExecutor>, Harness) {
    let root = tempfile::tempdir().unwrap();
    let program = root.path().join("remote");
    fs::write(&program, r#"#!/usr/bin/python3
import json, pathlib, sys, time
payload=json.load(sys.stdin)
root=pathlib.Path(__file__).parent
with (root/'reads').open('a') as log: log.write(payload['op']+'\n')
assert payload['op']=='output'
deadline=time.monotonic()+8
while not (root/'release').exists() and time.monotonic()<deadline: time.sleep(.01)
data=b'background scientific result'
offset=payload['offset']; selected=data[offset:offset+payload['max_bytes']]
print(json.dumps({'ok':{'data':list(selected),'offset':offset,'next_offset':offset+len(selected),'total_bytes':len(data),'truncated':False}}))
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
            run_id: "foreground".into(),
            scope: Scope {
                user_id: "owner".into(),
                workspace_id: "research".into(),
                ..Default::default()
            },
            model: ModelConfig {
                base_url: url.into(),
                model: "fixture".into(),
                request_timeout_ms: Some(1000),
                ..Default::default()
            },
            messages: vec![Message::text(
                "question",
                MessageRole::User,
                "Continue independent work",
            )],
            workspace_root: executor.workspace().root().to_string_lossy().into_owned(),
            ..Default::default()
        })
        .unwrap();
    let path = root.path().join("state/executions/remote-result");
    fs::create_dir(&path).unwrap();
    let request = ExecutionRequest {
        execution_id: "remote-result".into(),
        run_id: Some("foreground".into()),
        tool_call_id: Some("background".into()),
        command: vec!["original scientific job".into()],
        backend_id: Some("remote".into()),
        ..Default::default()
    };
    fs::write(
        path.join("request.json"),
        serde_json::to_vec(&request).unwrap(),
    )
    .unwrap();
    fs::write(
        path.join("backend.json"),
        serde_json::to_vec(&backend).unwrap(),
    )
    .unwrap();
    fs::write(
        path.join("receipt.json"),
        serde_json::to_vec(&ExecutionReceipt {
            execution_id: request.execution_id.clone(),
            run_id: request.run_id,
            tool_call_id: request.tool_call_id,
            status: ExecutionStatus::Completed,
            backend_id: Some("remote".into()),
            backend_execution_id: Some("remote-result".into()),
            exit_code: Some(0),
            ..Default::default()
        })
        .unwrap(),
    )
    .unwrap();
    harness
        .watch_job(
            "foreground",
            &ToolCall {
                tool_call_id: "background".into(),
                name: "job".into(),
                arguments: json!({"action":"start"}),
                ..Default::default()
            },
            "remote-result",
        )
        .unwrap();
    (root, executor, harness)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn standalone_drive_and_host_style_observation_share_remote_output_without_waiting() {
    let (url, server) = model().await;
    let (root, _executor, harness) = fixture(&url);
    let done = tokio::time::timeout(Duration::from_secs(1), harness.drive("foreground"))
        .await
        .expect("foreground model waited for background output")
        .unwrap();
    assert_eq!(done.status, RunStatus::Completed);
    server.await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while !root.path().join("reads").exists() {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    for _ in 0..20 {
        harness.observe_job("remote-result").unwrap();
    }
    assert_eq!(
        fs::read_to_string(root.path().join("reads")).unwrap(),
        "output\n"
    );
    assert!(harness.job_inbox(None, 0, 50).unwrap().items.is_empty());
    let explicit = harness.clone();
    let synchronizing = tokio::task::spawn_blocking(move || explicit.refresh_job("remote-result"));
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(
        !synchronizing.is_finished(),
        "explicit refresh did not share the active output claim"
    );
    fs::write(root.path().join("release"), b"continue").unwrap();
    synchronizing.await.unwrap().unwrap();
    tokio::time::timeout(Duration::from_secs(3), harness.join_job_observations())
        .await
        .unwrap();
    let inbox = harness.job_inbox(None, 0, 50).unwrap();
    assert_eq!(inbox.items.len(), 1);
    assert_eq!(inbox.items[0].stdout.data, b"background scientific result");
    harness.refresh_job("remote-result").unwrap();
    assert_eq!(
        harness.job_inbox(None, 0, 50).unwrap().items[0].delivery_id,
        inbox.items[0].delivery_id
    );
    assert_eq!(
        fs::read_to_string(root.path().join("reads")).unwrap(),
        "output\noutput\n"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_output_observation_does_not_keep_the_dropped_harness_owner_alive() {
    let (root, executor, harness) = fixture("http://127.0.0.1:9/v1");
    harness.observe_job("remote-result").unwrap();
    let observations = harness.inner.job_observations.clone();
    let deadline = Instant::now() + Duration::from_secs(2);
    while !root.path().join("reads").exists() {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    drop(harness);
    let reopened = Harness::open(root.path().join("harness.sqlite"), executor)
        .expect("remote output retained the previous database owner");
    fs::write(root.path().join("release"), b"continue").unwrap();
    // An old worker may finish its read, but must not publish through a dropped
    // owner. The new owner rebuilds the same derived result from its receipt.
    while observations
        .slots
        .lock()
        .unwrap()
        .values()
        .any(|slot| slot.strong_count() != 0)
    {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(reopened.job_inbox(None, 0, 50).unwrap().items.is_empty());
    reopened.refresh_job("remote-result").unwrap();
    assert_eq!(reopened.job_inbox(None, 0, 50).unwrap().items.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_collects_started_resources_even_when_an_execution_remains_unknown() {
    let (root, executor, harness) = fixture("http://127.0.0.1:9/v1");
    let peer = root.path().join("workspace/mcp-peer.py");
    fs::write(&peer, r#"import json, pathlib, sys
for line in sys.stdin:
    message=json.loads(line)
    if 'id' not in message: continue
    if message['method']=='initialize':
        result={'protocolVersion':message['params']['protocolVersion'],'capabilities':{'tools':{}},'serverInfo':{'name':'shutdown-fixture','version':'1'}}
    else: result={'tools':[]}
    print(json.dumps({'jsonrpc':'2.0','id':message['id'],'result':result}),flush=True)
pathlib.Path(__file__).with_name('mcp-closed').write_text('closed')
"#).unwrap();
    harness
        .inner
        .mcp
        .save_server(McpServerConfig {
            server_id: "shutdown-fixture".into(),
            protocol_version: Some("2025-11-25".into()),
            command: Some("/usr/bin/python3".into()),
            args: vec![peer.to_string_lossy().into_owned()],
            timeout_ms: 3000,
            ..Default::default()
        })
        .unwrap();
    harness.discover_mcp("shutdown-fixture").await.unwrap();
    assert!(!harness.should_stop("foreground").unwrap());
    let before = harness.get_run("foreground").unwrap();
    let (turn, attempt) = harness
        .begin_attempt(
            "foreground",
            before.revision,
            None,
            &json!({}),
            &before.spec.model,
        )
        .unwrap()
        .unwrap();
    let call = ToolCall {
        tool_call_id: "unknown".into(),
        name: "shell".into(),
        arguments: json!({"command":["original work"]}),
        ..Default::default()
    };
    let mut message = Message::text("work", MessageRole::Assistant, "");
    message.tool_calls.push(call.clone());
    harness
        .commit_reply(
            "foreground",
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
    let unknown = root.path().join("state/executions/unknown");
    fs::create_dir(&unknown).unwrap();
    fs::write(
        unknown.join("request.json"),
        serde_json::to_vec(&ExecutionRequest {
            execution_id: "unknown".into(),
            run_id: Some("foreground".into()),
            tool_call_id: Some(call.tool_call_id.clone()),
            command: vec!["original work".into()],
            ..Default::default()
        })
        .unwrap(),
    )
    .unwrap();
    fs::write(
        unknown.join("receipt.json"),
        serde_json::to_vec(&ExecutionReceipt {
            execution_id: "unknown".into(),
            run_id: Some("foreground".into()),
            tool_call_id: Some(call.tool_call_id.clone()),
            status: ExecutionStatus::Unknown,
            ..Default::default()
        })
        .unwrap(),
    )
    .unwrap();
    harness
        .inner
        .store
        .mutate_state("foreground", |tx, _| {
            tx.execute(
                crate::store::queries::START_TOOL,
                aros_storage::params![call.tool_call_id, "unknown"],
            )?;
            Ok(())
        })
        .unwrap();
    harness
        .inner
        .job_observations
        .admission
        .set_user_limit("remote", 1)
        .unwrap();
    harness.observe_job("remote-result").unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while !root.path().join("reads").exists() {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let source = root.path().join("state/executions/remote-result");
    for index in 0..6 {
        let id = format!("queued-{index}");
        let path = root.path().join("state/executions").join(&id);
        fs::create_dir(&path).unwrap();
        let mut request: ExecutionRequest =
            serde_json::from_slice(&fs::read(source.join("request.json")).unwrap()).unwrap();
        request.execution_id = id.clone();
        request.tool_call_id = Some(id.clone());
        let mut receipt: ExecutionReceipt =
            serde_json::from_slice(&fs::read(source.join("receipt.json")).unwrap()).unwrap();
        receipt.execution_id = id.clone();
        receipt.tool_call_id = Some(id.clone());
        receipt.backend_execution_id = Some(id.clone());
        fs::write(
            path.join("request.json"),
            serde_json::to_vec(&request).unwrap(),
        )
        .unwrap();
        fs::write(
            path.join("receipt.json"),
            serde_json::to_vec(&receipt).unwrap(),
        )
        .unwrap();
        fs::copy(source.join("backend.json"), path.join("backend.json")).unwrap();
        harness
            .watch_job(
                "foreground",
                &ToolCall {
                    tool_call_id: id.clone(),
                    name: "job".into(),
                    arguments: json!({"action":"start"}),
                    ..Default::default()
                },
                &id,
            )
            .unwrap();
        harness.observe_job(&id).unwrap();
    }
    let closing = harness.clone();
    let stopped = tokio::spawn(async move { closing.shutdown().await });
    while !harness.inner.shutting_down.load(Ordering::Acquire) {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        !stopped.is_finished(),
        "shutdown did not collect the already active output"
    );
    fs::write(root.path().join("release"), b"continue").unwrap();
    let error = tokio::time::timeout(Duration::from_secs(3), stopped)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert!(error.to_string().contains("unknown outcome"));
    assert_eq!(
        fs::read(root.path().join("workspace/mcp-closed")).unwrap(),
        b"closed"
    );
    assert_eq!(
        executor
            .receipt_snapshot("unknown")
            .unwrap()
            .unwrap()
            .status,
        ExecutionStatus::Unknown
    );
    assert_eq!(
        fs::read_to_string(root.path().join("reads")).unwrap(),
        "output\noutput\n"
    );
    assert_eq!(harness.job_inbox(None, 0, 50).unwrap().items.len(), 1);
    assert_eq!(harness.pending_job_ids(None, 100).unwrap().len(), 6);
    drop(harness);
    let reopened = Harness::open(root.path().join("harness.sqlite"), executor).unwrap();
    reopened.refresh_jobs().unwrap();
    assert_eq!(reopened.job_inbox(None, 0, 50).unwrap().items.len(), 7);
    assert!(reopened.pending_job_ids(None, 100).unwrap().is_empty());
}
