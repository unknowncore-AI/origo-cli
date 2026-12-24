use super::*;
use aros_protocol::{
    ContentBlock, DomainRef, Message, MessageRole, ModelConfig, RunBudget, RunSpec, Scope,
};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

#[cfg(unix)]
#[path = "../../../execution/tests/support/python_environment.rs"]
#[allow(dead_code)]
mod python_environment;

#[test]
#[ignore = "invoked as a real child by background job tests"]
fn background_child() {
    let mut effect = OpenOptions::new()
        .create(true)
        .append(true)
        .open("effect")
        .unwrap();
    effect.write_all(b"once").unwrap();
    if std::env::var("AROS_JOB_TEST_MODE").unwrap() == "output" {
        std::io::stdout()
            .write_all("start研究🙂end".as_bytes())
            .unwrap();
        std::io::stdout().write_all(&[0xff, b'\n']).unwrap();
        std::io::stdout().flush().unwrap();
        std::process::exit(0);
    }
    println!("READY 研究🙂");
    std::io::stdout().flush().unwrap();
    loop {
        std::thread::sleep(Duration::from_secs(1));
    }
}

fn command() -> Vec<String> {
    vec![
        std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .into_owned(),
        "--exact".into(),
        "job_tools::tests::background_child".into(),
        "--ignored".into(),
        "--nocapture".into(),
    ]
}

fn start_args(mode: &str) -> Value {
    json!({"action":"start","command":command(),"env":{"AROS_JOB_TEST_MODE":mode},"timeout_ms":10000})
}

fn call(id: &str, arguments: Value) -> ToolCall {
    ToolCall {
        tool_call_id: id.into(),
        name: "job".into(),
        arguments,
        ..Default::default()
    }
}

fn value(result: &ToolResult) -> Value {
    let ContentBlock::Text { text } = &result.content[0] else {
        panic!("expected text receipt");
    };
    serde_json::from_str(text).unwrap()
}

fn fixture() -> (tempfile::TempDir, Arc<LocalExecutor>, Harness) {
    let temporary = tempfile::tempdir().unwrap();
    let executor = Arc::new(
        LocalExecutor::open(
            temporary.path().join("workspace"),
            temporary.path().join("execution"),
        )
        .unwrap(),
    );
    let harness = Harness::open(temporary.path().join("harness.sqlite"), executor.clone()).unwrap();
    (temporary, executor, harness)
}

fn commit_commands(harness: &Harness, calls: Vec<ToolCall>) {
    assert!(!harness.should_stop("commands").unwrap());
    let before = harness.get_run("commands").unwrap();
    let (turn, attempt) = harness
        .begin_attempt("commands", before.revision, None, &json!({}), &before.spec.model)
        .unwrap()
        .unwrap();
    let mut message = Message::text("commands", MessageRole::Assistant, "");
    message.tool_calls = calls;
    harness.commit_reply("commands", &turn, &attempt, &crate::model::ModelReply {
        raw: json!({}), message, usage: aros_protocol::Usage::default(),
        finish_reason: "tool_calls".into(),
    }).unwrap();
}

#[tokio::test]
async fn discovery_query_feedback_continues_through_the_original_job_dispatch() {
    async fn dispatch(harness: &Harness, id: &str, arguments: Value) -> ToolResult {
        commit_commands(harness, vec![call(id, arguments)]);
        assert!(harness.process_pending_tools("commands").await.unwrap());
        let event = harness.read_events("commands", 0, 100).unwrap().into_iter()
            .find(|event| event.kind == aros_protocol::RunEventKind::ToolCompleted
                && event.data["result"]["tool_call_id"] == id).unwrap();
        serde_json::from_value(event.data["result"].clone()).unwrap()
    }

    let temporary = tempfile::tempdir().unwrap();
    let catalog = temporary.path().join("software.json");
    fs::write(&catalog, serde_json::to_vec(&json!({"entries":[{
        "id":"science", "label":"Scientific tools", "description":"numpy matplotlib scientific",
        "domains":["scientific"], "commands":{"calculate":command()}
    }]})).unwrap()).unwrap();
    let executor = Arc::new(LocalExecutor::open_with_options(
        temporary.path().join("workspace"), temporary.path().join("execution"),
        aros_execution::ExecutorOptions { software_catalog: Some(catalog), ..Default::default() },
    ).unwrap());
    let harness = Harness::open(temporary.path().join("harness.sqlite"), executor.clone()).unwrap();
    let mut original = run(&executor, "commands", "p", "http://127.0.0.1:1/v1");
    original.tools[0].input_schema.as_object_mut().unwrap().remove("anyOf");
    harness.submit_run(original.clone()).unwrap();
    let invalid = json!({"action":"environments","query":"numpy matplotlib scientific"});
    let rejected = dispatch(&harness, "saved-environment-query", invalid.clone()).await;
    assert!(rejected.is_error);
    assert!(rejected.execution_id.is_none());
    let error = value(&rejected)["error"].as_str().unwrap().to_owned();
    assert!(error.contains("action=\"software\""), "{error}");
    assert!(error.contains("query"));
    assert_eq!(harness.get_run("commands").unwrap().spec.tools, original.tools);
    assert_eq!(harness.get_run("commands").unwrap().messages.iter()
        .find(|message| !message.tool_calls.is_empty()).unwrap().tool_calls[0].arguments, invalid);

    let broad = dispatch(&harness, "discover-software", json!({"action":"software","query":"numpy matplotlib scientific"})).await;
    assert!(!broad.is_error, "{broad:?}");
    assert_eq!(value(&broad)["matches"][0]["programs"], json!(["calculate"]));
    let exact = dispatch(&harness, "select-program", json!({"action":"software","query":"calculate"})).await;
    assert!(!exact.is_error, "{exact:?}");
    let exact = value(&exact);
    let started = dispatch(&harness, "use-program", json!({
        "action":"start", "command":exact["matches"][0]["commands"]["calculate"],
        "backend_id":exact["backend_id"], "env":{"AROS_JOB_TEST_MODE":"output"}
    })).await;
    assert!(!started.is_error, "{started:?}");
    let receipt = executor.wait(started.execution_id.as_deref().unwrap(), Duration::from_secs(5)).unwrap();
    assert_eq!(receipt.exit_code, Some(0));
    assert_eq!(fs::read(executor.workspace().root().join("effect")).unwrap(), b"once");
    let listed = dispatch(&harness, "list-environments", json!({"action":"environments"})).await;
    assert!(!listed.is_error, "{listed:?}");
    assert_eq!(value(&listed)["environments"], json!([]));
    assert!(executor.receipt("job-saved-environment-query").unwrap().is_none());
}

