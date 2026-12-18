use crate::{error::execution_blocking, error::ApiError, Host};
use aros_execution::{
    product_worker_module, BackendConfig, ExecutionError, LocalExecutor, PdfRendererConfig,
};
use aros_protocol::{EnvironmentPrepareRequest, ExecutionReceipt, ExecutionRequest};
use axum::{extract::State, Json};
use std::{
    path::{Component, Path, PathBuf},
    sync::Arc,
};

pub(crate) struct Preparer {
    executor: Arc<LocalExecutor>,
}

impl Host {
    pub fn with_environment_preparer(mut self, python: PdfRendererConfig) -> std::io::Result<Self> {
        self.executor
            .bind_product_python(python)
            .map_err(std::io::Error::other)?;
        let preparer = Arc::new(Preparer {
            executor: self.executor.clone(),
        });
        let shared = preparer.clone();
        self.harness
            .bind_environment_preparer(Arc::new(move |request| shared.execution(request, true)))
            .map_err(std::io::Error::other)?;
        self.environment_preparer = Some(preparer);
        Ok(self)
    }
}

fn invalid(message: &str) -> ExecutionError {
    std::io::Error::new(std::io::ErrorKind::InvalidInput, message).into()
}

pub(crate) fn workspace_path(root: &Path, text: &str) -> aros_execution::Result<PathBuf> {
    let input = Path::new(text);
    let relative = if input.is_absolute() {
        input
            .strip_prefix(root)
            .map_err(|_| invalid("environment path leaves this workspace"))?
    } else {
        input
    };
    let mut resolved = root.to_path_buf();
    for component in relative.components() {
        match component {
            Component::CurDir => continue,
            Component::Normal(name) => resolved.push(name),
            _ => {
                return Err(invalid(
                    "environment paths must remain inside this workspace",
                ))
            }
        }
        if resolved.symlink_metadata().is_ok() {
            resolved = std::fs::canonicalize(&resolved)?;
            if !resolved.starts_with(root) {
                return Err(invalid("environment path leaves this workspace"));
            }
        }
    }
    Ok(resolved)
}

impl Preparer {
    pub(crate) fn available(&self) -> bool {
        matches!(
            self.executor.selected_backend(&ExecutionRequest::default()),
            Ok(BackendConfig::Local { .. } | BackendConfig::Container { .. })
        ) && self
            .executor
            .product_python(&ExecutionRequest::default())
            .is_ok()
    }

