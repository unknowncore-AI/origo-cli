use super::*;
use crate::model::{ModelClient, ModelReply};
use aros_execution::LocalExecutor;
use std::{collections::BTreeMap, sync::Arc};

fn spec(executor: &LocalExecutor, id: &str) -> RunSpec {
    RunSpec {
        run_id: id.into(),
        scope: Scope {
            user_id: "owner".into(),
            workspace_id: "research".into(),
            ..Default::default()
        },
        model: ModelConfig {
            base_url: "http://127.0.0.1:1".into(),
            model: "never-called".into(),
            max_output_tokens: Some(1000),
            ..Default::default()
        },
        workspace_root: executor.workspace().root().to_string_lossy().into_owned(),
        tools: default_tools(),
        messages: vec![Message::text(
            "goal",
            MessageRole::User,
            "Read the original research",
        )],
        ..Default::default()
    }
}

fn call(id: &str, name: &str, arguments: Value) -> ToolCall {
    ToolCall {
        tool_call_id: id.into(),
        provider_call_id: Some(format!("provider-{id}")),
        name: name.into(),
        arguments,
        ..Default::default()
    }
}

// Exercise the real tool ledger/dispatcher without a model or network request.
fn commit_calls(harness: &Harness, id: &str, calls: Vec<ToolCall>) {
    assert!(!harness.should_stop(id).unwrap());
    let before = harness.get_run(id).unwrap();
    let (turn, attempt) = harness
        .begin_attempt(id, before.revision, None, &json!({}), &before.spec.model)
        .unwrap()
        .unwrap();
    let mut message = Message::text(format!("calls-{id}"), MessageRole::Assistant, "");
    message.tool_calls = calls;
    harness
        .commit_reply(
            id,
            &turn,
            &attempt,
            &ModelReply {
                raw: json!({"fixture":"permission dispatch"}),
                message,
                usage: Usage::default(),
                finish_reason: "tool_calls".into(),
            },
        )
        .unwrap();
}

fn results(harness: &Harness, id: &str) -> BTreeMap<String, ToolResult> {
    harness
        .read_events(id, 0, 200)
        .unwrap()
        .into_iter()
        .filter(|event| event.kind == RunEventKind::ToolCompleted)
        .map(|event| {
            let result: ToolResult = serde_json::from_value(event.data["result"].clone()).unwrap();
            (result.tool_call_id.clone(), result)
        })
        .collect()
}

