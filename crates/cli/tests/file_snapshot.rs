use aros_execution::LocalExecutor;
use aros_harness::Harness;
use aros_host::Host;
use aros_protocol::{DirectoryListing, WorkspaceSnapshotRequest};
use std::{fs, process::Command, sync::Arc};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn published_outputs_use_the_snapshot_path_even_after_the_live_file_changes() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let workspace = root.join("workspace");
    let session = workspace.join("study");
    fs::create_dir_all(&session).unwrap();
    let name = "run #1 & 2.bin";
    let original = b"published\0\xff";
    fs::write(session.join(name), original).unwrap();
    let executor = Arc::new(LocalExecutor::open(&workspace, root.join("state")).unwrap());
    let snapshot = executor
        .snapshot(&WorkspaceSnapshotRequest {
            relative_path: "study".into(),
            ..Default::default()
        })
        .unwrap();
    let id = &snapshot.snapshot_id;
    fs::write(session.join(name), b"edited").unwrap();
    fs::write(workspace.join(name), b"different file at workspace root").unwrap();
    fs::write(workspace.join("later"), b"live only").unwrap();

    let harness = Harness::open(root.join("runs.sqlite"), executor.clone()).unwrap();
    let app = Host::new(harness, executor).router();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let cli = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_origo"))
            .env_clear()
            .current_dir(root)
            .args(["--host", &url, "files"])
            .args(args)
            .output()
            .unwrap()
    };
    let files = |args: &[&str]| {
        let output = cli(args);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    };

    let path = format!("study/{name}");
    assert_eq!(files(&["read", &path, "--raw"]), b"edited");
    files(&["download", &path, "copy"]);
    assert_eq!(fs::read(root.join("copy")).unwrap(), b"edited");
    let listing: DirectoryListing =
        serde_json::from_slice(&files(&["list", "--snapshot-id", id])).unwrap();
    assert_eq!(listing.entries.len(), 1);
    assert_eq!(listing.entries[0].path, name);
    assert_eq!(
        files(&[
            "read",
            name,
            "--snapshot-id",
            id,
            "--raw",
            "--offset",
            "9",
            "--max-bytes",
            "2"
        ]),
        b"\0\xff"
    );
    files(&["download", "--snapshot-id", id, name, "copy"]);
    assert_eq!(fs::read(root.join("copy")).unwrap(), original);
    let link = String::from_utf8(files(&["url", name, "--snapshot-id", id, "--download"])).unwrap();
    assert!(link.starts_with(&format!("{url}/")));
    let body = reqwest::Client::builder()
        .no_proxy()
        .build()
        .unwrap()
        .get(link.trim())
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    assert_eq!(body.as_ref(), original);
    assert!(!cli(&["download", "later", "copy", "--snapshot-id", id])
        .status
        .success());
    assert_eq!(fs::read(root.join("copy")).unwrap(), original);
    server.abort();
}
