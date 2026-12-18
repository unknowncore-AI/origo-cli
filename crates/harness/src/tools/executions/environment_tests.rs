use super::*;
use aros_execution::{EnvironmentConfig, EnvironmentConfigExt, ExecutorOptions, LocalExecutor};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{fs, path::Path, sync::Arc};

fn digest(path: &Path) -> String {
    format!("{:x}", Sha256::digest(fs::read(path).unwrap()))
}

fn environment(root: &Path, version: &str) -> EnvironmentConfig {
    EnvironmentConfig::Toolchain {
        image_id: None,
        id: "research-tools".into(),
        version: version.into(),
        backend_id: "local".into(),
        root: root.join("tools").to_string_lossy().into_owned(),
        manifest_path: root.join("tools.json").to_string_lossy().into_owned(),
        manifest_sha256: digest(&root.join("tools.json")),
    }
}

fn open(root: &Path, environments: Vec<EnvironmentConfig>) -> Arc<LocalExecutor> {
    Arc::new(
        LocalExecutor::open_with_options(
            root.join("workspace"),
            root.join("execution"),
            ExecutorOptions {
                environments,
                ..Default::default()
            },
        )
        .unwrap(),
    )
}

fn page(result: &ToolResult) -> Value {
    let ContentBlock::Text { text } = &result.content[0] else {
        panic!("text result")
    };
    serde_json::from_str(text).unwrap()
}

async fn invoke(harness: &Harness, call: &ToolCall) -> ToolResult {
    let ToolProgress::Finished(result) = harness.invoke_tool("selection", call).await.unwrap()
    else {
        panic!("tool result expected")
    };
    assert!(!result.is_error, "{}", page(&result));
    result
}