    fn execution(
        &self,
        request: EnvironmentPrepareRequest,
        reference_output: bool,
    ) -> aros_execution::Result<ExecutionRequest> {
        let previous = match self.executor.execution_request(&request.execution_id) {
            Ok(previous) => Some(previous),
            Err(ExecutionError::NotFound(_)) => None,
            Err(error) => return Err(error),
        };
        let previous_body = previous.as_ref().map(preparation_body).transpose()?;
        let root = self.executor.workspace().root();
        if request.id.trim().is_empty() || request.version.trim().is_empty() {
            return Err(invalid("environment id and version are required"));
        }
        let destination = workspace_path(root, &request.destination)?;
        if destination == root {
            return Err(invalid(
                "environment destination must be a new workspace directory",
            ));
        }
        let mut body = if let Some(toolchain) = request.toolchain {
            if !Path::new(&toolchain.root).is_absolute() {
                return Err(invalid(
                    "toolchain root must be an absolute installed directory",
                ));
            }
            if request.base_python.is_some()
                || request.shared_base.is_some()
                || !request.requirements.is_empty()
                || !request.requirements_files.is_empty()
                || request.no_index
                || !request.find_links.is_empty()
                || request.preset.is_some()
                || request.cache_dir.is_some()
            {
                return Err(invalid(
                    "toolchain preparation cannot include Python environment options",
                ));
            }
            let mut body = serde_json::to_value(toolchain)?;
            body["kind"] = "toolchain".into();
            body["id"] = request.id.into();
            body["version"] = request.version.into();
            body["destination"] = destination.to_string_lossy().into_owned().into();
            body
        } else {
            if request.preset.as_deref() == Some("research-tex") && request.base_python.is_some() {
                return Err(invalid(
                    "research-tex does not use a Python base interpreter",
                ));
            }
            let requirements_files: Vec<String> = request
                .requirements_files
                .iter()
                .map(|path| {
                    workspace_path(root, path).map(|path| path.to_string_lossy().into_owned())
                })
                .collect::<aros_execution::Result<_>>()?;
            let mut body = serde_json::json!({
                "id": request.id, "version": request.version, "destination": destination,
                "requirements": request.requirements, "requirements_files": requirements_files,
                "no_index": request.no_index, "find_links": request.find_links,
                "cache_dir": match request.cache_dir {
                    Some(path) => workspace_path(root, &path)?,
                    None => root.join("System/cache/environments"),
                },
            });
            if request.preset.as_deref() != Some("research-tex") {
                body["base_python"] = request
                    .base_python
                    .or_else(|| {
                        previous_body
                            .as_ref()?
                            .get("base_python")?
                            .as_str()
                            .map(str::to_owned)
                    })
                    .map(Ok)
                    .unwrap_or_else(|| {
                        self.executor
                            .product_python(&ExecutionRequest::default())
                            .map(|runtime| runtime.python.to_string_lossy().into_owned())
                    })?
                    .into();
            }
            if let Some(preset) = request.preset {
                body["preset"] = preset.into();
                body["software_dir"] = root
                    .join("System/software")
                    .to_string_lossy()
                    .into_owned()
                    .into();
            }
            if let Some(base) = request.shared_base {
                body["shared_base"] = serde_json::to_value(base)?;
            }
            body
        };
        if let Some(previous) = &previous_body {
            for field in ["backend_id", "image_id"] {
                if let Some(value) = previous.get(field) {
                    body[field] = value.clone();
                }
            }
        } else {
            let mut selected = ExecutionRequest::default();
            self.executor.pin_container_image(&mut selected)?;
            let backend = self.executor.selected_backend(&selected)?;
            body["backend_id"] = backend.id().into();
            if let Some(image) = selected.container_image_id {
                body["image_id"] = image.into();
            }
        }
        let selection = ExecutionRequest {
            backend_id: body.get("backend_id").and_then(|value| value.as_str()).map(str::to_owned),
            ..Default::default()
        };
        let project = |value: &mut serde_json::Value| -> aros_execution::Result<()> {
            if let Some(path) = value.as_str().filter(|path| Path::new(path).is_absolute()) {
                *value = self.executor.product_worker_path(&selection, Path::new(path))?
                    .to_string_lossy().into_owned().into();
            }
            Ok(())
        };
        for field in ["destination", "cache_dir", "software_dir", "base_python", "root"] {
            if let Some(value) = body.get_mut(field) {
                project(value)?;
            }
        }
        for field in ["requirements_files", "find_links"] {
            if let Some(values) = body.get_mut(field).and_then(|value| value.as_array_mut()) {
                for value in values {
                    if field == "find_links" {
                        if let Some(mut url) = value.as_str()
                            .and_then(|value| reqwest::Url::parse(value).ok())
                            .filter(|url| url.scheme() == "file")
                        {
                            let path = url.to_file_path().map_err(|_| invalid("invalid local package URL"))?;
                            let target = self.executor.product_worker_path(&selection, &path)?;
                            if target != path {
                                url.set_host(None).map_err(|_| invalid("invalid local package URL"))?;
                                url.set_path(&target.to_string_lossy());
                                *value = url.to_string().into();
                            }
                            continue;
                        }
                    }
                    project(value)?;
                }
            }
        }
        if let Some(value) = body.pointer_mut("/shared_base/lock_path") {
            project(value)?;
        }
        if let Some(previous) = previous {
            if previous_body.as_ref() != Some(&body)
                || previous.timeout_ms != request.timeout_ms
                || previous.resources != request.resources
                || previous
                    .command
                    .iter()
                    .any(|argument| argument == "--reference-root")
                    != reference_output
            {
                return Err(ExecutionError::ExecutionConflict(request.execution_id));
            }
            return Ok(previous);
        }
        let mut execution =
            self.product_execution("aros_research.environments", request.execution_id, &body)?;
        execution.container_image_id = body.get("image_id").and_then(|value| value.as_str()).map(str::to_owned);
        if reference_output {
            execution.command.extend([
                "--reference-root".into(),
                self.executor.product_worker_path(&selection, root)?.to_string_lossy().into_owned(),
            ]);
        }
        execution.timeout_ms = request.timeout_ms;
        execution.resources = request.resources;
        Ok(execution)
    }

