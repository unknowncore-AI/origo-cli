use super::*;
use crate::{ConnectionTransport, ExecutorOptions, ManagedSsh, UserConnectionOptions};
use aros_protocol::{ExecutionReceipt, ExecutionStatus};

#[test]
fn legacy_host_memory_is_not_projected_as_remote_capacity() {
    let root = tempfile::tempdir().unwrap();
    let owner = LocalExecutor::open_with_options(
        root.path().join("workspace"),
        root.path().join("state"),
        ExecutorOptions {
            user_connections: Some(UserConnectionOptions {
                backend_id: "unused".into(),
                image: "unused".into(),
                adapters: Vec::new(),
                adapter_catalog: None,
                memory_bytes: 1024 * 1024 * 1024,
                cpu_cores: 1.0,
            }),
            ..Default::default()
        },
    )
    .unwrap();
    owner
        .save_compute_target(
            ComputeTargetWrite {
                target_id: "cluster".into(),
                label: "Research server".into(),
                host: "unused.invalid".into(),
                username: "researcher".into(),
                workspace_root: "/research".into(),
                credential_ref: "secret:ssh".into(),
                ..Default::default()
            },
            "fixture-key",
        )
        .unwrap();
    let file = root.path().join("state/compute-targets.json");
    let mut saved: serde_json::Value = storage::read_json(&file).unwrap();
    let timestamp = "2026-11-26T12:00:00Z";
    saved["cluster"]["observation"] = serde_json::json!({
        "observed_at": timestamp, "state": "available", "detail": null,
        "logical_cpus": 128, "memory_bytes": 1024_u64 * 1024 * 1024 * 1024,
    });
    storage::write_json(&file, &saved).unwrap();
    let view = owner.compute_target("cluster").unwrap();
    assert_eq!(view.state, ComputeTargetState::Available);
    assert_eq!(view.observed_at.as_deref(), Some(timestamp));
    assert_eq!(view.logical_cpus, Some(128));
    assert_eq!(view.cpu_cores, None);
    assert_eq!(view.memory_bytes, None);
    let entry = owner
        .stored_compute_targets()
        .unwrap()
        .remove("cluster")
        .unwrap();
    assert_eq!(owner.compute_target_view(entry, 3).active_jobs, 3);

    saved["cluster"]["observation"]["cpu_cores"] = serde_json::json!(0.5);
    saved["cluster"]["observation"]["memory_limit_bytes"] = serde_json::json!(128 * 1024 * 1024);
    storage::write_json(&file, &saved).unwrap();
    let view = owner.compute_target("cluster").unwrap();
    assert_eq!(view.memory_bytes, Some(128 * 1024 * 1024));
    assert_eq!(view.cpu_cores, Some(0.5));
    assert_eq!(view.state, ComputeTargetState::Available);
    assert_eq!(view.observed_at.as_deref(), Some(timestamp));
}

