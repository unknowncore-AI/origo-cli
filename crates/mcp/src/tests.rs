use super::*;

pub(crate) fn test_python() -> String {
    std::env::var("AROS_TEST_PYTHON")
        .unwrap_or_else(|_| if cfg!(windows) { "python" } else { "python3" }.into())
}

fn cancellation_registry(root: &Path, timeout_ms: u64) -> Arc<McpRegistry> {
    let registry = Arc::new(McpRegistry::open(root.join("mcp.sqlite"), root,
        Arc::new(|_| Ok("unused".into()))).unwrap());
    registry.save_server(McpServerConfig {
        server_id: "fixture".into(),
        command: Some(test_python()),
        args: vec![format!("{}/tests/fixtures/server.py", env!("CARGO_MANIFEST_DIR")),
            "--state".into(), root.join("peer").to_string_lossy().into(),
            "--era".into(), "legacy".into(), "--request-scope".into()],
        timeout_ms,
        ..Default::default()
    }).unwrap();
    registry
}

fn delayed_read(id: &str) -> McpRequest {
    McpRequest {
        invocation_id: id.into(), method: "tools/call".into(),
        params: json!({"name":"echo","arguments":{"delay_seconds":5}})
            .as_object().unwrap().clone().into_iter().collect(),
        run_id: Some("original-run".into()), tool_call_id: Some(id.into()),
    }
}

