use super::*;

const PROVIDERS: [&str; 7] = ["openai", "anthropic", "gemini", "openai_responses", "ollama", "cohere", "bedrock_converse"];

fn declaration<'a>(provider: &str, body: &'a Value, index: usize) -> (&'a Value, &'a Value) {
    let (tool, parameters) = match provider {
        "anthropic" => (&body["tools"][index], "input_schema"),
        "gemini" => (&body["tools"][0]["functionDeclarations"][index], "parametersJsonSchema"),
        "openai_responses" => (&body["tools"][index], "parameters"),
        "bedrock_converse" => {
            let tool = &body["toolConfig"]["tools"][index]["toolSpec"];
            return (&tool["inputSchema"]["json"], &tool["description"]);
        }
        _ => (&body["tools"][index]["function"], "parameters"),
    };
    (&tool[parameters], &tool["description"])
}

fn response(provider: &str) -> Value {
    match provider {
        "anthropic" => json!({"id":"reply","type":"message","role":"assistant","content":[{"type":"text","text":"done"}],"stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":1}}),
        "gemini" => json!({"candidates":[{"content":{"role":"model","parts":[{"text":"done"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":1,"candidatesTokenCount":1,"totalTokenCount":2}}),
        "openai_responses" => json!({"id":"reply","status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"done"}]}],"usage":{"input_tokens":1,"output_tokens":1,"total_tokens":2}}),
        "ollama" => json!({"model":"configured-model","message":{"role":"assistant","content":"done"},"done":true,"done_reason":"stop","prompt_eval_count":1,"eval_count":1}),
        "cohere" => json!({"message":{"role":"assistant","content":[{"type":"text","text":"done"}]},"finish_reason":"COMPLETE","usage":{"tokens":{"input_tokens":1,"output_tokens":1}}}),
        "bedrock_converse" => json!({"output":{"message":{"role":"assistant","content":[{"text":"done"}]}},"stopReason":"end_turn","usage":{"inputTokens":1,"outputTokens":1,"totalTokens":2}}),
        _ => final_chat(),
    }
}

fn restricted_tools() -> Vec<ToolSpec> {
    let mut remote = crate::remote_tool::spec();
    remote.input_schema["properties"]["action"]["enum"] = json!(["targets","stat","list","read","download"]);
    remote.input_schema["properties"]["max_bytes"]["maximum"] = json!(4096);
    remote.input_schema["properties"]["max_bytes"]["description"] = json!("Keep this caller's source window.");
    remote.input_schema["properties"]["caller_note"] = json!({"type":"string","description":"Keep the caller's additional field."});
    remote.input_schema["required"] = json!(["action","command"]);
    let mut files = crate::file_ops::spec();
    files.input_schema["properties"]["action"]["enum"] = json!(["read_document","download"]);
    files.input_schema["properties"]["local_path"]["minLength"] = json!(3);
    vec![remote, files]
}

#[tokio::test]
async fn restricted_native_actions_reach_all_provider_requests_without_dead_fields() {
    for provider in PROVIDERS {
        let (base, requests, server_task) = server(vec![Plan::json(response(provider))]).await;
        let mut spec = spec(provider, base);
        spec.tools = restricted_tools();
        let original = serde_json::to_value(&spec).unwrap();
        let body = ModelClient::request_body(&spec, &spec.messages).unwrap();
        ModelClient::new().unwrap().complete(&spec.model, &body).await.unwrap();
        server_task.await.unwrap();
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        let (remote, description) = declaration(provider, &requests[0].body, 0);
        let properties = remote["properties"].as_object().unwrap();
        for removed in ["command","cwd","env","timeout_ms","max_output_bytes","limits","content"] {
            assert!(!properties.contains_key(removed), "{provider} retained unavailable remote field {removed}");
        }
        assert_eq!(remote["required"], json!(["action"]), "{provider}");
        assert_eq!(properties["max_bytes"]["maximum"], 4096);
        assert_eq!(properties["max_bytes"]["description"], "Keep this caller's source window.");
        assert_eq!(properties["caller_note"], spec.tools[0].input_schema["properties"]["caller_note"]);
        assert_eq!(properties["action"]["enum"], spec.tools[0].input_schema["properties"]["action"]["enum"]);
        assert!(!description.as_str().unwrap().contains("run returns"));
        assert!(!properties["local_path"]["description"].as_str().unwrap().contains("upload"));
        assert!(!properties["execution_id"]["description"].as_str().unwrap().contains("Omit for run"));
        let (files, description) = declaration(provider, &requests[0].body, 1);
        assert!(!description.as_str().unwrap().contains("upload"));
        for removed in ["source","destination","recursive","page_count","dpi","start_page"] {
            assert!(files["properties"].get(removed).is_none(), "{provider} retained unavailable files field {removed}");
        }
        for field in ["path","backend_id","execution_id","local_path"] {
            assert!(!files["properties"][field]["description"].as_str().unwrap().contains("upload"));
        }
        assert_eq!(files["properties"]["local_path"]["minLength"], 3);
        assert_eq!(serde_json::to_value(&spec).unwrap(), original);
    }
}

#[test]
fn native_tool_projection_preserves_full_catalogs_external_ownership_and_custom_descriptions() {
    for provider in PROVIDERS {
        let mut spec = spec(provider, "http://127.0.0.1:1".into());
        spec.tools = vec![crate::remote_tool::spec(), crate::file_ops::spec()];
        for external in [false, true] {
            if external {
                spec.tools = restricted_tools();
                spec.external_tools = vec!["remote_compute".into(), "files".into()];
                let mut mcp = spec.tools[0].clone();
                mcp.name = "mcp_remote_compute".into();
                spec.tools.push(mcp);
            }
            let body = ModelClient::request_body(&spec, &spec.messages).unwrap();
            for (index, tool) in spec.tools.iter().enumerate() {
                let expected = if matches!(provider, "openai" | "cohere") {
                    crate::model::tool_schema::chat_parameters(&tool.input_schema)
                } else { tool.input_schema.clone() };
                let (schema, description) = declaration(provider, &body, index);
                assert_eq!(schema, &expected, "{provider} {}", tool.name);
                assert_eq!(description, &json!(tool.description));
            }
        }
        spec.external_tools.clear();
        spec.tools = restricted_tools();
        spec.tools[0].description = "Keep this caller's remote guidance.".into();
        spec.tools[1].input_schema["properties"]["local_path"]["description"] = json!("Keep this caller's local guidance.");
        let body = ModelClient::request_body(&spec, &spec.messages).unwrap();
        assert_eq!(declaration(provider, &body, 0).1, &json!(spec.tools[0].description));
        assert_eq!(declaration(provider, &body, 1).0["properties"]["local_path"]["description"], "Keep this caller's local guidance.");
    }
}

fn restore_declaration(provider: &str, body: &mut Value, index: usize, tool: &ToolSpec) {
    let (declaration, parameters) = match provider {
        "anthropic" => (&mut body["tools"][index], "input_schema"),
        "gemini" => (&mut body["tools"][0]["functionDeclarations"][index], "parametersJsonSchema"),
        "openai_responses" => (&mut body["tools"][index], "parameters"),
        "bedrock_converse" => {
            let declaration = &mut body["toolConfig"]["tools"][index]["toolSpec"];
            declaration["inputSchema"]["json"] = tool.input_schema.clone();
            declaration["description"] = json!(tool.description);
            return;
        }
        _ => (&mut body["tools"][index]["function"], "parameters"),
    };
    declaration[parameters] = tool.input_schema.clone();
    declaration["description"] = json!(tool.description);
}

#[tokio::test]
async fn pending_native_requests_project_only_tools_and_retain_the_original_attempt() {
    use crate::{Harness, HarnessError};
    use aros_execution::LocalExecutor;
    use aros_protocol::{RunStatus, Scope};

    for provider in PROVIDERS {
        let (base, requests, server_task) = server(vec![Plan::json(response(provider))]).await;
        let root = tempfile::tempdir().unwrap();
        let executor = Arc::new(LocalExecutor::open(root.path().join("workspace"), root.path().join("execution")).unwrap());
        let database = root.path().join("harness.sqlite");
        let harness = Harness::open(&database, executor.clone()).unwrap();
        let mut spec = spec(provider, base);
        spec.run_id = "retained-schema".into();
        spec.scope = Scope { user_id: "owner".into(), workspace_id: "workspace".into(), ..Default::default() };
        spec.workspace_root = executor.workspace().root().to_string_lossy().into_owned();
        if provider == "openai" {
            spec.model.provider_options.insert("streaming".into(), json!(false));
        }
        spec.tools = restricted_tools();
        spec.external_tools = vec!["files".into()];
        let mut mcp = spec.tools[0].clone();
        mcp.name = "mcp_remote_compute".into();
        spec.tools.push(mcp);
        harness.submit_run(spec.clone()).unwrap();
        assert!(!harness.should_stop(&spec.run_id).unwrap());
        let expected = ModelClient::request_body(&spec, &spec.messages).unwrap();
        let mut legacy = expected.clone();
        for (index, tool) in spec.tools.iter().enumerate() {
            restore_declaration(provider, &mut legacy, index, tool);
        }
        let state = harness.get_run(&spec.run_id).unwrap();
        let (turn, attempt) = harness.begin_attempt(&spec.run_id, state.revision, None, &legacy, &spec.model).unwrap().unwrap();
        let error = HarnessError::InvalidRequest("retained schema request rejected".into());
        harness.record_attempt_error(&spec.run_id, &turn, &attempt, &error, "failed").unwrap();
        let state = harness.get_run(&spec.run_id).unwrap();
        harness.wait_error_if_current(&spec.run_id, state.revision, "invalid_request", error.info()).unwrap();
        let frozen = harness.get_run(&spec.run_id).unwrap();
        drop(harness);
        let database = rusqlite::Connection::open(&database).unwrap();
        let original: String = database.query_row("SELECT request FROM model_attempts WHERE attempt_id=?1", [&attempt], |row| row.get(0)).unwrap();
        let resumed = Harness::open(root.path().join("harness.sqlite"), executor).unwrap();
        assert_eq!(resumed.pending_turn(&spec.run_id).unwrap().unwrap().1, legacy);
        resumed.resume(&spec.run_id).unwrap();
        let completed = tokio::time::timeout(Duration::from_secs(5), resumed.drive(&spec.run_id)).await.unwrap().unwrap();
        server_task.await.unwrap();
        assert_eq!(completed.status, RunStatus::Completed);
        assert_eq!(completed.turn_count, 1);
        assert_eq!(&completed.messages[..frozen.messages.len()], &frozen.messages);
        assert_eq!(completed.spec, frozen.spec);
        assert_eq!(resumed.read_model_attempt(&spec.run_id, &attempt).unwrap().request, legacy);
        assert_eq!(database.query_row("SELECT request FROM model_attempts WHERE attempt_id=?1", [&attempt], |row| row.get::<_, String>(0)).unwrap(), original);
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        for index in 0..spec.tools.len() {
            assert_eq!(declaration(provider, &requests[0].body, index), declaration(provider, &expected, index), "{provider} tool {index}");
        }
        for field in ["messages", "input", "contents", "system", "systemInstruction"] {
            assert_eq!(requests[0].body.get(field), legacy.get(field), "{provider} {field}");
        }
    }
}