async fn selection_survives_restart(tool: &str) {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path();
    fs::create_dir(root.join("tools")).unwrap();
    fs::copy("/bin/sh", root.join("tools/sh")).unwrap();
    fs::write(root.join("tools.json"), serde_json::to_vec(&json!({
        "format_version":1,"executables":{"sh":{"path":"sh","sha256":digest(&root.join("tools/sh"))}},
        "path_entries":["."],"base_environment":{},"writable_environment":{}
    })).unwrap()).unwrap();
    let original = environment(root, "v1");
    let successor = environment(root, "v2");
    let reference = original.reference().unwrap();
    let executor = open(root, vec![original.clone(), successor.clone()]);
    let harness = Harness::open(root.join("harness.sqlite"), executor.clone()).unwrap();
    let tools = super::super::default_tools();
    for name in ["shell", "job"] {
        let schema = &tools
            .iter()
            .find(|tool| tool.name == name)
            .unwrap()
            .input_schema["properties"]["environment_ref"];
        assert_eq!(schema["required"], json!(["id", "version"]));
        assert!(schema["properties"].get("manifest_sha256").is_none());
    }
    harness
        .submit_run(RunSpec {
            run_id: "selection".into(),
            scope: Scope {
                user_id: "owner".into(),
                workspace_id: "research".into(),
                ..Default::default()
            },
            model: ModelConfig {
                base_url: "http://127.0.0.1:1".into(),
                model: "never-called".into(),
                ..Default::default()
            },
            workspace_root: executor.workspace().root().to_string_lossy().into_owned(),
            messages: vec![Message::text(
                "goal",
                MessageRole::User,
                "Run the selected research program",
            )],
            tools,
            ..Default::default()
        })
        .unwrap();
    assert!(!harness.should_stop("selection").unwrap());

    let software = page(&invoke(&harness, &ToolCall {
        tool_call_id: "find-program".into(), name: "job".into(),
        arguments: json!({"action":"software","query":"sh"}), ..Default::default()
    }).await);
    let found = software["matches"].as_array().unwrap().iter()
        .find(|item| item["environment_ref"]["version"] == "v1").unwrap();
    assert_eq!(found["backend_id"], "local");
    assert_eq!(found["commands"]["sh"], json!(["sh"]));
    let mut calls = Vec::new();
    for (id, selection) in [
        ("compact", found["environment_ref"].clone()),
        ("legacy", serde_json::to_value(&reference).unwrap()),
    ] {
        let mut arguments = json!({
            "command":["sh","-c","printf x >> effect; printf selected"],
            "environment_ref":selection,"timeout_ms":5000
        });
        if tool == "job" {
            arguments["action"] = json!("start");
        }
        let call = ToolCall {
            tool_call_id: id.into(),
            name: tool.into(),
            arguments,
            ..Default::default()
        };
        let result = invoke(&harness, &call).await;
        let execution_id = result.execution_id.as_deref().unwrap();
        let receipt = executor.wait(execution_id, Duration::from_secs(5)).unwrap();
        assert_eq!(receipt.status, ExecutionStatus::Completed);
        assert_eq!(receipt.exit_code, Some(0));
        let request = executor.execution_request(execution_id).unwrap();
        assert_eq!(request.environment_ref.as_ref(), Some(&reference));
        assert_eq!(receipt.environment.as_ref().unwrap().reference, reference);
        let model_receipt = crate::job_tools::model_receipt(&receipt);
        assert!(model_receipt["environment"]["reference"]
            .get("manifest_sha256")
            .is_none());
        assert_eq!(
            model_receipt["environment"]["resolved_program"],
            root.join("tools/sh").to_str().unwrap()
        );
        for change_selection in [false, true] {
            let mut changed = call.clone();
            if change_selection {
                changed.arguments["environment_ref"]["version"] = json!("v2");
            } else {
                changed.arguments["command"] = json!(["sh", "-c", "printf changed >> effect"]);
            }
            let error = match harness.invoke_tool("selection", &changed).await {
                Err(error) => error,
                Ok(_) => panic!("a repeated identity must reject a different request"),
            };
            assert!(error.to_string().contains("different request"), "{error}");
        }
        calls.push((call, request));
    }
    assert_eq!(fs::read(root.join("workspace/effect")).unwrap(), b"xx");
    // With no deployment options, the same exact selection comes from registry.
    assert_eq!(
        open(root, vec![])
            .resolve_environment(Some("local"), "research-tools", "v1")
            .unwrap(),
        reference
    );

    let disable = ToolCall {
        tool_call_id: "disable".into(),
        name: "job".into(),
        arguments: json!({"action":"environment_disable","environment_ref":{"id":"research-tools","version":"v1"}}),
        ..Default::default()
    };
    assert_eq!(
        page(&invoke(&harness, &disable).await)["environment"]["enabled"],
        false
    );
    let mut refused = calls[0].0.clone();
    refused.tool_call_id = "disabled-new-work".into();
    let error = match harness.invoke_tool("selection", &refused).await {
        Err(error) => error,
        Ok(_) => panic!("disabled v1 must not select the available v2"),
    };
    assert!(error.to_string().contains("disabled"), "{error}");

    let catalog = invoke(
        &harness,
        &ToolCall {
            tool_call_id: "catalog".into(),
            name: "job".into(),
            arguments: json!({"action":"environments"}),
            ..Default::default()
        },
    )
    .await;
    let catalog = page(&catalog);
    let entries = catalog["environments"].as_array().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(catalog["unavailable_count"], 1);
    assert!(entries
        .iter()
        .any(|entry| entry["reference"]["version"] == "v2" && entry["available"] == true));
    for entry in entries {
        assert_eq!(entry["backend_id"], "local");
        assert!(entry["reference"].get("manifest_sha256").is_none());
        assert!(entry["binding"].get("reference").is_none());
    }
    for (id, arguments, count) in [
        ("all-environments", json!({"action":"environments","include_unavailable":true}), 2),
        ("historical-environment", json!({"action":"environments","backend_id":"local","environment_ref":{"id":"research-tools","version":"v1"}}), 1),
    ] {
        let view = page(&invoke(&harness, &ToolCall {
            tool_call_id: id.into(), name: "job".into(), arguments, ..Default::default()
        }).await);
        let entries = view["environments"].as_array().unwrap();
        assert_eq!(entries.len(), count);
        assert!(entries.iter().any(|entry| entry["reference"]["version"] == "v1"
            && entry["available"] == false && entry["enabled"] == false));
    }
    drop(harness);
    drop(executor);

    // Deployment changes cannot make a previously accepted call select again.
    let mut changed = original;
    let EnvironmentConfig::Toolchain {
        root: tool_root, ..
    } = &mut changed
    else {
        unreachable!()
    };
    *tool_root = root.join("other-tools").to_string_lossy().into_owned();
    let reopened = open(root, vec![changed, successor]);
    assert!(reopened
        .resolve_environment(None, "research-tools", "v1")
        .is_err());
    let harness = Harness::open(root.join("harness.sqlite"), reopened.clone()).unwrap();
    harness.resume("selection").unwrap();
    assert!(!harness.should_stop("selection").unwrap());
    for (call, request) in calls {
        let result = invoke(&harness, &call).await;
        assert_eq!(
            result.execution_id.as_deref(),
            Some(request.execution_id.as_str())
        );
        assert_eq!(
            reopened.execution_request(&request.execution_id).unwrap(),
            request
        );
    }
    assert_eq!(fs::read(root.join("workspace/effect")).unwrap(), b"xx");
}