async fn interrupt_read(registry: &Arc<McpRegistry>, request: McpRequest) {
    let owner = registry.clone();
    let id = request.invocation_id.clone();
    let pending = tokio::spawn(async move { owner.request("fixture", request).await });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if registry.receipt(&id).is_ok_and(|receipt| receipt.status == "dispatching") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }).await.unwrap();
    pending.abort();
    assert!(pending.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn interrupted_read_releases_connection_and_retains_original_failure() {
    let root = tempfile::tempdir().unwrap();
    let registry = cancellation_registry(root.path(), 10_000);
    let request = delayed_read("interrupted-read");
    interrupt_read(&registry, request.clone()).await;
    let receipt = registry.receipt(&request.invocation_id).unwrap();
    assert_eq!(receipt.status, "failed");
    assert_eq!(receipt.run_id, request.run_id);
    assert_eq!(receipt.tool_call_id, request.tool_call_id);
    assert!(receipt.result.is_none());
    assert!(receipt.error.as_ref().unwrap().message.contains("caller disconnected"));
    assert!(registry.connections.lock().unwrap().is_empty());
    assert_eq!(registry.request("fixture", request.clone()).await.unwrap(), receipt);
    drop(registry);
    let registry = cancellation_registry(root.path(), 10_000);
    assert_eq!(registry.request("fixture", request).await.unwrap(), receipt);
    assert!(registry.connections.lock().unwrap().is_empty());
}

#[tokio::test]
async fn interrupted_read_keeps_an_existing_remote_task_available() {
    let root = tempfile::tempdir().unwrap();
    let registry = cancellation_registry(root.path(), 10_000);
    let task = registry.request("fixture", McpRequest {
        invocation_id: "original-task".into(), method: "tools/call".into(),
        params: json!({"name":"task"}).as_object().unwrap().clone().into_iter().collect(),
        ..Default::default()
    }).await.unwrap();
    assert_eq!(task.status, "task");
    interrupt_read(&registry, delayed_read("read-during-task")).await;
    assert_eq!(registry.receipt("read-during-task").unwrap().status, "failed");
    assert_eq!(registry.receipt("original-task").unwrap(), task);
    assert_eq!(registry.connections.lock().unwrap().len(), 1);
    tokio::time::sleep(std::time::Duration::from_millis(110)).await;
    let result = registry.poll("original-task").await.unwrap();
    assert_eq!(result.status, "completed");
    assert_eq!(result.task_id, task.task_id);
    assert!(result.result.is_some());
    assert!(registry.connections.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_read_cancellation_releases_the_last_connection() {
    let root = tempfile::tempdir().unwrap();
    let registry = cancellation_registry(root.path(), 10_000);
    registry.discover("fixture").await.unwrap();
    let mut calls = tokio::task::JoinSet::new();
    for index in 0..8 {
        let owner = registry.clone();
        calls.spawn(async move { owner.request("fixture", delayed_read(&format!("read-{index}"))).await });
    }
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if (0..8).all(|index| registry.receipt(&format!("read-{index}"))
                .is_ok_and(|receipt| receipt.status == "dispatching")) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }).await.unwrap();
    calls.abort_all();
    while let Some(call) = calls.join_next().await {
        assert!(call.unwrap_err().is_cancelled());
    }
    for index in 0..8 {
        assert_eq!(registry.receipt(&format!("read-{index}")).unwrap().status, "failed");
    }
    assert!(registry.connections.lock().unwrap().is_empty());
}

#[tokio::test]
async fn interrupted_writes_and_task_capable_calls_remain_unknown() {
    for (read_only, task_support) in [(None, "forbidden"), (Some(false), "forbidden"), (Some(true), "required")] {
        let root = tempfile::tempdir().unwrap();
        let registry = cancellation_registry(root.path(), 10_000);
        let catalog = root.path().join("catalog.json");
        std::fs::write(&catalog, json!([{
            "name":"echo", "inputSchema":{"type":"object"},
            "annotations":{"readOnlyHint":read_only},
            "execution":{"taskSupport":task_support}
        }]).to_string()).unwrap();
        let mut config = registry.servers().unwrap().remove(0);
        config.args.extend(["--catalog".into(), catalog.to_string_lossy().into()]);
        registry.save_server(config).unwrap();
        let mut request = delayed_read("uncertain-call");
        request.params.insert("readOnlyHint".into(), json!(true));
        interrupt_read(&registry, request.clone()).await;
        let receipt = registry.receipt(&request.invocation_id).unwrap();
        assert_eq!(receipt.status, "unknown");
        assert_eq!(registry.connections.lock().unwrap().len(), 1);
        let connection_id = registry.connections.lock().unwrap()["fixture"].1.connection_id.clone();
        assert_eq!(registry.store.invocation(&request.invocation_id).unwrap().dispatch_connection_id,
            Some(connection_id.clone()));
        assert_eq!(registry.request("fixture", request).await.unwrap(), receipt);
        assert_eq!(registry.connections.lock().unwrap()["fixture"].1.connection_id, connection_id);
        assert!(registry.connections.lock().unwrap()["fixture"].1.alive());
        registry.close().await;
    }
}

#[tokio::test]
async fn old_unknown_and_late_lease_do_not_hold_a_replacement_connection() {
    let root = tempfile::tempdir().unwrap();
    let registry = cancellation_registry(root.path(), 10_000);
    let config = registry.servers().unwrap().remove(0);
    let old = registry.connection(&config).await.unwrap();
    let request = McpRequest {
        invocation_id: "disconnected-write".into(), method: "tools/call".into(),
        params: json!({"name":"disconnect"}).as_object().unwrap().clone().into_iter().collect(),
        ..Default::default()
    };
    let receipt = registry.request("fixture", request.clone()).await.unwrap();
    assert_eq!(receipt.status, "unknown");
    assert!(!old.alive());

    let replacement = registry.connection(&config).await.unwrap();
    assert_ne!(old.connection_id, replacement.connection_id);
    drop(old);
    assert_eq!(registry.connections.lock().unwrap()["fixture"].1.connection_id,
        replacement.connection_id);
    let result = replacement.rpc("resources/read", json!({"uri":"fixture://paper"}), None).await.unwrap();
    assert_eq!(result["contents"][0]["text"], "Research resource");
    registry.release_idle_connection("fixture", replacement).await.unwrap();
    assert!(registry.connections.lock().unwrap().is_empty());
    assert_eq!(registry.request("fixture", request).await.unwrap(), receipt);
    assert!(registry.connections.lock().unwrap().is_empty());
    let state: Value = serde_json::from_slice(&std::fs::read(root.path().join("peer/state.json")).unwrap()).unwrap();
    assert_eq!(state["count"], 1);
}

#[tokio::test]
async fn disabling_keeps_an_accepted_connection_until_its_request_finishes() {
    let root = tempfile::tempdir().unwrap();
    let registry = cancellation_registry(root.path(), 10_000);
    let config = registry.servers().unwrap().remove(0);
    let connection = registry.connection(&config).await.unwrap();
    assert!(registry.receipts(Some("fixture"), 10).unwrap().is_empty());
    let mut disabled = config.clone();
    disabled.enabled = false;
    registry.save_server(disabled).unwrap();
    registry.close_disabled_idle("fixture").await.unwrap();
    assert_eq!(registry.connections.lock().unwrap()["fixture"].1.connection_id,
        connection.connection_id);
    assert!(connection.alive());

    let request = McpRequest {
        invocation_id: "accepted-before-disable".into(), method: "resources/read".into(),
        params: json!({"uri":"fixture://paper"}).as_object().unwrap().clone().into_iter().collect(),
        ..Default::default()
    };
    let receipt = registry.request_on("fixture", request, &config, &connection, None).await.unwrap();
    assert_eq!(receipt.status, "completed");
    assert_eq!(receipt.result.as_ref().unwrap()["contents"][0]["text"], "Research resource");
    registry.release_idle_connection("fixture", connection).await.unwrap();
    assert!(registry.connections.lock().unwrap().is_empty());
    assert!(!registry.servers().unwrap()[0].enabled);
    assert_eq!(registry.receipt("accepted-before-disable").unwrap(), receipt);
}

#[tokio::test]
async fn credential_change_cannot_replace_a_live_connection_with_an_unknown_write() {
    let root = tempfile::tempdir().unwrap();
    let principal = Arc::new(Mutex::new("original-principal".to_owned()));
    let selected = principal.clone();
    let mut registry = cancellation_registry(root.path(), 10_000);
    Arc::get_mut(&mut registry).unwrap().resolver = Arc::new(move |_| Ok(selected.lock().unwrap().clone()));
    let catalog = root.path().join("catalog.json");
    std::fs::write(&catalog, json!([{
        "name":"echo", "inputSchema":{"type":"object"},
        "annotations":{"readOnlyHint":false}, "execution":{"taskSupport":"forbidden"}
    }]).to_string()).unwrap();
    let mut config = registry.servers().unwrap().remove(0);
    config.args.extend(["--catalog".into(), catalog.to_string_lossy().into()]);
    config.env_refs.insert("FIXTURE_SECRET".into(), McpSecretRef {
        reference: "connection:fixture".into(), prefix: String::new(),
    });
    registry.save_server(config.clone()).unwrap();
    let request = delayed_read("live-unknown-write");
    interrupt_read(&registry, request.clone()).await;
    let receipt = registry.receipt(&request.invocation_id).unwrap();
    assert_eq!(receipt.status, "unknown");
    let connection_id = registry.connections.lock().unwrap()["fixture"].1.connection_id.clone();

    *principal.lock().unwrap() = "replacement-principal".into();
    assert!(matches!(registry.connection(&config).await, Err(McpError::Conflict(_))));
    assert_eq!(registry.connections.lock().unwrap()["fixture"].1.connection_id, connection_id);
    assert!(registry.connections.lock().unwrap()["fixture"].1.alive());
    assert_eq!(registry.request("fixture", request).await.unwrap(), receipt);
    registry.close().await;
}

#[tokio::test]
async fn read_timeout_releases_connection_without_replaying_the_call() {
    let root = tempfile::tempdir().unwrap();
    let registry = cancellation_registry(root.path(), 400);
    let request = delayed_read("timed-out-read");
    let receipt = registry.request("fixture", request.clone()).await.unwrap();
    assert_eq!(receipt.status, "failed");
    assert!(receipt.error.as_ref().unwrap().message.contains("timed out"));
    assert!(registry.connections.lock().unwrap().is_empty());
    assert_eq!(registry.request("fixture", request).await.unwrap(), receipt);
    let state: Value = serde_json::from_slice(&std::fs::read(root.path().join("peer/state.json")).unwrap()).unwrap();
    assert_eq!(state["count"], 1);
}

#[tokio::test]
async fn completed_invocations_release_locks_while_concurrent_replays_stay_serialized() {
    let root = tempfile::tempdir().unwrap();
    let registry = Arc::new(McpRegistry::open(root.path().join("mcp.sqlite"), root.path(),
        Arc::new(|_| Ok("unused".into()))).unwrap());
    registry.save_server(McpServerConfig {
        server_id: "fixture".into(),
        command: Some(test_python()),
        args: vec![format!("{}/tests/fixtures/server.py", env!("CARGO_MANIFEST_DIR")),
            "--state".into(), root.path().join("peer").to_string_lossy().into()],
        timeout_ms: 3000,
        ..Default::default()
    }).unwrap();
    let request = McpRequest {
        invocation_id: "shared".into(), method: "tools/call".into(),
        params: json!({"name":"echo","arguments":{"delay_seconds":0.05}})
            .as_object().unwrap().clone().into_iter().collect(),
        run_id: None, tool_call_id: None,
    };
    let mut requests = tokio::task::JoinSet::new();
    for _ in 0..16 {
        let registry = registry.clone();
        let request = request.clone();
        requests.spawn(async move { registry.request("fixture", request).await.unwrap() });
    }
    let first = requests.join_next().await.unwrap().unwrap();
    while let Some(response) = requests.join_next().await {
        assert_eq!(response.unwrap(), first);
    }
    assert_eq!(registry.request("fixture", request).await.unwrap(), first);
    let held = registry.invocation_lock("held").unwrap();
    let guard = held.lock().await;
    let waiting = registry.invocation_lock("held").unwrap();
    let mut queued = Box::pin(waiting.clone().lock_owned());
    assert!(tokio::time::timeout(std::time::Duration::from_millis(5), &mut queued).await.is_err());
    for index in 0..32 {
        registry.request("fixture", McpRequest {
            invocation_id: format!("completed-{index}"), method: "tools/call".into(),
            params: json!({"name":"echo"}).as_object().unwrap().clone().into_iter().collect(),
            run_id: None, tool_call_id: None,
        }).await.unwrap();
    }
    let same = registry.invocation_lock("held").unwrap();
    assert!(Arc::ptr_eq(&same, &held));
    drop(guard);
    let queued = tokio::time::timeout(std::time::Duration::from_secs(1), queued).await.unwrap();
    assert!(same.try_lock().is_err());
    drop(queued);
    let retained = registry.invocations.lock().unwrap().len();
    registry.close().await;
    let state: Value = serde_json::from_slice(&std::fs::read(root.path().join("peer/state.json")).unwrap()).unwrap();
    assert_eq!(state["count"], 33);
    assert_eq!(registry.receipt("shared").unwrap(), first);
    assert_eq!(retained, 1);
}