#[test]
fn target_job_count_retains_unknown_until_a_terminal_result() {
    let root = tempfile::tempdir().unwrap();
    let owner =
        LocalExecutor::open(root.path().join("workspace"), root.path().join("state")).unwrap();
    let backend = BackendConfig::Ssh {
        backend_id: "cluster".into(),
        target: "unused.invalid".into(),
        workspace_root: "/research".into(),
        state_root: "/state".into(),
        program: "unused".into(),
        options: Vec::new(),
        python: "python3".into(),
        max_concurrent: 4,
        managed: Some(ManagedSsh {
            transport: ConnectionTransport {
                engine: "unused".into(),
                endpoint: String::new(),
                container_id: "original-transport".into(),
            },
            username: "researcher".into(),
            port: 22,
            authentication: ComputeTargetAuthentication::PrivateKey,
            credential_file: root.path().join("unused-key"),
            known_hosts_file: "/connection/known_hosts".into(),
        }),
    };
    for (id, status) in [
        ("unreachable", ExecutionStatus::Unknown),
        ("running", ExecutionStatus::Running),
        ("completed", ExecutionStatus::Completed),
    ] {
        let request = ExecutionRequest {
            execution_id: id.into(),
            backend_id: Some("cluster".into()),
            ..Default::default()
        };
        let directory = owner.execution_dir(id).unwrap();
        fs::create_dir_all(&directory).unwrap();
        storage::write_json(&directory.join("request.json"), &request).unwrap();
        storage::write_json(&directory.join("backend.json"), &backend).unwrap();
        storage::write_json(
            &directory.join("receipt.json"),
            &ExecutionReceipt {
                execution_id: id.into(),
                status,
                ..Default::default()
            },
        )
        .unwrap();
        owner.index_request(&request).unwrap();
    }
    assert_eq!(owner.compute_job_counts().unwrap().get("cluster"), Some(&2));
    storage::write_json(
        &owner
            .execution_dir("unreachable")
            .unwrap()
            .join("receipt.json"),
        &ExecutionReceipt {
            execution_id: "unreachable".into(),
            status: ExecutionStatus::Completed,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(owner.compute_job_counts().unwrap().get("cluster"), Some(&1));
}

#[test]
fn clearing_a_credential_disables_future_use_and_preserves_original_bindings() {
    let root = tempfile::tempdir().unwrap();
    let options = ExecutorOptions {
        user_connections: Some(UserConnectionOptions {
            backend_id: "unused".into(),
            image: "unused".into(),
            adapters: Vec::new(),
            adapter_catalog: None,
            memory_bytes: 1024 * 1024 * 1024,
            cpu_cores: 1.0,
        }),
        ..Default::default()
    };
    let workspace = root.path().join("workspace");
    let state = root.path().join("state");
    let owner = LocalExecutor::open_with_options(&workspace, &state, options.clone()).unwrap();
    let target = ComputeTargetWrite {
        target_id: "cluster".into(),
        label: "Research server".into(),
        host: "unused.invalid".into(),
        username: "researcher".into(),
        workspace_root: "/research".into(),
        credential_ref: "secret:ssh".into(),
        ..Default::default()
    };
    owner.save_compute_target(target, "original-key").unwrap();
    let original = owner
        .stored_compute_targets()
        .unwrap()
        .remove("cluster")
        .unwrap();
    let original_key = original.credential_file.unwrap();
    let targets_file = state.join("compute-targets.json");
    let mut legacy: serde_json::Value = storage::read_json(&targets_file).unwrap();
    let entry = legacy["cluster"].as_object_mut().unwrap();
    let file = entry.remove("credential_file").unwrap();
    entry.insert("private_key_file".into(), file);
    storage::write_json(&targets_file, &legacy).unwrap();
    assert_eq!(
        owner
            .refresh_compute_credential("secret:unrelated", "")
            .unwrap(),
        0
    );
    assert_eq!(
        owner.refresh_compute_credential("secret:ssh", "").unwrap(),
        1
    );
    assert_eq!(
        owner.refresh_compute_credential("secret:ssh", " ").unwrap(),
        0
    );

    let reopened = LocalExecutor::open_with_options(&workspace, &state, options).unwrap();
    assert_eq!(
        reopened.compute_target("cluster").unwrap().state,
        ComputeTargetState::AuthenticationRequired
    );
    let checked = reopened.check_compute_target("cluster").unwrap();
    assert_eq!(checked.state, ComputeTargetState::AuthenticationRequired);
    assert!(checked.observed_at.is_none());
    assert!(reopened
        .configured_compute_backend("cluster")
        .unwrap_err()
        .to_string()
        .contains("no private key"));
    assert_eq!(fs::read_to_string(&original_key).unwrap(), "original-key");

    assert_eq!(
        reopened
            .refresh_compute_credential("secret:ssh", "replacement-key")
            .unwrap(),
        1
    );
    assert_eq!(
        reopened.compute_target("cluster").unwrap().state,
        ComputeTargetState::NotChecked
    );
    let replacement = reopened
        .stored_compute_targets()
        .unwrap()
        .remove("cluster")
        .unwrap();
    assert_ne!(replacement.binding_id, original.binding_id);
    assert_eq!(
        fs::read_to_string(replacement.credential_file.unwrap()).unwrap(),
        "replacement-key"
    );
    assert_eq!(fs::read_to_string(original_key).unwrap(), "original-key");
}