#[tokio::test]
async fn encoded_command_arrays_execute_once_after_restart_and_preserve_original_calls() {
    for tool in ["shell", "job"] {
        let (temporary, executor, harness) = fixture();
        let mut spec = run(&executor, "commands", "p", "http://127.0.0.1:1/v1");
        spec.tools = crate::tools::default_tools();
        harness.submit_run(spec).unwrap();
        let mut arguments = start_args("output");
        if tool == "shell" {
            arguments.as_object_mut().unwrap().remove("action");
        }
        arguments["command"] = json!(serde_json::to_string(&command()).unwrap());
        let original = ToolCall {
            tool_call_id: "encoded".into(), name: tool.into(), arguments,
            ..Default::default()
        };
        commit_commands(&harness, vec![original.clone()]);
        drop(harness);

        let harness = Harness::open(temporary.path().join("harness.sqlite"), executor.clone()).unwrap();
        harness.resume("commands").unwrap();
        assert!(!harness.should_stop("commands").unwrap());
        assert!(harness.process_pending_tools("commands").await.unwrap());
        let execution_id = if tool == "shell" { "exec-encoded" } else { "job-encoded" };
        let completed = harness.read_events("commands", 0, 100).unwrap().into_iter()
            .find(|event| event.kind == aros_protocol::RunEventKind::ToolCompleted).unwrap();
        let result: ToolResult = serde_json::from_value(completed.data["result"].clone()).unwrap();
        assert!(!result.is_error, "{:?}", result);
        assert_eq!(result.execution_id.as_deref(), Some(execution_id));
        let receipt = executor.wait(execution_id, Duration::from_secs(5)).unwrap();
        assert_eq!(receipt.status, ExecutionStatus::Completed);
        assert_eq!(receipt.exit_code, Some(0));
        assert_eq!(executor.execution_request(execution_id).unwrap().command, command());
        let snapshot = harness.get_run("commands").unwrap();
        let saved = snapshot.messages.iter().find(|message| !message.tool_calls.is_empty()).unwrap();
        assert_eq!(saved.tool_calls, vec![original]);
        drop(harness);

        let harness = Harness::open(temporary.path().join("harness.sqlite"), executor.clone()).unwrap();
        harness.resume("commands").unwrap();
        assert!(!harness.should_stop("commands").unwrap());
        assert!(harness.process_pending_tools("commands").await.unwrap());
        let after = harness.get_run("commands").unwrap();
        assert_eq!(after.turn_count, 1);
        assert_eq!(after.status, RunStatus::Running);
        assert_eq!(fs::read(executor.workspace().root().join("effect")).unwrap(), b"once");
        let completed: Vec<_> = harness.read_events("commands", 0, 100).unwrap().into_iter()
            .filter(|event| event.kind == aros_protocol::RunEventKind::ToolCompleted).collect();
        assert_eq!(completed.len(), 1);
    }
}

#[tokio::test]
async fn invalid_execution_arguments_return_tool_errors_and_allow_corrected_calls() {
    let (_temporary, executor, harness) = fixture();
    let mut spec = run(&executor, "commands", "p", "http://127.0.0.1:1/v1");
    spec.tools = crate::tools::default_tools();
    harness.submit_run(spec).unwrap();
    let mut invalid: Vec<_> = [
        json!("echo example"), json!("[\"example\""), json!(["example", 1]),
        json!("[\"example\", 1]"), Value::Null, json!({"command":["example"]}),
        json!([]), json!("[]"), json!([""]),
        json!(serde_json::to_string(&serde_json::to_string(&command()).unwrap()).unwrap()),
    ].into_iter().map(|command| json!({"command":command})).collect();
    invalid.extend([
        json!({"command":command(),"backend_id":4}),
        json!({"command":command(),"backend_id":null}),
        json!({"command":command(),"environment_ref":"scientific-python"}),
        json!({"command":command(),"environment_ref":{"id":"scientific-python"}}),
    ]);
    let calls: Vec<_> = ["shell", "job"].into_iter().flat_map(|tool| {
        invalid.iter().enumerate().map(move |(index, arguments)| {
            let mut arguments = arguments.clone();
            if tool == "job" {
                arguments["action"] = json!("start");
            }
            ToolCall {
                tool_call_id: format!("{tool}-{index}"), name: tool.into(), arguments,
                ..Default::default()
            }
        })
    }).collect();
    commit_commands(&harness, calls.clone());
    assert!(harness.process_pending_tools("commands").await.unwrap());
    let completed: Vec<_> = harness.read_events("commands", 0, 200).unwrap().into_iter()
        .filter(|event| event.kind == aros_protocol::RunEventKind::ToolCompleted).collect();
    assert_eq!(completed.len(), calls.len());
    for event in completed {
        let result: ToolResult = serde_json::from_value(event.data["result"].clone()).unwrap();
        assert!(result.is_error);
        assert!(result.execution_id.is_none());
        assert!(value(&result)["error"].as_str().unwrap().starts_with("invalid request:"));
    }
    for call in calls {
        let prefix = if call.name == "shell" { "exec" } else { "job" };
        assert!(executor.receipt(&format!("{prefix}-{}", call.tool_call_id)).unwrap().is_none());
    }
    assert_eq!(harness.get_run("commands").unwrap().status, RunStatus::Running);
    assert!(!executor.workspace().root().join("effect").exists());

    for tool in ["shell", "job"] {
        let mut arguments = start_args("output");
        if tool == "shell" {
            arguments.as_object_mut().unwrap().remove("action");
        } else {
            arguments["command"] = json!(serde_json::to_string(&command()).unwrap());
        }
        let id = format!("corrected-{tool}");
        let corrected = ToolCall {
            tool_call_id: id.clone(), name: tool.into(), arguments,
            ..Default::default()
        };
        commit_commands(&harness, vec![corrected.clone()]);
        assert!(harness.process_pending_tools("commands").await.unwrap());
        let event = harness.read_events("commands", 0, 200).unwrap().into_iter()
            .find(|event| event.kind == aros_protocol::RunEventKind::ToolCompleted
                && event.data["result"]["tool_call_id"] == id).unwrap();
        let result: ToolResult = serde_json::from_value(event.data["result"].clone()).unwrap();
        assert!(!result.is_error, "{result:?}");
        let receipt = executor.wait(result.execution_id.as_deref().unwrap(), Duration::from_secs(5)).unwrap();
        assert_eq!(receipt.exit_code, Some(0));
        assert!(harness.get_run("commands").unwrap().messages.iter()
            .any(|message| message.tool_calls == vec![corrected.clone()]));
    }
    assert_eq!(harness.get_run("commands").unwrap().status, RunStatus::Running);
    assert_eq!(fs::read(executor.workspace().root().join("effect")).unwrap(), b"onceonce");
}