    pub(crate) fn product_execution(
        &self,
        module: &str,
        execution_id: String,
        body: &serde_json::Value,
    ) -> aros_execution::Result<ExecutionRequest> {
        let backend = self
            .executor
            .selected_backend(&ExecutionRequest::default())?;
        if !matches!(
            backend,
            BackendConfig::Local { .. } | BackendConfig::Container { .. }
        ) {
            return Err(ExecutionError::Unsupported(
                "product preparation requires a local or container backend with a declared product interpreter and workspace mapping",
            ));
        }
        self.executor.product_worker_request(
            module,
            ExecutionRequest {
                execution_id,
                stdin: Some(serde_json::to_string(&body)?),
                ..Default::default()
            },
        )
    }
}

fn preparation_body(request: &ExecutionRequest) -> aros_execution::Result<serde_json::Value> {
    if product_worker_module(request) != Some("aros_research.environments")
        && !request
            .command
            .windows(2)
            .any(|pair| pair == ["-m", "aros_research.environments"])
    {
        return Err(ExecutionError::ExecutionConflict(
            request.execution_id.clone(),
        ));
    }
    if let Some(body) = &request.stdin {
        return Ok(serde_json::from_str(body)?);
    }
    let path = request
        .command
        .windows(2)
        .find(|pair| pair[0] == "--request-file")
        .ok_or_else(|| ExecutionError::ExecutionConflict(request.execution_id.clone()))?;
    Ok(serde_json::from_slice(&std::fs::read(&path[1])?)?)
}

