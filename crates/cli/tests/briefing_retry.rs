use aros_execution::LocalExecutor;
use aros_harness::Harness;
use aros_host::Host;
use aros_protocol::ResearchModelDefaults;
use axum::{
    extract::Request,
    http::{Method, StatusCode},
    middleware::{from_fn, Next},
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use serde_json::{json, Value};
use std::{
    fs,
    path::Path,
    process::Command,
    sync::{Arc, Mutex, OnceLock},
};

fn service(root: &Path, on_create: impl Fn() + Clone + Send + Sync + 'static) -> Router {
    let executor =
        Arc::new(LocalExecutor::open(root.join("workspace"), root.join("state")).unwrap());
    let harness = Harness::open(root.join("runs.sqlite"), executor.clone()).unwrap();
    let host = Host::new(harness, executor);
    let accepted = Arc::new(OnceLock::<Value>::new());
    let create = move |Json(body): Json<Value>| async move {
        if body["command_id"] != "trial" || body != *accepted.get_or_init(|| body.clone()) {
            return (StatusCode::CONFLICT, "changed session request").into_response();
        }
        on_create();
        Json(json!({"id":"study", "working_directory":"study"})).into_response()
    };
    Router::new()
        .route("/v1/research/sessions", post(create))
        .route(
            "/v1/research/model-defaults",
            get(|| async {
                Json(ResearchModelDefaults {
                    revision: 1,
                    ..Default::default()
                })
            }),
        )
        .fallback_service(host.router())
}

async fn client(
    app: Router,
) -> (
    impl Fn(&Path) -> Result<Value, String>,
    impl std::future::Future<Output = ()>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = stopped.await;
            })
            .await
            .unwrap()
    });
    let cli = option_env!("CARGO_BIN_EXE_origo")
        .or(option_env!("CARGO_BIN_EXE_aros"))
        .unwrap();
    let submit = move |dir: &Path| {
        let output = Command::new(cli)
            .env_clear()
            .current_dir(dir)
            .args(["--host", &url, "session", "create", "Compare"])
            .args(["--command-id", "trial", "--briefing", "./inputs", "--json"])
            .output()
            .unwrap();
        if !output.status.success() {
            return Err(String::from_utf8_lossy(&output.stderr).into_owned());
        }
        Ok(serde_json::from_slice::<Value>(&output.stdout).unwrap()["id"].clone())
    };
    (submit, async move {
        stop.send(()).unwrap();
        server.await.unwrap();
    })
}

#[derive(Default)]
struct Uploads {
    attempts: usize,
    writes: usize,
    full: bool,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retry_briefing_preserves_uploaded_and_edited_files() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let target = root.join("workspace/study/briefing");
    fs::create_dir_all(&target).unwrap();
    let uploads = Arc::new(Mutex::new(Uploads::default()));
    let state = uploads.clone();
    let interrupt = from_fn(move |request: Request, next: Next| {
        let state = state.clone();
        async move {
            if request.method() != Method::PUT {
                return next.run(request).await;
            }
            {
                let mut state = state.lock().unwrap();
                state.attempts += 1;
                if state.attempts == 2 {
                    return StatusCode::SERVICE_UNAVAILABLE.into_response();
                }
                if state.full {
                    let error = json!({"code":"storage_limit_reached", "message":"storage full"});
                    return (StatusCode::CONFLICT, Json(error)).into_response();
                }
            }
            let response = next.run(request).await;
            if response.status().is_success() {
                state.lock().unwrap().writes += 1;
            }
            response
        }
    });
    let (submit, close) = client(service(root, || {}).layer(interrupt)).await;
    let a = root.join("a");
    let b = root.join("b");
    let original = b"raw\x00\xff";
    let second = b"two\r\n";
    for dir in [&a, &b] {
        fs::create_dir_all(dir.join("inputs")).unwrap();
        fs::write(dir.join("inputs/first.bin"), original).unwrap();
        fs::write(dir.join("inputs/second.bin"), second).unwrap();
    }
    let first = target.join("first.bin");
    let last = target.join("second.bin");
    let error = submit(&a).unwrap_err();
    assert!(
        error.contains("503") && error.contains("second.bin"),
        "{error}"
    );
    assert_eq!(fs::read(&first).unwrap(), original);
    assert!(!last.exists());

    fs::write(b.join("inputs/first.bin"), b"raw\x00\xfe").unwrap();
    let changed = submit(&b);
    assert_eq!(fs::read(&first).unwrap(), original);
    let error = changed.unwrap_err();
    assert!(error.contains("changed session request"), "{error}");
    assert_eq!(uploads.lock().unwrap().attempts, 2);

    fs::write(b.join("inputs/first.bin"), original).unwrap();
    assert_eq!(submit(&b).unwrap(), "study");
    assert_eq!(fs::read(&first).unwrap(), original);
    assert_eq!(fs::read(&last).unwrap(), second);
    assert_eq!(uploads.lock().unwrap().writes, 2);

    uploads.lock().unwrap().full = true;
    let error = submit(&a).unwrap_err();
    assert!(error.contains("storage full"), "{error}");
    uploads.lock().unwrap().full = false;

    fs::write(&first, b"edit!").unwrap();
    let edited = submit(&a);
    assert_eq!(fs::read(&first).unwrap(), b"edit!");
    let error = edited.unwrap_err();
    assert!(error.contains("first.bin"), "{error}");

    fs::remove_file(&first).unwrap();
    assert_eq!(submit(&a).unwrap(), "study");
    assert_eq!(fs::read(&first).unwrap(), original);
    assert_eq!(fs::read(&last).unwrap(), second);
    assert_eq!(uploads.lock().unwrap().writes, 3);
    close.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replacing_input_after_create_does_not_publish_different_bytes() {
    for existing in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let source = root.join("inputs/data.bin");
        let target = root.join("workspace/study/briefing/data.bin");
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&source, b"source").unwrap();
        if existing {
            fs::write(&target, b"edited").unwrap();
        }
        let (submit, close) = client(service(root, move || {
            fs::write(&source, b"change").unwrap()
        }))
        .await;
        let error = submit(root).unwrap_err();
        assert!(error.contains("data.bin"), "{error}");
        close.await;
        if existing {
            assert_eq!(fs::read(&target).unwrap(), b"edited");
        } else {
            assert!(!target.exists());
        }
    }
}