#[test]
fn relative_execution_locations_keep_remote_backend_roots_and_source_capabilities() {
    let local = aros_protocol::ExecutionBackendCapabilities {
        kind: "local".into(), backend_id: "local".into(), workspace_root: "/host/Research".into(),
        ..Default::default()
    };
    let before = local.clone();
    assert_eq!(model_backend(&local, "Sessions/demo/workspace")["workspace_root"], "../../..");
    assert_eq!(local, before);
    for kind in ["ssh", "container"] {
        let remote = aros_protocol::ExecutionBackendCapabilities {
            kind: kind.into(), backend_id: "remote".into(), workspace_root: "/remote/research".into(),
            ..Default::default()
        };
        assert_eq!(model_backend(&remote, "Sessions/demo/workspace")["workspace_root"], remote.workspace_root);
    }
}

#[test]
fn model_job_receipt_keeps_operating_handles_and_resource_amounts_without_ownership_data() {
    use aros_protocol::{AssetRef, ExecutionGpuAllocation, ExecutionResourceBinding};
    let receipt = ExecutionReceipt { execution_id:"work-to-observe".into(), status:ExecutionStatus::Failed,
        run_id:Some("internal-run".into()), tool_call_id:Some("internal-call".into()), pid:Some(123),
        backend_execution_id:Some("backend-private-id".into()), workspace_root:Some("/host/private".into()),
        stdout:Some(AssetRef { asset_id:"internal-asset".into(), sha256:Some("internal-digest".into()),
            uri:"workspace:///output.txt".into(), media_type:"text/plain".into(), size_bytes:Some(100) }),
        resources:Some(ExecutionResourceBinding { pool_id:"internal-pool".into(), lease_id:"internal-lease".into(),
            user_id:"internal-user".into(), cpu_millis:2000, memory_bytes:4096,
            gpus:vec![ExecutionGpuAllocation { device_id:"internal-device".into(), memory_bytes:8192, exclusive:true }],
            enforcement:"native".into() }),
        error:Some("Author output refers to sha256 and run_id".into()), exit_code:Some(2), ..Default::default() };
    let full = serde_json::to_value(&receipt).unwrap();
    let view = model_receipt(&receipt);
    assert_eq!(view["execution_id"], "work-to-observe");
    assert_eq!(view["stdout"], json!({"path":"output.txt","media_type":"text/plain","size_bytes":100}));
    assert_eq!(view["resources"], json!({"cpu_millis":2000,"memory_bytes":4096,"gpu_count":1,
        "gpus":[{"memory_bytes":8192,"exclusive":true}],"enforcement":"native"}));
    assert_eq!(view["error"], "Author output refers to sha256 and run_id");
    for key in ["run_id", "tool_call_id", "pid", "backend_execution_id", "workspace_root"] { assert!(view.get(key).is_none()); }
    assert!(!view.to_string().contains("internal-"));
    assert_eq!(serde_json::to_value(&receipt).unwrap(), full);
}

#[tokio::test]
async fn environments_tool_refreshes_observations_only_on_explicit_request() {
    let (_temporary, executor, harness) = fixture();
    harness.submit_run(run(&executor, "discovery", "p", "http://127.0.0.1:1/v1")).unwrap();
    let catalog = executor.workspace().root().join("System/env/discovered.json");
    let ordinary = invoke(&harness, "discovery", &call("ordinary", json!({"action":"environments"}))).await.unwrap();
    assert!(!catalog.exists());
    assert_eq!(value(&ordinary)["local_software"]["refreshed"], false);
    let refreshed = invoke(&harness, "discovery", &call("refresh", json!({"action":"environments","refresh":true}))).await.unwrap();
    assert!(catalog.is_file());
    assert_eq!(value(&refreshed)["environments"], json!([]));
    assert_eq!(value(&refreshed)["local_software"]["refreshed"], true);
}

