use super::*;

fn conversation() -> Value {
    json!([
        {"role":"user","content":"Continue the experiment"},
        {"role":"assistant","content":"","reasoning_content":"Retain this reasoning exactly.",
            "tool_calls":[{"id":"original-call","type":"function",
                "function":{"name":"read_file","arguments":"{\"path\":\"result.txt\"}"}}]},
        {"role":"tool","tool_call_id":"original-call","content":"Saved result"},
        {"role":"assistant","content":"","tool_calls":[{"id":"second-call","type":"function",
            "function":{"name":"read_file","arguments":"{\"path\":\"notes.txt\"}"}}]},
        {"role":"tool","tool_call_id":"second-call","content":"Saved notes"},
        {"role":"assistant","content":"A prior answer","reasoning_content":null},
        {"role":"user","content":"Explain the result"}
    ])
}

#[test]
fn reasoning_content_projection_preserves_history_and_native_dialect() {
    for (provider, thinking, tools, original_reasoning, normalized) in [
        ("openai_compatible", None, true, true, true),
        ("openai", Some("enabled"), true, false, true),
        ("openai_compatible", Some("disabled"), true, true, false),
        ("openai_compatible", Some("enabled"), false, true, false),
        ("openai_compatible", None, true, false, false),
        ("anthropic", Some("enabled"), true, true, false),
        ("openai_responses", None, true, true, false),
    ] {
        let model = ModelConfig {provider: provider.into(), ..Default::default()};
        let mut body = json!({"model":"configured-model","messages":conversation()});
        if let Some(thinking) = thinking {
            body["thinking"] = json!({"type":thinking});
        }
        if tools {
            body["tools"] = json!([{"type":"function","function":{
                "name":"read_file","parameters":{"type":"object"}}}]);
        }
        if !original_reasoning {
            for message in body["messages"].as_array_mut().unwrap() {
                message.as_object_mut().unwrap().remove("reasoning_content");
            }
        }
        let prepared = ModelClient::prepare_transport_body(&model, body.clone()).unwrap();
        let mut expected = body["messages"].clone();
        if normalized {
            expected[3]["reasoning_content"] = json!("");
            expected[5]["reasoning_content"] = json!("");
            if !original_reasoning {
                expected[1]["reasoning_content"] = json!("");
            }
        }
        assert_eq!(prepared["messages"], expected, "{provider} {thinking:?}");
        assert_eq!(prepared["thinking"], body["thinking"]);
        assert_eq!(prepared["tools"], body["tools"]);
        assert_eq!(ModelClient::prepare_transport_body(&model, prepared.clone()).unwrap(), prepared);
    }
}

#[tokio::test]
async fn reasoning_content_resume_preserves_original_turn_and_failed_request() {
    use crate::{Harness, HarnessError};
    use aros_execution::LocalExecutor;
    use aros_protocol::RunStatus;

    let (url, requests, server_task) =
        server(vec![Plan::json(final_chat()), Plan::json(final_chat())]).await;
    for (index, streaming) in [false, true].into_iter().enumerate() {
        let root = tempfile::tempdir().unwrap();
        let executor = Arc::new(LocalExecutor::open(
            root.path().join("workspace"), root.path().join("execution")).unwrap());
        let database = root.path().join("harness.sqlite");
        let harness = Harness::open(&database, executor.clone()).unwrap();
        let mut spec = spec("openai_compatible", url.clone());
        spec.run_id = "retained-reasoning".into();
        spec.scope = aros_protocol::Scope {
            user_id:"owner".into(), workspace_id:"workspace".into(), ..Default::default()
        };
        spec.workspace_root = executor.workspace().root().to_string_lossy().into();
        spec.model.provider_options.insert("streaming".into(), json!(streaming));
        spec.model.extra_body.insert("thinking".into(), json!({"type":"enabled"}));
        harness.submit_run(spec.clone()).unwrap();
        assert!(!harness.should_stop(&spec.run_id).unwrap());
        let mut legacy = ModelClient::request_body(&spec, &spec.messages).unwrap();
        legacy["messages"] = conversation();
        legacy["stream"] = json!(streaming);
        let state = harness.get_run(&spec.run_id).unwrap();
        let (turn, attempt) = harness.begin_attempt(
            &spec.run_id, state.revision, None, &legacy, &spec.model).unwrap().unwrap();
        let error = HarnessError::Model {
            code:"invalid_request".into(), message:"reasoning_content is required".into(),
            retryable:false, retry_after_ms:None, details:Default::default(),
        };
        harness.record_attempt_error(&spec.run_id, &turn, &attempt, &error, "failed").unwrap();
        let state = harness.get_run(&spec.run_id).unwrap();
        harness.wait_error_if_current(
            &spec.run_id, state.revision, "model_error", error.info()).unwrap();
        let before = harness.get_run(&spec.run_id).unwrap();
        drop(harness);

        let resumed = Harness::open(&database, executor).unwrap();
        assert_eq!(resumed.pending_turn(&spec.run_id).unwrap().unwrap().1, legacy);
        resumed.resume(&spec.run_id).unwrap();
        let completed = tokio::time::timeout(
            Duration::from_secs(5), resumed.drive(&spec.run_id)).await.unwrap().unwrap();
        assert_eq!(completed.status, RunStatus::Completed);
        assert_eq!(completed.turn_count, before.turn_count);
        assert_eq!(serde_json::to_value(&completed.spec).unwrap(),
            serde_json::to_value(&before.spec).unwrap());
        assert_eq!(&completed.messages[..before.messages.len()], &before.messages);
        assert_eq!(resumed.read_model_attempt(&spec.run_id, &attempt).unwrap().request, legacy);
        let db = rusqlite::Connection::open(&database).unwrap();
        let attempts: (u64, u64) = db.query_row(
            "SELECT count(*),count(DISTINCT turn_id) FROM model_attempts", [],
            |row| Ok((row.get(0)?, row.get(1)?))).unwrap();
        assert_eq!(attempts, (2, 1));
        let saved: String = db.query_row(
            "SELECT request FROM model_attempts WHERE attempt_id<>?1", [&attempt],
            |row| row.get(0)).unwrap();
        let sent = requests.lock().unwrap()[index].body.clone();
        assert_eq!(serde_json::from_str::<Value>(&saved).unwrap(), sent);
        for message_index in [0, 1, 2, 4, 6] {
            assert_eq!(sent["messages"][message_index], legacy["messages"][message_index]);
        }
        assert_eq!(sent["messages"][3]["reasoning_content"], "");
        assert_eq!(sent["messages"][5]["reasoning_content"], "");
        assert_eq!(sent["messages"][3]["tool_calls"], legacy["messages"][3]["tool_calls"]);
        assert_eq!(db.query_row("SELECT count(*) FROM tool_calls", [],
            |row| row.get::<_, u64>(0)).unwrap(), 0);
    }
    server_task.await.unwrap();
    assert_eq!(requests.lock().unwrap().len(), 2);
}