fn text_of(result: &ToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn pause_before_tool_registration_prevents_new_file_work() {
    let root = tempfile::tempdir().unwrap();
    let executor = Arc::new(LocalExecutor::open(root.path().join("workspace"), root.path().join("execution")).unwrap());
    let harness = Harness::open(root.path().join("harness.sqlite"), executor.clone()).unwrap();
    harness.submit_run(spec(&executor, "paused")).unwrap();
    harness.pause("paused").unwrap();
    let progress = harness.invoke_tool("paused", &call("after-pause", "search", json!({"pattern":"needle"}))).await.unwrap();
    assert!(matches!(progress, ToolProgress::Waiting));
    assert_eq!(harness.get_run("paused").unwrap().status, RunStatus::Paused);
}

#[tokio::test]
async fn restricted_tools_preserve_reads_and_scoped_writes_without_external_effects() {
    let root = tempfile::tempdir().unwrap();
    let executor = Arc::new(
        LocalExecutor::open(root.path().join("workspace"), root.path().join("execution")).unwrap(),
    );
    executor
        .workspace()
        .ensure_directory("Sessions/main/workspace")
        .unwrap();
    executor
        .workspace()
        .ensure_directory("Sessions/main/copilot")
        .unwrap();
    executor
        .workspace()
        .write(
            "Sessions/main/workspace/source.txt",
            b"original research",
            None,
        )
        .unwrap();
    let path = root.path().join("harness.sqlite");
    let harness = Harness::open(&path, executor.clone()).unwrap();
    let mut run = spec(&executor, "restricted");
    run.domain = DomainRef {
        kind: DomainKind::Observer,
        id: "conversation".into(),
        session_id: Some("main".into()),
        ..Default::default()
    };
    run.working_directory = "Sessions/main/copilot".into();
    run.write_scope = Some(WorkspaceWriteScope {
        roots: vec![run.working_directory.clone()],
    });
    run.allowed_tools = Some(vec!["read".into(), "write".into(), "edit".into()]);
    for name in ["external_action", "mcp_registered_mutation", "read_file"] {
        run.tools.push(ToolSpec {
            name: name.into(),
            description: "Retained Main schema".into(),
            input_schema: json!({"type":"object"}),
        });
    }
    run.external_tools.push("external_action".into());
    harness.submit_run(run.clone()).unwrap();
    drop(harness);
    let harness = Harness::open(&path, executor.clone()).unwrap();
    assert_eq!(harness.get_run("restricted").unwrap().spec, run);
    commit_calls(
        &harness,
        "restricted",
        vec![
            call("read-ok", "read", json!({"path":"../workspace/source.txt"})),
            call(
                "write-ok",
                "write",
                json!({"path":"note.txt","content":"draft"}),
            ),
            call(
                "edit-ok",
                "edit",
                json!({"path":"note.txt","old":"draft","new":"checked note"}),
            ),
            call(
                "outside",
                "write",
                json!({"path":"../workspace/source.txt","content":"overwrite"}),
            ),
            call(
                "shell-denied",
                "shell",
                json!({"command":["must-not-execute"]}),
            ),
            call(
                "job-denied",
                "job",
                json!({"action":"start","command":["must-not-execute"]}),
            ),
            call(
                "files-denied",
                "files",
                json!({"action":"mkdir","path":"forbidden"}),
            ),
            call(
                "mcp-denied",
                "mcp",
                json!({"action":"request","server":"unavailable","method":"tools/call","params":{"name":"mutate"}}),
            ),
            call("registered-denied", "mcp_registered_mutation", json!({})),
            call("external-denied", "external_action", json!({})),
            call(
                "ask-denied",
                "ask",
                json!({"question":"Must not become a pending question"}),
            ),
            call(
                "alias-denied",
                "read_file",
                json!({"path":"../workspace/source.txt"}),
            ),
            call("not-offered", "unadvertised", json!({})),
        ],
    );
    assert!(harness.process_pending_tools("restricted").await.unwrap());
    let completed = results(&harness, "restricted");
    assert_eq!(completed.len(), 13);
    for id in ["read-ok", "write-ok", "edit-ok"] {
        assert!(!completed[id].is_error, "{id}: {:?}", completed[id]);
    }
    assert!(text_of(&completed["read-ok"]).contains("original research"));
    for id in [
        "shell-denied",
        "job-denied",
        "files-denied",
        "mcp-denied",
        "registered-denied",
        "external-denied",
        "ask-denied",
        "alias-denied",
    ] {
        assert!(completed[id].is_error, "{id}");
        assert!(
            text_of(&completed[id]).contains("not allowed for this Run (allowed_tools)"),
            "{id}: {:?}",
            completed[id]
        );
    }
    assert!(completed["outside"].is_error);
    assert!(text_of(&completed["outside"]).contains("write_scope"));
    assert!(text_of(&completed["not-offered"]).contains("not offered"));
    assert_eq!(
        std::fs::read(
            executor
                .workspace()
                .root()
                .join("Sessions/main/workspace/source.txt")
        )
        .unwrap(),
        b"original research"
    );
    assert_eq!(
        std::fs::read(
            executor
                .workspace()
                .root()
                .join("Sessions/main/copilot/note.txt")
        )
        .unwrap(),
        b"checked note"
    );
    assert!(!executor
        .workspace()
        .root()
        .join("Sessions/main/copilot/forbidden")
        .exists());
    assert!(executor
        .receipt_snapshot("exec-shell-denied")
        .unwrap()
        .is_none());
    assert!(executor
        .receipt_snapshot("job-job-denied")
        .unwrap()
        .is_none());
    assert!(harness.mcp_receipts(None, 10).unwrap().is_empty());
    assert!(harness.pending_tools("restricted").unwrap().is_empty());
    assert!(!harness
        .read_events("restricted", 0, 200)
        .unwrap()
        .iter()
        .any(|event| event.kind == RunEventKind::ToolRequested));
    assert_eq!(harness.get_run("restricted").unwrap().spec, run);
    assert!(harness.process_pending_tools("restricted").await.unwrap());
    assert_eq!(results(&harness, "restricted"), completed);
}

#[tokio::test]
async fn omitted_permissions_keep_existing_dispatch_and_empty_permissions_deny_all() {
    let root = tempfile::tempdir().unwrap();
    let executor = Arc::new(
        LocalExecutor::open(root.path().join("workspace"), root.path().join("execution")).unwrap(),
    );
    executor
        .workspace()
        .write("source.txt", b"retained", None)
        .unwrap();
    let harness = Harness::open(root.path().join("harness.sqlite"), executor.clone()).unwrap();
    let mut legacy = spec(&executor, "legacy");
    legacy.tools.push(ToolSpec {
        name: "external_action".into(),
        description: "Owner action".into(),
        input_schema: json!({"type":"object"}),
    });
    legacy.external_tools.push("external_action".into());
    assert!(serde_json::to_value(&legacy)
        .unwrap()
        .get("allowed_tools")
        .is_none());
    harness.submit_run(legacy).unwrap();
    commit_calls(
        &harness,
        "legacy",
        vec![
            call("legacy-read", "read", json!({"path":"source.txt"})),
            call("legacy-external", "external_action", json!({})),
        ],
    );
    assert!(!harness.process_pending_tools("legacy").await.unwrap());
    assert!(!results(&harness, "legacy")["legacy-read"].is_error);
    assert_eq!(
        harness.pending_tools("legacy").unwrap()[0].tool_call_id,
        "legacy-external"
    );

    let mut closed = spec(&executor, "closed");
    closed.allowed_tools = Some(vec![]);
    harness.submit_run(closed).unwrap();
    commit_calls(
        &harness,
        "closed",
        vec![call("closed-read", "read", json!({"path":"source.txt"}))],
    );
    assert!(harness.process_pending_tools("closed").await.unwrap());
    assert!(results(&harness, "closed")["closed-read"].is_error);
}

#[test]
fn permission_names_must_be_offered_exactly() {
    let root = tempfile::tempdir().unwrap();
    let executor =
        LocalExecutor::open(root.path().join("workspace"), root.path().join("execution")).unwrap();
    let mut run = spec(&executor, "invalid");
    run.allowed_tools = Some(vec!["read_file".into()]);
    let error = crate::commands::validate_spec(&run).unwrap_err();
    assert!(error
        .to_string()
        .contains("allowed_tools must name an offered tool"));
}

#[test]
fn execution_permissions_leave_each_provider_native_request_unchanged() {
    for provider in crate::supported_providers() {
        let (native_provider, native_data) = match provider.as_str() {
            "openai_responses" | "azure_responses" => (
                "openai_responses",
                json!({"type":"input_text","text":"native prefix"}),
            ),
            "gemini" | "vertex_gemini" => ("gemini", json!({"text":"native prefix"})),
            "bedrock_converse" => ("bedrock_converse", json!({"text":"native prefix"})),
            "ollama" => ("ollama", json!({"content":"native prefix"})),
            _ => (
                provider.as_str(),
                json!({"type":"text","text":"native prefix"}),
            ),
        };
        let mut main = RunSpec {
            model: ModelConfig {
                provider: provider.clone(),
                base_url: "http://127.0.0.1:1".into(),
                model: "never-called".into(),
                max_output_tokens: Some(1000),
                ..Default::default()
            },
            tools: default_tools(),
            messages: vec![
                Message::text("system", MessageRole::System, "Original instructions"),
                Message::text("user", MessageRole::User, "Original question"),
            ],
            ..Default::default()
        };
        if provider == "vertex_gemini" {
            main.model
                .provider_options
                .insert("project".into(), json!("fixture"));
            main.model
                .provider_options
                .insert("location".into(), json!("global"));
        }
        main.messages[1].content.push(ContentBlock::Native {
            provider: native_provider.into(),
            data: native_data,
        });
        let mut assistant = Message::text("past-call", MessageRole::Assistant, "");
        assistant.tool_calls.push(call(
            "past-write",
            "write",
            json!({"path":"result.txt","content":"completed"}),
        ));
        main.messages.push(assistant);
        let mut result = Message::text(
            "past-result",
            MessageRole::Tool,
            "Recorded successful write",
        );
        result.tool_call_id = Some("past-write".into());
        main.messages.push(result);
        let before = ModelClient::request_body(&main, &main.messages).unwrap();
        main.allowed_tools = Some(vec!["read".into()]);
        assert_eq!(
            ModelClient::request_body(&main, &main.messages).unwrap(),
            before,
            "{provider}"
        );
        main.allowed_tools = Some(vec![]);
        assert_eq!(
            ModelClient::request_body(&main, &main.messages).unwrap(),
            before,
            "{provider}"
        );
    }
}
