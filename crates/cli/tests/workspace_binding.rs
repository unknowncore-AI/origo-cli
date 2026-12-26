#![cfg(target_os = "linux")]

use serde_json::{json, Value};
use std::{fs, os::unix::fs::symlink, path::Path, process::Command};

fn installed_home() -> tempfile::TempDir {
    // Keep the executable on its own filesystem so parallel starts can use hard links.
    let home = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    install(home.path());
    home
}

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
fn status_distinguishes_no_record_from_a_detached_workspace() {
    let tmp = installed_home();
    let home = tmp.path();
    let state = home.join("state");
    let status = || {
        let result = Command::new(home.join("share/origo-cli/bin/origo"))
            .env_clear()
            .env("HOME", home)
            .env("ORIGO_DATA_DIR", &state)
            .args(["service", "status"])
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        String::from_utf8(result.stdout).unwrap()
    };
    assert!(status().contains("No managed instance recorded"));
    assert!(!state.exists());
    stopped(&state, "original");
    assert!(status().contains("Instance: original"));
    fs::rename(state.join("workspace"), home.join("detached")).unwrap();
    assert!(status().contains("Cannot access the saved workspace"));
    assert!(!state.join("workspace").exists());
}

#[test]
fn invalid_xdg_does_not_switch_research_directories_with_the_shell() {
    let tmp = installed_home();
    let home = tmp.path();
    let default = home.join(".local/state/origo-cli");
    stopped(&default, "default");
    let mut command = Command::new(home.join("share/origo-cli/bin/origo"));
    command
        .env_clear()
        .env("HOME", home)
        .args(["service", "status", "--json"]);
    let check = |command: &mut Command, expected: &str| {
        let output = command.output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let data: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(data["instance_id"], expected);
    };
    let project = home.join("project");
    fs::create_dir(&project).unwrap();
    for cwd in [home, project.as_path()] {
        for xdg in ["", "relative"] {
            check(
                command.current_dir(cwd).env("XDG_STATE_HOME", xdg),
                "default",
            );
        }
    }
    let legacy = project.join("relative/origo-cli");
    stopped(&legacy, "earlier");
    let error = command.output().unwrap();
    assert!(!error.status.success());
    let message = String::from_utf8(error.stderr).unwrap();
    assert!(message.contains(legacy.to_str().unwrap()), "{message}");
    assert!(message.contains("--data-dir"), "{message}");
    check(
        command.env("ORIGO_DATA_DIR", "relative/origo-cli"),
        "earlier",
    );
    check(
        command
            .env_remove("ORIGO_DATA_DIR")
            .env("XDG_STATE_HOME", project.join("relative")),
        "earlier",
    );
    symlink(home.join(".local/state"), project.join("alias")).unwrap();
    check(command.env("XDG_STATE_HOME", "alias"), "default");
}

#[test]
fn an_installed_client_remembers_each_workspace_across_upgrade_and_remount() {
    let tmp = installed_home();
    let home = tmp.path();
    let disk = home.join("disk");
    let root = disk.join("data");
    let alias = home.join("link");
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
    let tmp = installed_home();
    let home = tmp.path();
    let source = home.join("source");
    let dest = home.join("new");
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

#[test]
fn local_service_commands_reject_a_remote_target() {
    let host = "http://127.0.0.1:1";
    let tmp = tempfile::tempdir().unwrap();
    let run = |args: &[&str], from_env: bool, expected: &str| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_origo"));
        cmd.env_remove("ORIGO_HOST").arg("--data-dir").arg(tmp.path());
        if from_env {
            cmd.env("ORIGO_HOST", host);
        }
        let result = cmd.args(args).output().unwrap();
        assert!(!result.status.success(), "{result:?}");
        assert!(String::from_utf8_lossy(&result.stderr).contains(expected), "{result:?}");
    };
    run(&["--host", host, "service", "down"], false, "--host");
    run(&["service", "status", "--host", host], false, "--host");
    run(&["service", "up"], true, "ORIGO_HOST");
    run(&["--project-owner", "lab", "--shared-project", "one", "service", "down"], false, "shared-project");
    run(&["--host", host, "update"], false, "--host");
    assert!(tmp.path().read_dir().unwrap().next().is_none());
}