pub(crate) async fn prepare(
    State(host): State<Host>,
    Json(request): Json<EnvironmentPrepareRequest>,
) -> Result<Json<ExecutionReceipt>, ApiError> {
    let executor = host.executor.clone();
    let id = request.execution_id.clone();
    if execution_blocking(move || executor.receipt_snapshot(&id))
        .await?
        .is_none()
    {
    }
    let preparer = host.environment_preparer.ok_or_else(|| {
        ApiError::from(ExecutionError::Unsupported(
            "environment preparation requires an installed research interpreter",
        ))
    })?;
    execution_blocking(move || {
        let execution = preparer.execution(request, false)?;
        host.executor.start_background(execution)
    })
    .await
    .map(Json)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use aros_execution::{EnvironmentConfig, LocalExecutor};
    use aros_protocol::{ExecutionStatus, OutputStream, ToolchainPrepareSpec};
    use std::{collections::BTreeMap, time::Duration};

    #[tokio::test]
    async fn container_tag_preparation_pins_the_configured_engine_result_and_replays_it() {
        use aros_execution::{ExecutionPolicy, ExecutorOptions};
        use aros_harness::Harness;
        use axum::{body::{to_bytes, Body}, http::{Request, StatusCode}};
        use std::{fs, os::unix::fs::PermissionsExt};
        use tower::ServiceExt;

        let temporary = tempfile::tempdir().unwrap();
        let engine = temporary.path().join("container-engine");
        let calls = temporary.path().join("calls");
        let identity = temporary.path().join("image");
        let missing = temporary.path().join("missing");
        fs::write(&engine, format!(r#"#!/bin/sh
printf '%s\n' "$@" >> '{}'
if [ -e '{}' ]; then printf 'No such image\n' >&2; exit 1; fi
cat '{}'
"#, calls.display(), missing.display(), identity.display())).unwrap();
        fs::set_permissions(&engine, fs::Permissions::from_mode(0o700)).unwrap();
        let original = format!("sha256:{}", "a".repeat(64));
        fs::write(&identity, &original).unwrap();
        let executor = Arc::new(LocalExecutor::open_with_options(
            temporary.path().join("workspace"), temporary.path().join("state"),
            ExecutorOptions {
                policy: ExecutionPolicy { default_backend: "research".into(),
                    allowed_backends: Some(vec!["research".into()]), ..Default::default() },
                backends: vec![BackendConfig::Container { backend_id: "research".into(),
                    image: "research:installed".into(), engine: engine.to_string_lossy().into_owned(),
                    endpoint: "unix:///selected-engine.sock".into(), network: None, max_concurrent: 1 }],
                product_python: BTreeMap::from([("research".into(), PdfRendererConfig {
                    python: "/usr/bin/python3".into(), python_paths: vec![] })]),
                background_supervisor: Some(engine.clone()),
                ..Default::default()
            },
        ).unwrap());
        let preparer = Preparer { executor: executor.clone() };
        let harness = Harness::open(temporary.path().join("harness.sqlite"), executor.clone()).unwrap();
        let host = Host::new(harness, executor.clone());
        let request = EnvironmentPrepareRequest { execution_id: "prepare-tag".into(),
            id: "analysis".into(), version: "one".into(), destination: "System/env/analysis".into(),
            ..Default::default() };
        let execution = preparer.execution(request.clone(), true).unwrap();
        assert_eq!(execution.container_image_id.as_deref(), Some(original.as_str()));
        assert_eq!(preparation_body(&execution).unwrap()["image_id"], original);
        assert_eq!(fs::read_to_string(&calls).unwrap().lines().collect::<Vec<_>>(),
            vec!["--host", "unix:///selected-engine.sock", "image", "inspect", "--format", "{{.Id}}", "research:installed"]);
        for (id, terminal) in [("external-job", None), ("external-terminal", Some(Default::default()))] {
            let external = ExecutionRequest {
                execution_id: id.into(),
                command: vec!["true".into()],
                container_image_id: Some(format!("sha256:{}", "c".repeat(64))),
                ..Default::default()
            };
            let error = match crate::executions::bind_run(&host, external.clone(), terminal.clone()).await {
                Ok(prepared) => {
                    drop(prepared);
                    panic!("external request selected an unrelated container image");
                }
                Err(error) => error,
            };
            assert_eq!(error.0, StatusCode::BAD_REQUEST);
            assert_eq!(error.1.code, "invalid_request");
            assert!(error.1.message.contains("backend_id or environment_ref"));
            assert!(matches!(executor.execution_request(id), Err(ExecutionError::NotFound(_))));
            let (uri, body) = if let Some(size) = terminal {
                ("/v1/terminals", serde_json::to_vec(&aros_protocol::TerminalRequest { execution: external, size }).unwrap())
            } else {
                ("/v1/executions", serde_json::to_vec(&external).unwrap())
            };
            let response = host.clone().router().oneshot(Request::builder()
                .method("POST").uri(uri).header("content-type", "application/json")
                .body(Body::from(body)).unwrap()).await.unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            assert!(matches!(executor.execution_request(id), Err(ExecutionError::NotFound(_))));
        }
        let accepted = executor.prepare_start(execution.clone()).unwrap();
        let BackendConfig::Container { image, .. } = executor.execution_backend(&request.execution_id).unwrap() else { panic!() };
        assert_eq!(image, original);
        fs::write(&identity, format!("sha256:{}", "b".repeat(64))).unwrap();
        fs::write(&missing, "offline").unwrap();
        assert_eq!(preparer.execution(request.clone(), true).unwrap(), execution);
        assert_eq!(fs::read_to_string(&calls).unwrap().lines().count(), 7);
        let replay = host.clone().router().oneshot(Request::builder()
            .method("POST").uri("/v1/executions")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&execution).unwrap())).unwrap()).await.unwrap();
        assert_eq!(replay.status(), StatusCode::OK);
        let replay: ExecutionReceipt = serde_json::from_slice(&to_bytes(replay.into_body(), 65536).await.unwrap()).unwrap();
        assert_eq!(replay.execution_id, execution.execution_id);
        assert_eq!(fs::read_to_string(&calls).unwrap().lines().count(), 7);
        assert_eq!(executor.execution_request(&execution.execution_id).unwrap(), execution);
        let mut conflicting = execution.clone();
        conflicting.command = vec!["different-command".into()];
        let conflict = host.router().oneshot(Request::builder()
            .method("POST").uri("/v1/executions")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&conflicting).unwrap())).unwrap()).await.unwrap();
        assert_eq!(conflict.status(), StatusCode::CONFLICT);
        assert_eq!(executor.execution_request(&execution.execution_id).unwrap(), execution);
        let mut next = request.clone();
        next.execution_id = "next-preparation".into();
        let error = preparer.execution(next, true).unwrap_err().to_string();
        assert!(error.contains("research:installed") && error.contains("execution backend research"));
        drop(accepted);
        executor.cancel(&request.execution_id).unwrap();
        let local = ExecutionRequest { backend_id: Some("local".into()), ..Default::default() };
        assert!(executor.pin_container_image(&mut local.clone()).is_err());
        assert_eq!(fs::read_to_string(&calls).unwrap().lines().count(), 14);
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires an installed research Docker image and its declared Python"]
    fn container_preparations_register_original_materials_and_execute_once() {
        use aros_execution::{EnvironmentConfigExt, ExecutionPolicy, ExecutorOptions, FilesystemPolicy, ProcessNetwork};
        use std::{fs, os::unix::fs::PermissionsExt, process::Command};

        struct Containers(Arc<LocalExecutor>);
        impl Drop for Containers {
            fn drop(&mut self) {
                if let Ok(page) = self.0.list(None, 1000, None) {
                    let ids: Vec<_> = page.receipts.iter()
                        .filter_map(|receipt| receipt.backend_execution_id.as_ref()).collect();
                    if !ids.is_empty() {
                        let _ = Command::new("docker").args(["rm", "-f"]).args(ids).output();
                    }
                }
            }
        }

        let temporary = tempfile::tempdir().unwrap();
        let source = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../research/src").canonicalize().unwrap();
        let image = std::env::var("AROS_TEST_RESEARCH_IMAGE").unwrap();
        let python = std::env::var("AROS_TEST_CONTAINER_PYTHON").unwrap();
        let inspected = Command::new("docker").args(["image", "inspect", "--format", "{{.Id}}", &image]).output().unwrap();
        assert!(inspected.status.success(), "{}", String::from_utf8_lossy(&inspected.stderr));
        let image = String::from_utf8(inspected.stdout).unwrap().trim().to_owned();
        let executor = Arc::new(LocalExecutor::open_with_options(
            temporary.path().join("Research space"), temporary.path().join("state"),
            ExecutorOptions {
                policy: ExecutionPolicy {
                    default_backend: "research".into(), allowed_backends: Some(vec!["research".into()]),
                    filesystem: FilesystemPolicy::Restricted { read_only: vec![source.clone()], read_write: vec![] },
                    network: ProcessNetwork::Isolated,
                    ..Default::default()
                },
                backends: vec![BackendConfig::Container { backend_id: "research".into(), image,
                    network: None, engine: "docker".into(), endpoint: "unix:///var/run/docker.sock".into(), max_concurrent: 2 }],
                product_python: BTreeMap::from([("research".into(), PdfRendererConfig { python: python.clone().into(), python_paths: vec![source] })]),
                ..Default::default()
            },
        ).unwrap());
        let _containers = Containers(executor.clone());
        let preparer = Preparer { executor: executor.clone() };
        let root = executor.workspace().root();
        fs::create_dir_all(root.join("Sessions/preparation/workspace")).unwrap();
        fs::create_dir(root.join("System")).unwrap();
        fs::create_dir(root.join("shared")).unwrap();
        let solver = root.join("shared/solver");
        fs::write(&solver, "#!/bin/sh\nprintf once >> tool-result\n").unwrap();
        fs::set_permissions(&solver, fs::Permissions::from_mode(0o755)).unwrap();

        for kind in ["python", "toolchain"] {
            let id = format!("prepare-{kind}");
            let destination = if kind == "python" {
                "System/env/python prepared"
            } else {
                "Sessions/preparation/workspace/toolchain prepared"
            };
            let request = EnvironmentPrepareRequest {
                execution_id: id.clone(), id: kind.into(), version: "one".into(), destination: destination.into(),
                base_python: (kind == "python").then(|| python.clone()),
                toolchain: (kind == "toolchain").then(|| ToolchainPrepareSpec {
                    root: root.join("shared").to_string_lossy().into_owned(),
                    executables: BTreeMap::from([("solver".into(), "solver".into())]),
                    ..Default::default()
                }),
                timeout_ms: Some(60_000),
                ..Default::default()
            };
            let execution = preparer.execution(request, true).unwrap();
            executor.start(execution.clone()).unwrap();
            let receipt = executor.wait(&id, Duration::from_secs(70)).unwrap();
            assert_eq!(receipt.status, ExecutionStatus::Completed, "{receipt:?}; {:?}", executor.read_output(&id, OutputStream::Stderr, 0, 8192));
            assert_eq!(executor.start(execution).unwrap(), receipt);
            let prepared: serde_json::Value = serde_json::from_slice(&executor.read_output(&id, OutputStream::Stdout, 0, 16384).unwrap().data).unwrap();
            assert_eq!(prepared["environment_file"], format!("workspace:///{}/environment-config.json", destination.replace(' ', "%20")));
            let file = root.join(&destination).join("environment-config.json");
            let original = fs::read(&file).unwrap();
            let definition: EnvironmentConfig = serde_json::from_slice(&original).unwrap();
            let reference = definition.reference().unwrap();
            let descriptor = executor.register_environment(definition.clone()).unwrap();
            assert_eq!(descriptor.reference, reference);
            assert!(descriptor.available, "{descriptor:?}");
            let run = ExecutionRequest {
                execution_id: format!("run-{kind}"), environment_ref: Some(reference.clone()),
                command: if kind == "python" {
                    vec!["python".into(), "-c".into(), "from pathlib import Path; p=Path('python-result'); p.write_text(p.read_text()+'once' if p.exists() else 'once')".into()]
                } else { vec!["solver".into()] },
                ..Default::default()
            };
            executor.start(run.clone()).unwrap();
            let completed = executor.wait(&run.execution_id, Duration::from_secs(30)).unwrap();
            assert_eq!(completed.status, ExecutionStatus::Completed, "{completed:?}; {:?}", executor.read_output(&run.execution_id, OutputStream::Stderr, 0, 8192));
            assert_eq!(executor.start(run).unwrap(), completed);
            assert_eq!(fs::read_to_string(root.join(if kind == "python" { "python-result" } else { "tool-result" })).unwrap(), "once");
            assert_eq!(fs::read(&file).unwrap(), original);
            executor.disable_environment(&reference).unwrap();
            assert!(!executor.register_environment(definition).unwrap().enabled);
        }
    }

    #[test]
    fn preset_preparations_share_software_but_keep_selected_destinations() {
        let temporary = tempfile::tempdir().unwrap();
        let workspace = temporary.path().join("research");
        std::fs::create_dir(&workspace).unwrap();
        let preparer = Preparer {
            executor: Arc::new(
                LocalExecutor::open(&workspace, temporary.path().join("state")).unwrap(),
            ),
        };
        preparer
            .executor
            .bind_product_python(PdfRendererConfig {
                python: "/product/python".into(),
                python_paths: vec![],
            })
            .unwrap();
        for (index, preset) in ["research-tex", "scientific-python"]
            .into_iter()
            .enumerate()
        {
            let request = EnvironmentPrepareRequest {
                execution_id: format!("prepare-{index}"),
                id: preset.into(),
                version: "1".into(),
                destination: format!("System/env/{preset}-v1"),
                preset: Some(preset.into()),
                cache_dir: (index == 1).then(|| "selected cache".into()),
                ..Default::default()
            };
            let execution = preparer.execution(request, false).unwrap();
            let body: serde_json::Value =
                serde_json::from_str(execution.stdin.as_deref().unwrap()).unwrap();
            assert_eq!(execution.backend_id.as_deref(), Some("local"));
            assert_eq!(body["preset"], preset);
            if preset == "research-tex" {
                assert!(body.get("base_python").is_none());
            } else {
                assert_eq!(body["base_python"], "/product/python");
            }
            assert_eq!(
                body["software_dir"],
                workspace.join("System/software").to_string_lossy().as_ref()
            );
            assert_eq!(
                body["destination"],
                workspace
                    .join(format!("System/env/{preset}-v1"))
                    .to_string_lossy()
                    .as_ref()
            );
            let cache = if index == 0 {
                "System/cache/environments"
            } else {
                "selected cache"
            };
            assert_eq!(
                body["cache_dir"],
                workspace.join(cache).to_string_lossy().as_ref()
            );
        }
    }

    #[test]
    fn formal_preparer_produces_a_registered_runnable_toolchain() {
        let temporary = tempfile::tempdir().unwrap();
        let workspace = temporary.path().join("workspace");
        let executor =
            Arc::new(LocalExecutor::open(&workspace, temporary.path().join("state")).unwrap());
        let source = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../research/src");
        executor
            .bind_product_python(PdfRendererConfig {
                python: std::env::var_os("AROS_TEST_RESEARCH_PYTHON")
                    .unwrap_or_else(|| "python3".into())
                    .into(),
                python_paths: vec![source],
            })
            .unwrap();
        let preparer = Preparer {
            executor: executor.clone(),
        };
        let node = std::process::Command::new("node")
            .args(["-p", "process.execPath"])
            .output()
            .unwrap();
        assert!(node.status.success());
        let program = PathBuf::from(String::from_utf8(node.stdout).unwrap().trim());
        let base = program.parent().unwrap();
        let request = EnvironmentPrepareRequest {
            execution_id: "prepare-installed-node".into(),
            id: "node".into(),
            version: "1".into(),
            destination: "prepared node".into(),
            toolchain: Some(ToolchainPrepareSpec {
                root: base.to_string_lossy().into_owned(),
                executables: BTreeMap::from([(
                    "node".into(),
                    program.file_name().unwrap().to_string_lossy().into_owned(),
                )]),
                writable_environment: BTreeMap::from([(
                    "NPM_CONFIG_CACHE".into(),
                    "node/cache".into(),
                )]),
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut contradictory = request.clone();
        contradictory
            .requirements
            .push("unused-python-package".into());
        assert!(preparer.execution(contradictory, false).is_err());
        let execution = preparer.execution(request.clone(), false).unwrap();
        executor.start(execution.clone()).unwrap();
        let receipt = executor
            .wait("prepare-installed-node", Duration::from_secs(20))
            .unwrap();
        assert_eq!(
            receipt.status,
            ExecutionStatus::Completed,
            "{receipt:?}; stderr: {}",
            String::from_utf8_lossy(
                &executor
                    .read_output("prepare-installed-node", OutputStream::Stderr, 0, 8192)
                    .unwrap()
                    .data
            )
        );
        let replay = Preparer {
            executor: Arc::new(
                LocalExecutor::open(&workspace, temporary.path().join("state")).unwrap(),
            ),
        };
        replay
            .executor
            .bind_product_python(PdfRendererConfig {
                python: "/new-product/python".into(),
                python_paths: vec![],
            })
            .unwrap();
        assert_eq!(replay.execution(request.clone(), false).unwrap(), execution);
        let mut changed = request;
        changed.version = "2".into();
        assert!(matches!(
            preparer.execution(changed, false),
            Err(ExecutionError::ExecutionConflict(_))
        ));
        let output = executor
            .read_output("prepare-installed-node", OutputStream::Stdout, 0, 16384)
            .unwrap();
        let definition: EnvironmentConfig = serde_json::from_slice(&output.data).unwrap();
        let descriptor = executor.register_environment(definition).unwrap();
        executor.start(ExecutionRequest {
            execution_id:"use-prepared-node".into(), environment_ref:Some(descriptor.reference),
            command:vec!["node".into(),"-e".into(),"const fs=require('fs');fs.writeFileSync(process.env.NPM_CONFIG_CACHE+'/used','yes');console.log(process.env.NPM_CONFIG_CACHE)".into()],
            ..Default::default()
        }).unwrap();
        let receipt = executor
            .wait("use-prepared-node", Duration::from_secs(20))
            .unwrap();
        assert_eq!(receipt.status, ExecutionStatus::Completed, "{receipt:?}");
        let state = receipt.environment.unwrap().writable_root.unwrap();
        assert_eq!(
            std::fs::read_to_string(Path::new(&state).join("node/cache/used")).unwrap(),
            "yes"
        );
    }
}
