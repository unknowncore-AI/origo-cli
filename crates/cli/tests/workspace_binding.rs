#![cfg(target_os = "linux")]

use serde_json::{json, Value};
use std::{fs, os::unix::fs::symlink, path::Path, process::Command};

fn install(home: &Path) {
    let root = home.join("share/origo-cli");
    fs::create_dir_all(root.join("bin")).unwrap();
    let target = root.join("bin/origo");
    let program = env!("CARGO_BIN_EXE_origo");
    if fs::hard_link(program, &target).is_err() {
        fs::copy(program, target).unwrap();
    }
}

fn stopped(data: &Path, instance: &str) {
    let service = data.join("service");
    let workspace = data.join("workspace");
    let id = uuid::Uuid::new_v4().to_string();
    fs::create_dir_all(&service).unwrap();
    fs::create_dir_all(workspace.join("System/state")).unwrap();
    fs::write(workspace.join("System/state/workspace.owner"), &id).unwrap();
    fs::write(
        service.join("config.json"),
        json!({
            "instance_id": instance, "data_dir": data, "workspace": workspace,
            "workspace_identity": id, "host_binary": data.join("no-host"),
            "python": data.join("no-python"), "python_paths": [], "host_port": 0,
            "research_port": 0, "startup_timeout_secs": 60
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        service.join("receipt.json"),
        json!({
            "instance_id": instance, "state": "stopped", "data_dir": data,
            "workspace_root": workspace, "processes": []
        })
        .to_string(),
    )
    .unwrap();
}

fn service(home: &Path, data: &Path, args: &[&str], succeeds: bool) -> Value {
    let output = Command::new(home.join("share/origo-cli/bin/origo"))
        .env_clear()
        .env("HOME", home)
        .env("ORIGO_DATA_DIR", data)
        .current_dir(home)
        .arg("service")
        .args(args)
        .arg("--json")
        .output()
        .unwrap();
    assert_eq!(output.status.success(), succeeds, "{output:?}");
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn an_installed_client_remembers_each_workspace_across_upgrade_and_remount() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let disk = home.join("disk");
    let root = disk.join("data");
    let alias = home.join("link");
    install(home);
    stopped(&root, "first");
    symlink(&disk, &alias).unwrap();
    symlink(home, home.join("mounted")).unwrap();
    assert_eq!(
        service(home, &alias.join("data"), &["status"], true)["instance_id"],
        "first"
    );
    fs::rename(home.join("share/origo-cli"), home.join("previous")).unwrap();
    install(home);
    fs::rename(&disk, home.join("offline")).unwrap();
    for path in [
        &root,
        &alias.join("data"),
        &disk.join("missing/../data"),
        &home.join("missing/../mounted/disk/data"),
    ] {
        let reply = service(home, path, &["up", "--host-binary", "./no-host"], false);
        assert_eq!(reply["state"], "unknown");
        assert!(!disk.exists());
    }
    stopped(&root, "replacement");
    for action in ["status", "down", "up"] {
        let reply = service(home, &root, &[action], false);
        assert!(reply["instance_id"].is_null());
        assert_eq!(reply["state"], "unknown");
    }
    fs::rename(&disk, home.join("second")).unwrap();
    fs::rename(home.join("offline"), &disk).unwrap();
    assert_eq!(
        service(home, &root, &["status"], true)["instance_id"],
        "first"
    );
    let other = home.join("second/data");
    assert_eq!(
        service(home, &other, &["status"], true)["instance_id"],
        "replacement"
    );
}

#[test]
fn relocation_keeps_both_paths_with_the_original_workspace() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let source = home.join("source");
    let dest = home.join("new");
    install(home);
    stopped(&source, "original");
    for lock in ["owner.lock", "operation.lock"] {
        fs::write(source.join("service").join(lock), []).unwrap();
    }
    service(home, &source, &["status"], true);
    service(
        home,
        &source,
        &["relocate-state", "--destination", dest.to_str().unwrap()],
        true,
    );
    for path in [&source, &dest] {
        assert_eq!(
            service(home, path, &["status"], true)["instance_id"],
            "original"
        );
    }
    fs::rename(&dest, home.join("offline")).unwrap();
    for path in [&source, &dest] {
        service(home, path, &["up", "--host-binary", "./no-host"], false);
        assert!(!dest.exists());
    }
}