#[cfg(unix)]
#[tokio::test]
async fn published_software_is_discovered_and_runs_in_the_selected_workspace() {
    let temp = tempfile::tempdir().unwrap();
    let catalog = temp.path().join("shared-software.json");
    fs::write(&catalog, serde_json::to_vec(&json!({"entries":[{
        "id":"science", "label":"Scientific tools", "description":"Calculate in the workspace",
        "domains":["materials", "mathematics"], "version":"deployment-version",
        "commands":{"calculate":["/bin/sh", "-c", "printf 42 > result.txt"]}
    }]})).unwrap()).unwrap();
    // Different account workspaces use one deployment description.
    for name in ["existing", "new"] {
        let workspace = temp.path().join(name);
        let executor = Arc::new(LocalExecutor::open_with_options(
            workspace.clone(), temp.path().join(format!("{name}-engine")),
            aros_execution::ExecutorOptions { software_catalog: Some(catalog.clone()), ..Default::default() },
        ).unwrap());
        executor.refresh_local_software().unwrap();
        let view: Value = serde_json::from_slice(&fs::read(workspace.join("System/software/catalog.json")).unwrap()).unwrap();
        assert_eq!(view["shared"][0]["id"], "science");

        let harness = Harness::open(temp.path().join(format!("{name}.sqlite")), executor.clone()).unwrap();
        harness.submit_run(run(&executor, name, "p", "http://127.0.0.1:1/v1")).unwrap();
        let broad = invoke(&harness, name, &call("browse", json!({"action":"software", "query":"materials"}))).await.unwrap();
        let broad = value(&broad);
        assert_eq!(broad["matches"][0]["programs"], json!(["calculate"]));
        assert!(broad["matches"][0].get("commands").is_none());
        assert!(!broad.to_string().contains("deployment-version"));

        if name == "existing" { continue; }
        let exact = invoke(&harness, name, &call("find", json!({"action":"software", "query":"calculate"}))).await.unwrap();
        let exact = value(&exact);
        let start = invoke(&harness, name, &call("compute", json!({"action":"start", "command":exact["matches"][0]["commands"]["calculate"], "backend_id":exact["backend_id"]}))).await.unwrap();
        let id = start.execution_id.unwrap();
        let result = invoke(&harness, name, &call("wait", json!({"action":"wait", "execution_id":id,"wait_ms":5000}))).await.unwrap();
        assert_eq!(value(&result)["status"], "completed");
        assert_eq!(fs::read_to_string(workspace.join("result.txt")).unwrap(), "42");
        assert!(!temp.path().join("existing/result.txt").exists());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn environments_tool_reuses_local_validation_and_reports_changed_materials() {
    use aros_execution::{EnvironmentConfig, EnvironmentConfigExt, ExecutorOptions};
    use python_environment::{count_probes, digest, probes, PythonFixture};
    let temporary = tempfile::tempdir().unwrap();
    let python = PythonFixture::create(temporary.path(), "local");
    let counter = count_probes(&python.python, temporary.path());
    let original_lock = fs::read(&python.lock).unwrap();
    let root = temporary.path().join("tools");
    fs::create_dir(&root).unwrap();
    let program = root.join("true");
    fs::copy("/bin/true", &program).unwrap();
    let manifest = temporary.path().join("toolchain.json");
    fs::write(&manifest, serde_json::to_vec(&json!({
        "format_version":1, "executables":{"true":{"path":"true","sha256":digest(&program)}},
        "path_entries":["."], "base_environment":{}, "writable_environment":{}
    })).unwrap()).unwrap();
    let toolchain = EnvironmentConfig::Toolchain {
        image_id: None,
        id: "listed-toolchain".into(), version: "1".into(), backend_id: "local".into(),
        root: root.to_string_lossy().into_owned(), manifest_path: manifest.to_string_lossy().into_owned(),
        manifest_sha256: digest(&manifest),
    };
    let executor = Arc::new(LocalExecutor::open_with_options(
        temporary.path().join("workspace"), temporary.path().join("execution"),
        ExecutorOptions { environments: vec![python.definition.clone(), toolchain], ..Default::default() }
    ).unwrap());
    let harness = Harness::open(temporary.path().join("harness.sqlite"), executor.clone()).unwrap();
    harness.submit_run(run(&executor, "list-reuse", "p", "http://127.0.0.1:1/v1")).unwrap();
    let available = |result: &ToolResult, id: &str| {
        value(result)["environments"].as_array().unwrap().iter()
            .find(|entry| entry["reference"]["id"] == id).unwrap()["available"].as_bool().unwrap()
    };
    let cold = invoke(&harness, "list-reuse", &call("cold", json!({"action":"environments"}))).await.unwrap();
    assert!(available(&cold, "scientific-fixture"));
    assert!(available(&cold, "listed-toolchain"));
    assert_eq!(probes(&counter), 1);
    eprintln!("ENVIRONMENT_LIST_WARM_BEGIN");
    for id in ["repeat-1", "repeat-2"] {
        let repeated = invoke(&harness, "list-reuse", &call(id, json!({"action":"environments"}))).await.unwrap();
        assert!(available(&repeated, "scientific-fixture"));
        assert!(available(&repeated, "listed-toolchain"));
        assert_eq!(probes(&counter), 1);
    }
    eprintln!("ENVIRONMENT_LIST_WARM_END");
    for (id, arguments) in [
        ("enable", json!({"action":"environment_enable","environment_ref":python.definition.reference().unwrap()})),
        ("register", json!({"action":"environment_register","environment":python.definition})),
    ] {
        let verified = invoke(&harness, "list-reuse", &call(id, arguments)).await.unwrap();
        assert_eq!(value(&verified)["environment"]["available"], true);
    }
    assert_eq!(probes(&counter), 3, "registration and enable still require full verification");
    fs::write(&python.lock, b"changed dependency lock").unwrap();
    let broken = invoke(&harness, "list-reuse", &call("broken-python", json!({"action":"environments","include_unavailable":true}))).await.unwrap();
    assert!(!available(&broken, "scientific-fixture"));
    assert!(available(&broken, "listed-toolchain"));
    assert_eq!(probes(&counter), 3, "digest failure precedes probing");
    fs::write(&python.lock, original_lock).unwrap();
    fs::write(&program, b"changed toolchain program").unwrap();
    let changed = invoke(&harness, "list-reuse", &call("broken-toolchain", json!({"action":"environments","include_unavailable":true}))).await.unwrap();
    assert!(available(&changed, "scientific-fixture"));
    assert!(!available(&changed, "listed-toolchain"));
    assert_eq!(probes(&counter), 4, "restored materials require fresh verification");
    eprintln!("ENVIRONMENT_LIST_SAMPLE root={} probes={}", temporary.path().display(), probes(&counter));
}

fn run(executor: &LocalExecutor, id: &str, project: &str, url: &str) -> RunSpec {
    RunSpec {
        run_id: id.into(),
        scope: Scope {
            user_id: "researcher".into(),
            workspace_id: "workspace".into(),
            project_id: Some(project.into()),
        },
        domain: DomainRef::default(),
        model: ModelConfig {
            base_url: url.into(),
            model: "local-test-fixture".into(),
            request_timeout_ms: Some(5000),
            ..Default::default()
        },
        messages: vec![Message::text(
            "question",
            MessageRole::User,
            "Start computation and continue while it runs.",
        )],
        tools: vec![spec()],
        budget: RunBudget {
            max_turns: Some(8),
            max_total_tokens: None,
        },
        workspace_root: executor.workspace().root().to_string_lossy().into_owned(),
        ..Default::default()
    }
}

async fn ready(executor: &LocalExecutor, id: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let chunk = executor
            .read_output(id, OutputStream::Stdout, 0, 10000)
            .unwrap();
        if String::from_utf8_lossy(&chunk.data).contains("READY") {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "child did not become ready: {:?}",
            executor.receipt(id)
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn repeated_start_is_one_process_and_scope_controls_followup_runs() {
    let (_temporary, executor, harness) = fixture();
    for (id, project) in [("owner", "p"), ("next", "p"), ("foreign", "other")] {
        harness
            .submit_run(run(&executor, id, project, "http://127.0.0.1:1/v1"))
            .unwrap();
    }
    let start = call("stable-start", start_args("long"));
    let first = invoke(&harness, "owner", &start).await.unwrap();
    assert!(value(&first).get("workspace_root").is_none());
    let id = first.execution_id.unwrap();
    ready(&executor, &id).await;
    assert_eq!(
        executor.receipt(&id).unwrap().unwrap().workspace_root.as_deref(),
        executor.workspace().root().to_str(),
    );
    let backends = invoke(&harness, "owner", &call("backends", json!({"action":"backends"})))
        .await.unwrap();
    assert_eq!(value(&backends)["backends"][0]["workspace_root"], ".");
    assert_eq!(executor.backend_capabilities().unwrap()[0].workspace_root,
        executor.workspace().root().to_str().unwrap());
    let duplicate = invoke(&harness, "owner", &start).await.unwrap();
    assert_eq!(duplicate.execution_id.as_deref(), Some(id.as_str()));
    assert_eq!(
        fs::read(executor.workspace().root().join("effect")).unwrap(),
        b"once"
    );
    let peer = invoke(
        &harness,
        "next",
        &call("peer", json!({"action":"status","execution_id":id})),
    )
    .await
    .unwrap();
    assert!(value(&peer).get("run_id").is_none());
    assert!(value(&peer).get("workspace_root").is_none());
    assert_eq!(value(&peer)["execution_id"], id);
    for action in ["status", "output", "wait", "cancel"] {
        let denied = invoke(
            &harness,
            "foreign",
            &call("foreign-call", json!({"action":action,"execution_id":id})),
        )
        .await
        .unwrap_err();
        assert!(
            denied.to_string().contains("different Run scope"),
            "{denied}"
        );
    }
    let manual = ExecutionRequest {
        execution_id: "manual".into(),
        command: command(),
        env: [("AROS_JOB_TEST_MODE".into(), "output".into())].into(),
        ..Default::default()
    };
    executor.start(manual).unwrap();
    assert!(invoke(
        &harness,
        "owner",
        &call(
            "manual-read",
            json!({"action":"status","execution_id":"manual"})
        )
    )
    .await
    .unwrap_err()
    .to_string()
    .contains("manual execution"));
    invoke(
        &harness,
        "next",
        &call("stop", json!({"action":"cancel","execution_id":id})),
    )
    .await
    .unwrap();
    let receipt = invoke(
        &harness,
        "next",
        &call(
            "collect",
            json!({"action":"wait","execution_id":id,"wait_ms":5000}),
        ),
    )
    .await
    .unwrap();
    assert_eq!(value(&receipt)["status"], "cancelled");
    assert!(!receipt.is_error);
    executor.wait("manual", Duration::from_secs(5)).unwrap();
}

#[tokio::test]
async fn output_pages_preserve_utf8_and_expose_binary_replacement_and_cursor() {
    let (_temporary, executor, harness) = fixture();
    harness
        .submit_run(run(&executor, "reader", "p", "http://127.0.0.1:1/v1"))
        .unwrap();
    let result = invoke(&harness, "reader", &call("unicode", start_args("output")))
        .await
        .unwrap();
    let id = result.execution_id.unwrap();
    let receipt = invoke(
        &harness,
        "reader",
        &call(
            "wait",
            json!({"action":"wait","execution_id":id,"wait_ms":5000}),
        ),
    )
    .await
    .unwrap();
    assert_eq!(value(&receipt)["status"], "completed");
    let raw = executor
        .read_output(&id, OutputStream::Stdout, 0, 10000)
        .unwrap();
    let mut cursor = 0;
    let mut combined = String::new();
    let mut lossy = false;
    loop {
        let result = invoke(
            &harness,
            "reader",
            &call(
                "read",
                json!({"action":"output","execution_id":id,"offset":cursor,"max_bytes":4}),
            ),
        )
        .await
        .unwrap();
        let result = value(&result);
        let page = &result["output"];
        combined.push_str(page["text"].as_str().unwrap());
        lossy |= page["lossy"].as_bool().unwrap();
        let next = page["next_offset"].as_u64().unwrap();
        assert!(next > cursor || page["eof"] == true);
        cursor = next;
        if page["eof"] == true {
            break;
        }
    }
    assert!(lossy);
    assert_eq!(combined, String::from_utf8_lossy(&raw.data));
    assert!(combined.contains("研究🙂"));
    assert_eq!(cursor, raw.total_bytes);
    let invalid = invoke(
        &harness,
        "reader",
        &call(
            "bad-cursor",
            json!({"action":"output","execution_id":id,"offset":cursor+1})
        )
    )
    .await
    .unwrap();
    assert!(invalid.is_error);
    let invalid = value(&invalid);
    assert_eq!(invalid["status"], "completed");
    assert_eq!(invalid["output"], Value::Null);
    assert_eq!(invalid["output_errors"]["stdout"]["code"], "invalid_request");
}

#[tokio::test]
async fn late_completion_gets_a_new_inbox_cursor_and_collect_does_not_acknowledge() {
    let (_temporary, executor, harness) = fixture();
    harness.submit_run(run(&executor, "owner", "p", "http://127.0.0.1:1/v1")).unwrap();
    harness.submit_run(run(&executor, "peer", "p", "http://127.0.0.1:1/v1")).unwrap();
    let slow=invoke(&harness,"owner",&call("old-slow",start_args("long"))).await.unwrap().execution_id.unwrap();
    ready(&executor,&slow).await;
    let fast=invoke(&harness,"owner",&call("new-fast",start_args("output"))).await.unwrap().execution_id.unwrap();
    executor.wait(&fast,Duration::from_secs(5)).unwrap();
    harness.refresh_jobs().unwrap();
    let page=harness.job_inbox(None,0,10).unwrap();
    assert_eq!(page.items.len(),1);
    assert_eq!(page.items[0].receipt.execution_id,fast);
    let collected=invoke(&harness,"owner",&call("collect-fast",json!({"action":"collect","execution_id":fast}))).await.unwrap();
    assert_eq!(value(&collected)["ready"],true);
    assert!(value(&collected)["stdout_output"]["text"].as_str().unwrap().contains("研究🙂"));
    assert_eq!(harness.job_inbox(None,0,10).unwrap().items[0].delivery_id,page.items[0].delivery_id);
    assert!(harness.deliver_job(&page.items[0].delivery_id,aros_protocol::JobDeliveryRequest{command_id:"steal-from-active".into(),target_run_id:"peer".into()}).is_err());
    let delivered = harness.deliver_job(&page.items[0].delivery_id, aros_protocol::JobDeliveryRequest {
        command_id: "deliver-to-owner".into(), target_run_id: "owner".into(),
    }).unwrap();
    assert_eq!(delivered.receipt.workspace_root.as_deref(), executor.workspace().root().to_str());
    let event = harness.read_events("owner", 0, 100).unwrap().into_iter()
        .find(|event| event.data["job_delivery_id"] == delivered.delivery_id).unwrap();
    let message: Message = serde_json::from_value(event.data["message"].clone()).unwrap();
    let ContentBlock::Text { text } = &message.content[0] else { panic!("job observation text"); };
    let observation: Value = serde_json::from_str(text).unwrap();
    assert!(observation["receipt"].get("workspace_root").is_none());
    for key in ["delivery_id", "origin_run_id", "origin_tool_call_id"] {
        assert!(observation.get(key).is_none());
    }
    assert_eq!(observation["receipt"]["execution_id"], fast);
    assert!(observation["stdout"]["text"].as_str().unwrap().contains("研究🙂"));
    executor.cancel(&slow).unwrap(); executor.wait(&slow,Duration::from_secs(5)).unwrap();
    harness.refresh_jobs().unwrap();
    let later=harness.job_inbox(None,page.next_after,10).unwrap();
    assert_eq!(later.items.len(),1);
    assert_eq!(later.items[0].receipt.execution_id,slow);
    assert!(later.next_after>page.next_after);
}

#[tokio::test]
async fn declared_python_encoding_matches_shell_pages_collect_and_inbox_without_changing_bytes() {
    let (_temporary, executor, harness) = fixture();
    harness.submit_run(run(&executor, "encoding-reader", "p", "http://127.0.0.1:1/v1")).unwrap();
    let python = std::env::var("AROS_TEST_PYTHON")
        .unwrap_or_else(|_| if cfg!(windows) { "python" } else { "python3" }.into());
    let output = "start研究输出end\n";
    let emitted = if cfg!(windows) { output.replace('\n', "\r\n") } else { output.to_owned() };
    let script = format!("import sys\nsys.stdout.write({})\nsys.stderr.write('诊断信息')\n", serde_json::to_string(output).unwrap());
    let started = invoke(&harness, "encoding-reader", &call("declared-encoding", json!({
        "action":"start", "command":[python,"-c",script],
        "env":{"PYTHONIOENCODING":"gbk"}, "timeout_ms":15000
    }))).await.unwrap();
    let id = started.execution_id.unwrap();
    let receipt = executor.wait(&id, Duration::from_secs(20)).unwrap();
    assert_eq!(receipt.exit_code, Some(0), "{receipt:?}");
    let raw = executor.read_output(&id, OutputStream::Stdout, 0, 8192).unwrap();
    let (expected, _, error) = encoding_rs::GBK.encode(&emitted);
    assert!(!error);
    assert_eq!(raw.data, expected.as_ref());

    let shell = harness.execution_result(&call("shell-projection", json!({})), receipt).unwrap();
    assert_eq!(value(&shell)["stdout"], emitted);
    assert_eq!(value(&shell)["stderr"], "诊断信息");
    assert_eq!(value(&shell)["stdout_encoding"], "GBK");
    assert_eq!(value(&shell)["stdout_lossy"], false);
    let mut text = String::new();
    let mut cursor = 0;
    loop {
        let result = invoke(&harness, "encoding-reader", &call("page", json!({
            "action":"output", "execution_id":id, "offset":cursor, "max_bytes":4
        }))).await.unwrap();
        let page = &value(&result)["output"];
        assert_eq!(page["encoding"], "GBK");
        assert_eq!(page["lossy"], false);
        text.push_str(page["text"].as_str().unwrap());
        let next = page["next_offset"].as_u64().unwrap();
        assert!(next > cursor || page["eof"] == true);
        cursor = next;
        if page["eof"] == true { break; }
    }
    assert_eq!(text, emitted);
    assert_eq!(cursor, raw.total_bytes);
    let collected = invoke(&harness, "encoding-reader", &call("collect", json!({"action":"collect", "execution_id":id}))).await.unwrap();
    assert_eq!(value(&collected)["stdout_output"]["text"], emitted);
    harness.refresh_jobs().unwrap();
    let inbox = harness.job_inbox(None, 0, 10).unwrap();
    assert_eq!(inbox.items.len(), 1);
    let delivered = harness.deliver_job(&inbox.items[0].delivery_id, aros_protocol::JobDeliveryRequest {
        command_id:"deliver-encoded".into(), target_run_id:"encoding-reader".into()
    }).unwrap();
    assert_eq!(delivered.stdout.data, raw.data);
    let event = harness.read_events("encoding-reader", 0, 100).unwrap().into_iter()
        .find(|event| event.data["job_delivery_id"] == delivered.delivery_id).unwrap();
    let message: Message = serde_json::from_value(event.data["message"].clone()).unwrap();
    let ContentBlock::Text { text } = &message.content[0] else { panic!("text observation"); };
    let observation: Value = serde_json::from_str(text).unwrap();
    assert_eq!(observation["stdout"]["text"], emitted);
    assert_eq!(observation["stdout"]["encoding"], "GBK");
    assert_eq!(observation["stdout"]["lossy_utf8"], false);
    assert_eq!(executor.read_output(&id, OutputStream::Stdout, 0, 8192).unwrap().data, raw.data);
}

#[tokio::test]
async fn retained_job_result_still_creates_a_successor_after_execution_files_move() {
    let (temporary, executor, harness) = fixture();
    harness.submit_run(run(&executor, "retained-owner", "p", "http://127.0.0.1:1/v1")).unwrap();
    let started = invoke(&harness, "retained-owner", &call("retained-output", start_args("output"))).await.unwrap();
    let id = started.execution_id.unwrap();
    executor.wait(&id, Duration::from_secs(10)).unwrap();
    harness.refresh_jobs().unwrap();
    let published = harness.job_inbox(None, 0, 10).unwrap().items.remove(0);
    let stopped = harness.cancel("retained-owner").unwrap();
    assert_eq!(stopped.status, aros_protocol::RunStatus::Cancelled);
    fs::rename(temporary.path().join("execution/executions").join(&id), temporary.path().join("moved-execution")).unwrap();
    assert!(executor.execution_request(&id).is_err());
    let successor = harness.submit_command(aros_protocol::CreateRunRequest {
        command_id:"continue-retained-result".into(),
        spec:run(&executor, "retained-successor", "p", "http://127.0.0.1:1/v1"),
        initial_job_deliveries:vec![published.delivery_id.clone()],
        initial_context_refresh: None,
    }).unwrap();
    assert_eq!(successor.status, aros_protocol::RunStatus::Ready);
    let message = successor.messages.iter().find(|message| message.message_id == published.delivery_id).unwrap();
    let ContentBlock::Text { text } = &message.content[0] else { panic!("retained text result"); };
    let observation: Value = serde_json::from_str(text).unwrap();
    assert!(observation["stdout"]["text"].as_str().unwrap().contains("研究🙂"));
    assert_eq!(observation["stdout"]["encoding"], "UTF-8");
    let delivered = harness.job_result(&published.delivery_id).unwrap();
    assert_eq!(delivered.receipt, published.receipt);
    assert_eq!(delivered.stdout, published.stdout);
    assert_eq!(delivered.stderr, published.stderr);
    assert!(temporary.path().join("moved-execution/stdout").is_file());
}

#[tokio::test]
async fn bounded_wait_observes_pause_without_cancelling_background_work() {
    let (_temporary, executor, harness) = fixture();
    harness
        .submit_run(run(&executor, "waiter", "p", "http://127.0.0.1:1/v1"))
        .unwrap();
    let result = invoke(&harness, "waiter", &call("long", start_args("long")))
        .await
        .unwrap();
    let id = result.execution_id.unwrap();
    ready(&executor, &id).await;
    let started = Instant::now();
    let observed = invoke(
        &harness,
        "waiter",
        &call(
            "short",
            json!({"action":"wait","execution_id":id,"wait_ms":20}),
        ),
    )
    .await
    .unwrap();
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(value(&observed)["status"], "running");
    let waiting = {
        let harness = harness.clone();
        let id = id.clone();
        tokio::spawn(async move {
            invoke(
                &harness,
                "waiter",
                &call(
                    "waiting",
                    json!({"action":"wait","execution_id":id,"wait_ms":30000}),
                ),
            )
            .await
        })
    };
    tokio::time::sleep(Duration::from_millis(20)).await;
    harness.pause("waiter").unwrap();
    let result = tokio::time::timeout(Duration::from_secs(2), waiting)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(value(&result)["wait_interrupted"], true);
    assert_eq!(
        executor.receipt(&id).unwrap().unwrap().status,
        ExecutionStatus::Running
    );
    invoke(
        &harness,
        "waiter",
        &call("cancel", json!({"action":"cancel","execution_id":id})),
    )
    .await
    .unwrap();
    executor.wait(&id, Duration::from_secs(5)).unwrap();
}

async fn read_request(socket: &mut TcpStream) -> Value {
    let mut bytes = Vec::new();
    let headers_end = loop {
        let mut block = [0; 4096];
        let count = socket.read(&mut block).await.unwrap();
        assert!(count > 0);
        bytes.extend_from_slice(&block[..count]);
        if let Some(at) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
            break at + 4;
        }
    };
    let length: usize = String::from_utf8_lossy(&bytes[..headers_end])
        .lines()
        .find_map(|line| {
            line.to_ascii_lowercase()
                .strip_prefix("content-length:")
                .map(|size| size.trim().parse().unwrap())
        })
        .unwrap();
    while bytes.len() < headers_end + length {
        let mut block = [0; 4096];
        let count = socket.read(&mut block).await.unwrap();
        assert!(count > 0);
        bytes.extend_from_slice(&block[..count]);
    }
    serde_json::from_slice(&bytes[headers_end..headers_end + length]).unwrap()
}

fn last_tool(request: &Value) -> Value {
    let message = request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|message| message["role"] == "tool")
        .unwrap();
    // Text transports append current usage after the tool's JSON result.
    serde_json::Deserializer::from_str(message["content"].as_str().unwrap())
        .into_iter::<Value>()
        .next().unwrap().unwrap()
}

fn assert_command_parameters(request: &Value) {
    let functions = request["tools"].as_array().unwrap();
    let command = |name: &str| {
        let tool = functions.iter().find(|tool| tool["function"]["name"] == name).unwrap();
        &tool["function"]["parameters"]["properties"]["command"]
    };
    let field = command("shell");
    assert_eq!(field, command("job"));
    assert_eq!(field["type"], "array");
    assert_eq!(field["items"]["type"], "string");
    assert_eq!(field["minItems"], 1);
    let examples = field["description"].as_str().unwrap();
    for argv in [r#"["python3","-c","#, r#"["sh","-c","#, r#"["powershell.exe","-NoProfile","-Command","#] {
        assert!(examples.contains(argv), "{examples}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn actual_background_start_allows_next_model_turn_output_and_cancellation() {
    let (_temporary, executor, harness) = fixture();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let observed_executor = executor.clone();
    let server = tokio::spawn(async move {
        let mut id = String::new();
        for turn in 0..6 {
            let (mut socket, _) = listener.accept().await.unwrap();
            let request = read_request(&mut socket).await;
            let arguments = match turn {
                0 => {
                    assert_command_parameters(&request);
                    start_args("long")
                }
                1 => {
                    let result = last_tool(&request);
                    id = result["execution_id"].as_str().unwrap().into();
                    assert!(matches!(
                        result["status"].as_str(),
                        Some("queued" | "running")
                    ));
                    ready(&observed_executor, &id).await;
                    assert_eq!(
                        observed_executor.receipt(&id).unwrap().unwrap().status,
                        ExecutionStatus::Running
                    );
                    json!({"action":"output","execution_id":id})
                }
                2 => {
                    assert!(last_tool(&request)["output"]["text"]
                        .as_str()
                        .unwrap()
                        .contains("READY 研究🙂"));
                    json!({"action":"status","execution_id":id})
                }
                3 => {
                    assert_eq!(last_tool(&request)["status"], "running");
                    json!({"action":"cancel","execution_id":id})
                }
                4 => json!({"action":"wait","execution_id":id,"wait_ms":5000}),
                5 => {
                    assert_eq!(last_tool(&request)["status"], "cancelled");
                    Value::Null
                }
                _ => unreachable!(),
            };
            let (message, finish) = if turn == 5 {
                (
                    json!({"role":"assistant","content":"Continued while computation ran, read output and cancelled it."}),
                    "stop",
                )
            } else {
                (
                    json!({"role":"assistant","content":null,"tool_calls":[{"id":format!("provider-{turn}"),"type":"function","function":{"name":"job","arguments":arguments.to_string()}}]}),
                    "tool_calls",
                )
            };
            let body = json!({"id":format!("reply-{turn}"),"choices":[{"index":0,"message":message,"finish_reason":finish}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}).to_string();
            socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).as_bytes()).await.unwrap();
        }
        id
    });
    let mut spec = run(&executor, "model-background", "p", &url);
    spec.tools = crate::tools::default_tools();
    harness.submit_run(spec).unwrap();
    let completed =
        tokio::time::timeout(Duration::from_secs(12), harness.drive("model-background"))
            .await
            .unwrap()
            .unwrap();
    assert_eq!(completed.status, RunStatus::Completed, "{completed:?}");
    assert_eq!(completed.turn_count, 6);
    let id = server.await.unwrap();
    assert_eq!(
        executor.receipt(&id).unwrap().unwrap().status,
        ExecutionStatus::Cancelled
    );
    assert_eq!(
        fs::read(executor.workspace().root().join("effect")).unwrap(),
        b"once"
    );
}

async fn tool_reply(socket: &mut TcpStream, provider_id: &str, name: &str, arguments: Value) {
    let body = json!({"id":provider_id,"choices":[{"index":0,"message":{
        "role":"assistant","content":null,"tool_calls":[{"id":provider_id,"type":"function",
            "function":{"name":name,"arguments":arguments.to_string()}}]},"finish_reason":"tool_calls"}],
        "usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}).to_string();
    socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).as_bytes()).await.unwrap();
}

fn run_with_human_wait(executor: &LocalExecutor, id: &str, url: &str) -> RunSpec {
    let mut spec = run(executor, id, "shared-project", url);
    spec.tools.push(
        crate::tools::builtin_tools()
            .into_iter()
            .find(|tool| tool.name == "ask")
            .unwrap(),
    );
    spec
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelling_run_collects_preparation_after_its_tool_has_returned() {
    let (_temporary, executor, harness) = fixture();
    harness
        .bind_environment_preparer(Arc::new(|_| {
            Ok(ExecutionRequest {
                command: command(),
                env: [("AROS_JOB_TEST_MODE".into(), "long".into())].into(),
                timeout_ms: Some(10_000),
                ..Default::default()
            })
        }))
        .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let observed = executor.clone();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        read_request(&mut socket).await;
        tool_reply(
            &mut socket,
            "prepare-environment",
            "job",
            json!({
                "action":"environment_prepare",
                "preparation":{"id":"scientific","version":"1","destination":"usr/scientific"}
            }),
        )
        .await;
        let (mut socket, _) = listener.accept().await.unwrap();
        let request = read_request(&mut socket).await;
        let result = last_tool(&request);
        let id = result["execution_id"]
            .as_str()
            .unwrap_or_else(|| panic!("{result}"))
            .to_owned();
        ready(&observed, &id).await;
        tool_reply(
            &mut socket,
            "wait-for-human",
            "ask",
            json!({"question":"Continue?"}),
        )
        .await;
        id
    });
    harness
        .submit_run(run_with_human_wait(&executor, "preparation-run", &url))
        .unwrap();
    assert_eq!(
        harness.drive("preparation-run").await.unwrap().status,
        RunStatus::Waiting
    );
    let execution_id = server.await.unwrap();
    harness.pause("preparation-run").unwrap();
    assert_eq!(
        executor.receipt(&execution_id).unwrap().unwrap().status,
        ExecutionStatus::Running
    );
    let saved_messages = harness.get_run("preparation-run").unwrap().messages;
    harness.cancel("preparation-run").unwrap();
    let cancelled = tokio::time::timeout(Duration::from_secs(5), harness.drive("preparation-run"))
        .await
        .unwrap()
        .unwrap();
    let receipt = executor.receipt(&execution_id).unwrap().unwrap();
    // Clean up the owned fixture even when a regression leaves it running.
    if !receipt.status.is_terminal() {
        executor.cancel(&execution_id).unwrap();
        executor
            .wait(&execution_id, Duration::from_secs(5))
            .unwrap();
    }
    assert_eq!(cancelled.status, RunStatus::Cancelled);
    assert_eq!(receipt.status, ExecutionStatus::Cancelled);
    assert!(receipt.completed_at.is_some());
    assert_eq!(cancelled.messages, saved_messages);
    assert_eq!(
        fs::read(executor.workspace().root().join("effect")).unwrap(),
        b"once"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelling_observer_preserves_owner_job_and_owner_cancel_collects_completed_start() {
    let (_temporary, executor, harness) = fixture();
    let owner_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let owner_url = format!("http://{}/v1", owner_listener.local_addr().unwrap());
    let owner_executor = executor.clone();
    let owner_server = tokio::spawn(async move {
        let (mut socket, _) = owner_listener.accept().await.unwrap();
        read_request(&mut socket).await;
        tool_reply(&mut socket, "start-owner", "job", start_args("long")).await;
        let (mut socket, _) = owner_listener.accept().await.unwrap();
        let request = read_request(&mut socket).await;
        let started = last_tool(&request);
        let id = started["execution_id"].as_str().unwrap().to_string();
        ready(&owner_executor, &id).await;
        tool_reply(
            &mut socket,
            "owner-waits",
            "ask",
            json!({"question":"Continue the background experiment?"}),
        )
        .await;
        id
    });
    let mut owner_spec = run_with_human_wait(&executor, "owner-run", &owner_url);
    owner_spec.domain.session_id = Some("owner-session".into());
    owner_spec.domain.loop_id = Some("owner-loop".into());
    harness.submit_run(owner_spec).unwrap();
    let owner = harness.drive("owner-run").await.unwrap();
    assert_eq!(owner.status, RunStatus::Waiting);
    let id = owner_server.await.unwrap();

    let observer_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let observer_url = format!("http://{}/v1", observer_listener.local_addr().unwrap());
    let observed_id = id.clone();
    let observer_server = tokio::spawn(async move {
        for step in 0..3 {
            let (mut socket, _) = observer_listener.accept().await.unwrap();
            let request = read_request(&mut socket).await;
            match step {
                0 => {
                    tool_reply(
                        &mut socket,
                        "observe-status",
                        "job",
                        json!({"action":"status","execution_id":observed_id}),
                    )
                    .await
                }
                1 => {
                    let receipt = last_tool(&request);
                    assert!(receipt.get("run_id").is_none());
                    assert_eq!(receipt["execution_id"], observed_id);
                    assert_eq!(receipt["status"], "running");
                    tool_reply(
                        &mut socket,
                        "observe-output",
                        "job",
                        json!({"action":"output","execution_id":observed_id}),
                    )
                    .await;
                }
                2 => {
                    assert!(last_tool(&request)["output"]["text"]
                        .as_str()
                        .unwrap()
                        .contains("READY"));
                    tool_reply(
                        &mut socket,
                        "observer-waits",
                        "ask",
                        json!({"question":"Need another observation?"}),
                    )
                    .await;
                }
                _ => unreachable!(),
            }
        }
    });
    let mut observer_spec = run_with_human_wait(&executor, "observer-run", &observer_url);
    observer_spec.domain.session_id = Some("observer-session".into());
    observer_spec.domain.loop_id = Some("observer-loop".into());
    let observer_scope = observer_spec.scope.clone();
    harness.submit_run(observer_spec).unwrap();
    let observer = harness.drive("observer-run").await.unwrap();
    assert_eq!(observer.status, RunStatus::Waiting);
    observer_server.await.unwrap();
    let original_pid = executor.receipt(&id).unwrap().unwrap().pid;
    for (command, action) in [
        ("pause-observer", aros_protocol::RunDomainAction::Pause),
        ("resume-observer", aros_protocol::RunDomainAction::Resume),
    ] {
        harness.control_domain(aros_protocol::RunDomainControlRequest {
            command_id: command.into(),
            scope: observer_scope.clone(),
            session_id: "observer-session".into(),
            action,
            ..Default::default()
        }).unwrap();
        let receipt = executor.wait(&id, Duration::from_millis(100)).unwrap();
        assert_eq!(receipt.status, ExecutionStatus::Running, "{command}");
        assert_eq!(receipt.pid, original_pid);
    }
    for origin_run_id in [None, Some("observer-run".into())] {
        harness.control_jobs(aros_protocol::JobControlRequest {
            command_id: format!("cancel-observer-jobs-{}", origin_run_id.as_deref().unwrap_or("loop")),
            execution_ids: None,
            scope: observer_scope.clone(),
            session_id: "observer-session".into(),
            loop_id: Some("observer-loop".into()),
            origin_run_id,
            action: aros_protocol::JobControlAction::Cancel,
        }).unwrap();
        let receipt = executor.wait(&id, Duration::from_millis(100)).unwrap();
        assert_eq!(receipt.status, ExecutionStatus::Running);
        assert_eq!(receipt.pid, original_pid);
    }
    harness.cancel("observer-run").unwrap();
    assert_eq!(
        harness.drive("observer-run").await.unwrap().status,
        RunStatus::Cancelled
    );
    assert_eq!(
        executor
            .wait(&id, Duration::from_millis(150))
            .unwrap()
            .status,
        ExecutionStatus::Running
    );

    harness.cancel("owner-run").unwrap();
    let cancelled = tokio::time::timeout(Duration::from_secs(5), harness.drive("owner-run"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(cancelled.status, RunStatus::Cancelled);
    let receipt = executor.receipt(&id).unwrap().unwrap();
    assert_eq!(receipt.status, ExecutionStatus::Cancelled);
    assert_eq!(receipt.run_id.as_deref(), Some("owner-run"));
    assert!(receipt.completed_at.is_some());
    assert_eq!(
        fs::read(executor.workspace().root().join("effect")).unwrap(),
        b"once"
    );
}