#[tokio::test]
async fn compact_shell_environment_uses_and_preserves_the_registered_version() {
    selection_survives_restart("shell").await;
}

#[tokio::test]
async fn compact_background_environment_uses_and_preserves_the_registered_version() {
    selection_survives_restart("job").await;
}

#[tokio::test]
#[ignore = "requires Docker, a Python image and a default image without that interpreter"]
async fn discovered_python_commands_select_the_pinned_image() {
    use aros_execution::{BackendConfig, ContainerNetwork, ExecutionPolicy};
    use std::{os::unix::fs::MetadataExt, process::Command};

    fn docker(arguments: &[&str]) -> String {
        let output = Command::new("docker").args(arguments).output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8(output.stdout).unwrap().trim().into()
    }
    struct Containers(String);
    impl Drop for Containers {
        fn drop(&mut self) {
            let output = Command::new("docker").args([
                "ps", "-aq", "--filter", &format!("label=aros.owner={}", self.0),
            ]).output().unwrap();
            for id in String::from_utf8_lossy(&output.stdout).lines() {
                let _ = Command::new("docker").args(["rm", "--force", id]).output();
            }
        }
    }
    let image = std::env::var("AROS_TEST_PYTHON_IMAGE")
        .unwrap_or_else(|_| "origo/connection:transport".into());
    let default_image = std::env::var("AROS_TEST_DEFAULT_IMAGE")
        .unwrap_or_else(|_| "ubuntu:24.04".into());
    let image_id = docker(&["image", "inspect", "--format", "{{.Id}}", &image]);
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path();
    let workspace = root.join("workspace");
    fs::create_dir_all(workspace.join("Sessions/study/workspace")).unwrap();
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../research/src").canonicalize().unwrap();
    let metadata = fs::metadata(&workspace).unwrap();
    let user = format!("{}:{}", metadata.uid(), metadata.gid());
    let python_sha256 = docker(&[
        "run", "--rm", "--network", "none", "--user", &user,
        "--mount", &format!("type=bind,src={},dst=/workspace", workspace.display()),
        "--mount", &format!("type=bind,src={},dst=/source,readonly", source.display()),
        "--entrypoint", "python3", &image_id, "-c", r#"
import hashlib,sys
from pathlib import Path
sys.path.insert(0, '/source')
from aros_research.environments import create_extension
root = Path('/workspace/System/software')
root.mkdir(parents=True)
lock = root / 'python.lock'
lock.write_text('stdlib fixture\n')
receipt = create_extension(Path(sys.executable), lock, 'fixture-base', root / 'python', with_pip=False)
site = Path(receipt['environment']['site_packages'][0])
(site / 'selected_fixture.py').write_text("VALUE = 'pinned-image'\n")
print(hashlib.sha256(Path(receipt['extension_python']).read_bytes()).hexdigest())
"#,
    ]);
    let installation = workspace.join("System/software/python");
    assert!(fs::symlink_metadata(installation.join("bin/python")).unwrap().is_symlink());
    let definition = EnvironmentConfig::Python {
        id: "scientific-python".into(), version: "1".into(), backend_id: "research".into(),
        image_id: Some(image_id.clone()),
        receipt_path: installation.join("aros-environment.json").to_string_lossy().into_owned(),
        receipt_sha256: digest(&installation.join("aros-environment.json")), python_sha256,
        lock_path: workspace.join("System/software/python.lock").to_string_lossy().into_owned(),
        lock_sha256: digest(&workspace.join("System/software/python.lock")),
    };
    let reference = definition.reference().unwrap();
    fs::write(workspace.join("environment.json"), serde_json::to_vec(&definition).unwrap()).unwrap();
    let executor = Arc::new(LocalExecutor::open_with_options(&workspace, root.join("execution"), ExecutorOptions {
        backends: vec![BackendConfig::Container {
            backend_id: "research".into(), image: default_image, network: Some(ContainerNetwork::Named("none".into())),
            engine: "docker".into(), endpoint: "unix:///var/run/docker.sock".into(), max_concurrent: 2,
        }],
        policy: ExecutionPolicy {
            default_backend: "research".into(), allowed_backends: Some(vec!["research".into()]),
            ..Default::default()
        },
        ..Default::default()
    }).unwrap());
    let _containers = Containers(executor.identity().unwrap().trim().into());
    let harness = Harness::open(root.join("harness.sqlite"), executor.clone()).unwrap();
    harness.submit_run(RunSpec {
        run_id: "selection".into(),
        scope: Scope { user_id: "owner".into(), workspace_id: "research".into(), ..Default::default() },
        model: ModelConfig { base_url: "http://127.0.0.1:1".into(), model: "never-called".into(), ..Default::default() },
        workspace_root: workspace.to_string_lossy().into_owned(),
        working_directory: "Sessions/study/workspace".into(),
        messages: vec![Message::text("goal", MessageRole::User, "Run the installed Python environment")],
        tools: super::super::default_tools(), ..Default::default()
    }).unwrap();
    assert!(!harness.should_stop("selection").unwrap());
    let registered = page(&invoke(&harness, &ToolCall {
        tool_call_id: "register-python".into(), name: "job".into(),
        arguments: json!({"action":"environment_register","environment_file":"../../../environment.json"}),
        ..Default::default()
    }).await);
    assert!(registered["environment"].get("binding").is_none());
    assert_eq!(registered["environment"]["commands"]["python"], json!(["python"]));
    let discovered = page(&invoke(&harness, &ToolCall {
        tool_call_id: "discover-python".into(), name: "job".into(),
        arguments: json!({"action":"environments"}), ..Default::default()
    }).await);
    let environment = &discovered["environments"][0];
    assert_eq!(environment["available"], true);
    assert_eq!(environment["selection"], "environment_ref");
    assert!(environment.get("binding").is_none());
    assert!(!environment.to_string().contains(workspace.to_str().unwrap()));
    let raw = executor.execution_environments().unwrap().remove(0);
    assert_eq!(raw.reference, reference);
    assert_eq!(raw.binding.unwrap().python.as_deref(), installation.join("bin/python").to_str());
    let ToolProgress::Finished(unselected) = harness.invoke_tool("selection", &ToolCall {
        tool_call_id: "unselected-python".into(), name: "shell".into(),
        arguments: json!({"command":["/bin/sh","-c","test -L ../../../System/software/python/bin/python && exec ../../../System/software/python/bin/python -c 'import selected_fixture'"],"timeout_ms":10000}),
        ..Default::default()
    }).await.unwrap() else { panic!("shell result expected") };
    assert!(unselected.is_error, "{}", page(&unselected));
    assert_eq!(page(&unselected)["exit_code"], 127);
    assert!(page(&unselected)["environment"].is_null());
    let mut command = environment["commands"]["python"].as_array().unwrap().clone();
    command.extend([json!("-c"), json!("import sys,selected_fixture;print(selected_fixture.VALUE);print(sys.prefix)")]);
    let selected = page(&invoke(&harness, &ToolCall {
        tool_call_id: "selected-python".into(), name: "shell".into(),
        arguments: json!({"command":command,"environment_ref":environment["reference"],"backend_id":environment["backend_id"],"timeout_ms":10000}),
        ..Default::default()
    }).await);
    assert_eq!(selected["exit_code"], 0);
    assert_eq!(selected["stdout"], "pinned-image\n/System/software/python\n");
    let receipt = executor.receipt(selected["execution_id"].as_str().unwrap()).unwrap().unwrap();
    let binding = receipt.environment.unwrap();
    assert_eq!(binding.reference, reference);
    assert_eq!(binding.image_id.as_deref(), Some(image_id.as_str()));
    assert_eq!(binding.python.as_deref(), installation.join("bin/python").to_str());
}

