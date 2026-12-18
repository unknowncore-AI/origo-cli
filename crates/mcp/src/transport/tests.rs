use super::*;
use crate::McpRegistry;

async fn unread_stdio(root: &std::path::Path) -> Connection {
    let config = McpServerConfig {
        server_id: "unread".into(),
        command: Some(crate::tests::test_python()),
        args: vec!["-c".into(), "import time; time.sleep(60)".into()],
        ..Default::default()
    };
    let stdio = Stdio::spawn(&config, &Resolved {
        cwd: root.to_owned(), env: Default::default(), headers: Default::default(),
        secrets: Vec::new(), oauth: None,
    }, Roots::new(root).unwrap(), &ConnectionPolicy::default(), &crate::personal_process_preparer())
        .await.unwrap();
    Connection {
        transport: Transport::Stdio(stdio), version: MODERN.into(), info: json!({}),
        connection_id: uuid::Uuid::new_v4().to_string(),
        capabilities: json!({}), secrets: Vec::new(), credentials: String::new(),
        session_root_uri: None, timeout: Duration::from_secs(5), invoked: AtomicBool::new(false),
    }
}

#[tokio::test]
async fn stdio_request_timeout_does_not_wait_for_a_blocked_cancellation_notification() {
    let root = tempfile::tempdir().unwrap();
    let connection = unread_stdio(root.path()).await;
    let result = tokio::time::timeout(Duration::from_secs(1), connection.rpc_with_timeout(
        "tools/call", json!({"name":"echo","data":"x".repeat(256 * 1024)}), None,
        Duration::from_millis(50),
    )).await;
    connection.close().await;
    assert!(result.is_ok(), "MCP request timeout waited for the full stdin pipe");
    assert!(matches!(result.unwrap(), Err(McpError::Transport(message)) if message.contains("timed out")));
    assert!(!connection.alive());
}

#[tokio::test]
async fn cancelling_a_partial_stdio_frame_retires_the_connection() {
    let root = tempfile::tempdir().unwrap();
    let connection = unread_stdio(root.path()).await;
    let mut request = Box::pin(connection.rpc("tools/call",
        json!({"name":"echo","data":"x".repeat(256 * 1024)}), None));
    tokio::select! {
        result = &mut request => panic!("unread pipe unexpectedly accepted the frame: {result:?}"),
        _ = tokio::time::sleep(Duration::from_millis(50)) => {},
    }
    let Transport::Stdio(stdio) = &connection.transport else { panic!("expected stdio"); };
    assert_eq!(stdio.pending.lock().unwrap().len(), 1);
    drop(request);
    assert_eq!(stdio.pending.lock().unwrap().len(), 0);
    let alive = connection.alive();
    connection.close().await;
    assert!(!alive, "a partial protocol frame must not precede a later request");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn cancelling_an_unsent_stdio_frame_keeps_the_connection() {
    use std::os::fd::AsRawFd;

    let root = tempfile::tempdir().unwrap();
    let connection = unread_stdio(root.path()).await;
    let Transport::Stdio(stdio) = &connection.transport else { panic!("expected stdio"); };
    let capacity = {
        let input = stdio.input.lock().await;
        let capacity = unsafe { libc::fcntl(input.as_ref().unwrap().as_raw_fd(), libc::F_GETPIPE_SZ) };
        assert!(capacity > 0);
        capacity as usize
    };
    let mut body = json!({"padding":""});
    let framing = serde_json::to_vec(&body).unwrap().len() + 1;
    body["padding"] = json!("x".repeat(capacity - framing));
    stdio.send(&body).await.unwrap();
    let mut request = Box::pin(connection.rpc("tools/call", json!({"name":"echo"}), None));
    tokio::select! {
        result = &mut request => panic!("full pipe unexpectedly accepted another request: {result:?}"),
        _ = tokio::time::sleep(Duration::from_millis(50)) => {},
    }
    assert_eq!(stdio.pending.lock().unwrap().len(), 1);
    drop(request);
    assert_eq!(stdio.pending.lock().unwrap().len(), 0);
    let alive = connection.alive();
    connection.close().await;
    assert!(alive, "cancelling before writing any bytes must preserve the connection");
}

#[tokio::test]
async fn cancelling_a_stdio_request_removes_its_response_waiter() {
    let root = tempfile::tempdir().unwrap();
    let registry = McpRegistry::open(root.path().join("mcp.sqlite"), root.path(),
        Arc::new(|_| Ok("unused".into()))).unwrap();
    let config = McpServerConfig {
        server_id: "fixture".into(),
        command: Some(crate::tests::test_python()),
        args: vec![format!("{}/tests/fixtures/server.py", env!("CARGO_MANIFEST_DIR")),
            "--state".into(), root.path().join("peer").to_string_lossy().into()],
        timeout_ms: 10_000,
        ..Default::default()
    };
    registry.save_server(config.clone()).unwrap();
    let connection = registry.connection(&config).await.unwrap();
    let Transport::Stdio(stdio) = &connection.transport else { panic!("expected stdio"); };
    let mut response = Box::pin(connection.rpc("tools/call",
        json!({"name":"echo","arguments":{"delay_seconds":5}}), None));
    let state_path = root.path().join("peer/state.json");
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            tokio::select! {
                result = &mut response => panic!("response arrived before cancellation: {result:?}"),
                _ = tokio::time::sleep(Duration::from_millis(5)) => {},
            }
            if std::fs::read(&state_path).ok()
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                .is_some_and(|state| state["count"] == 1) { break; }
        }
    }).await.unwrap();
    assert_eq!(stdio.pending.lock().unwrap().len(), 1);
    drop(response);
    let retained = stdio.pending.lock().unwrap().len();
    registry.close().await;
    assert_eq!(retained, 0);
}