#[tokio::test]
async fn preparation_resolves_toolchain_roots_from_the_research_directory() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path();
    let executor = open(root, vec![]);
    let workspace = executor.workspace().root().to_path_buf();
    let directory = "Sessions/preparation/workspace";
    fs::create_dir_all(workspace.join(directory)).unwrap();
    let installation = workspace.join("System/software/solver");
    fs::create_dir_all(&installation).unwrap();
    fs::write(installation.join("original"), b"shared software").unwrap();
    let harness = Harness::open(root.join("harness.sqlite"), executor.clone()).unwrap();
    let received = Arc::new(std::sync::Mutex::new(Vec::new()));
    let captured = received.clone();
    harness.bind_environment_preparer(Arc::new(move |request| {
        captured.lock().unwrap().push(request.toolchain.unwrap().root);
        Ok(ExecutionRequest {
            execution_id: request.execution_id,
            command: vec!["/bin/sh".into(), "-c".into(), "printf prepared".into()],
            ..Default::default()
        })
    })).unwrap();
    harness.submit_run(RunSpec {
        run_id: "selection".into(),
        scope: Scope { user_id: "owner".into(), workspace_id: "research".into(), ..Default::default() },
        model: ModelConfig { base_url: "http://127.0.0.1:1".into(), model: "never-called".into(), ..Default::default() },
        workspace_root: workspace.to_string_lossy().into_owned(),
        working_directory: directory.into(),
        messages: vec![Message::text("goal", MessageRole::User, "Prepare the selected installed software")],
        tools: super::super::default_tools(),
        ..Default::default()
    }).unwrap();
    assert!(!harness.should_stop("selection").unwrap());
    let external = root.join("external solver");
    fs::create_dir(&external).unwrap();
    for (index, source) in [
        "../../../System/software/solver".to_owned(),
        "workspace:///System/software/solver".to_owned(),
        external.to_string_lossy().into_owned(),
    ].into_iter().enumerate() {
        let call = ToolCall {
            tool_call_id: format!("prepare-{index}"), name: "job".into(),
            arguments: json!({"action":"environment_prepare","preparation":{
                "id":"solver","version":index.to_string(),"destination":format!("prepared-{index}"),
                "toolchain":{"root":source,"executables":{"solver":"solver"}}
            }}), ..Default::default()
        };
        let result = invoke(&harness, &call).await;
        let replay = invoke(&harness, &call).await;
        assert_eq!(result.execution_id, replay.execution_id);
        let receipt = executor.wait(result.execution_id.as_deref().unwrap(), Duration::from_secs(5)).unwrap();
        assert_eq!(receipt.status, ExecutionStatus::Completed);
    }
    assert_eq!(*received.lock().unwrap(), vec![
        installation.to_string_lossy().into_owned(), installation.to_string_lossy().into_owned(),
        installation.to_string_lossy().into_owned(), installation.to_string_lossy().into_owned(),
        external.to_string_lossy().into_owned(),
        external.to_string_lossy().into_owned(),
    ]);
    assert_eq!(fs::read(installation.join("original")).unwrap(), b"shared software");
}
