use super::*;

#[tokio::test]
async fn upstream_stream_failures_retry_the_original_turn_without_repeating_tools() {
    use aros_execution::LocalExecutor;
    use aros_protocol::{RunStatus, Scope};
    use crate::{builtin_tools, Harness};

    let first = Plan::json(json!({"choices":[{"message":{"role":"assistant","tool_calls":[{
        "id":"original-write","type":"function","function":{"name":"write_file",
        "arguments":json!({"path":"result.txt","content":"retained result"}).to_string()}
    }]},"finish_reason":"tool_calls"}]}));
    let failed = Plan::sse(vec![chat(json!({"error":{
        "type":"upstream_error","message":"Upstream HTTP/2 stream failed"
    }}))]);
    let disconnected = Plan::sse(vec![chat(json!({"error":{
        "type":"provider_connection_failed",
        "message":"provider closed the stream before sending a completion marker (upstream connection ended mid-stream)"
    }}))]);
    let overloaded = Plan::sse(vec![chat(json!({"error":{
        "code":"server_is_overloaded", "type":"service_unavailable_error",
        "message":"Our servers are currently overloaded. Please try again later."
    }}))]);
    let unavailable = Plan::json(json!({"error":{
        "type":"service_unavailable_error", "message":"Temporarily unavailable"
    }}));
    let internal = Plan::sse(vec![chat(json!({"error":{
        "code":"internal_server_error", "type":"internal_server_error",
        "message":"Internal server error"
    }}))]);
    let finished = Plan::json(json!({"choices":[{"message":{"role":"assistant","content":"Research continued."},"finish_reason":"stop"}]}));
    let (base, requests, task) = server(vec![first, failed, disconnected, overloaded, unavailable, internal, finished]).await;
    let root = tempfile::tempdir().unwrap();
    let executor = Arc::new(LocalExecutor::open(root.path().join("workspace"), root.path().join("execution")).unwrap());
    let database = root.path().join("harness.sqlite");
    let harness = Harness::open(&database, executor.clone()).unwrap();
    let mut original = spec("openai_compatible", base);
    original.run_id = "retained-stream-retry".into();
    original.scope = Scope {user_id:"researcher".into(),workspace_id:"lab".into(),..Default::default()};
    original.workspace_root = executor.workspace().root().to_string_lossy().into();
    original.tools = builtin_tools();
    original.recovery.initial_delay_ms = 1;
    original.recovery.max_attempts = 6;
    harness.submit_run(original.clone()).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(5), harness.drive(&original.run_id)).await.unwrap().unwrap();
    assert_eq!(result.status, RunStatus::Completed);
    assert_eq!(result.turn_count, 2);
    assert_eq!(std::fs::read_to_string(root.path().join("workspace/result.txt")).unwrap(), "retained result");
    let saved = rusqlite::Connection::open(&database).unwrap();
    let attempts: Vec<(String, String)> = saved.prepare("SELECT turn_id,status FROM model_attempts ORDER BY rowid").unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?))).unwrap().collect::<Result<_, _>>().unwrap();
    assert_eq!(attempts.len(), 7);
    assert!(attempts[1..].iter().all(|(turn_id, _)| turn_id == &attempts[1].0));
    assert_eq!(attempts.iter().map(|(_, status)| status.as_str()).collect::<Vec<_>>(),
        ["completed", "failed", "failed", "failed", "failed", "failed", "completed"]);
    let errors: Vec<String> = saved.prepare("SELECT error FROM model_attempts WHERE status='failed' ORDER BY rowid").unwrap()
        .query_map([], |row| row.get(0)).unwrap().collect::<Result<_, _>>().unwrap();
    assert_eq!(errors.len(), 5);
    for (error, kind) in errors.iter().zip(["upstream_error", "provider_connection_failed", "service_unavailable_error", "service_unavailable_error", "internal_server_error"]) {
        let error: aros_protocol::ErrorInfo = serde_json::from_str(error).unwrap();
        assert_eq!(error.code, "service_unavailable");
        assert!(error.retryable);
        assert_eq!(error.details["provider_error"]["type"], kind);
    }
    assert_eq!(saved.query_row("SELECT COUNT(*) FROM tool_calls WHERE status='completed'", [], |row| row.get::<_, u64>(0)).unwrap(), 1);
    task.await.unwrap();
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 7);
    assert!(requests[1..].iter().all(|request| request.body == requests[1].body));
}

#[test]
fn provider_overload_aliases_preserve_retry_delay_and_permanent_failures() {
    for body in [json!({"code":"server_is_overloaded"}), json!({"type":"service_unavailable_error"}), json!({"code":"internal_server_error"}), json!({"type":"internal_server_error"})] {
        let error = crate::model::failure::provider(None, &body, Some(5000), None);
        assert_eq!(error.info().code, "service_unavailable");
        assert!(error.info().retryable);
        assert!(matches!(error, crate::HarnessError::Model {retry_after_ms: Some(5000), ..}));
    }
    for (status, body, expected) in [
        (Some(401), json!({"code":"server_is_overloaded"}), "authentication"),
        (Some(402), json!({"type":"service_unavailable_error"}), "quota_exhausted"),
        (Some(401), json!({"type":"internal_server_error"}), "authentication"),
        (None, json!({"code":"insufficient_quota", "type":"internal_server_error"}), "quota_exhausted"),
        (None, json!({"code":"invalid_prompt", "type":"internal_server_error"}), "invalid_request"),
        (None, json!({"code":"insufficient_quota", "type":"service_unavailable_error"}), "quota_exhausted"),
        (None, json!({"code":"data_inspection_failed", "message":"Input text data may contain inappropriate content."}), "invalid_request"),
        (None, json!({"type":"invalid_request_error", "message":"Invalid tool arguments"}), "invalid_request"),
    ] {
        let error = crate::model::failure::provider(status, &body, None, None).info();
        assert_eq!(error.code, expected);
        assert!(!error.retryable);
    }
}

#[test]
fn upstream_errors_do_not_change_explicit_authentication_quota_or_prompt_rejections() {
    for (status, body, expected) in [
        (Some(401), json!({"type":"upstream_error"}), "authentication"),
        (Some(402), json!({"type":"upstream_error"}), "quota_exhausted"),
        (Some(401), json!({"type":"provider_connection_failed"}), "authentication"),
        (Some(402), json!({"type":"provider_connection_failed"}), "quota_exhausted"),
        (None, json!({"code":"invalid_prompt","type":"invalid_request_error","message":"Prompt was flagged."}), "invalid_request"),
        (None, json!({"code":"invalid_prompt","type":"upstream_error","message":"Prompt was flagged."}), "invalid_request"),
        (None, json!({"type":"upstream_error","message":"Invalid prompt: your prompt was flagged as potentially violating our usage policy."}), "invalid_request"),
        (Some(400), json!({"type":"invalid_request_error","message":"Invalid tool arguments"}), "invalid_request"),
        (Some(400), json!({"error":{"code":"Arrearage","type":"Arrearage",
            "message":"Access denied, please make sure your account is in good standing."}}), "quota_exhausted"),
    ] {
        let error = crate::model::failure::provider(status, &body, None, None).info();
        assert_eq!(error.code, expected);
        assert!(!error.retryable);
    }
}

#[test]
fn provider_quota_messages_do_not_turn_rate_or_request_errors_into_billing_failures() {
    for (status, message, expected, retryable) in [
        (400, "Monthly quota has been exhausted; wait for next month's reset.", "quota_exhausted", false),
        (403, "Insufficient credits for this request", "quota_exhausted", false),
        (429, "Daily usage limit exceeded", "quota_exhausted", false),
        (400, "Key \u{5f53}\u{6708}\u{989d}\u{5ea6}\u{5df2}\u{7528}\u{5c3d}", "quota_exhausted", false),
        (400, "\u{8d26}\u{6237}\u{4f59}\u{989d}\u{4e0d}\u{8db3}", "quota_exhausted", false),
        (429, "Requests per minute quota exceeded", "rate_limited", true),
        (429, "\u{6bcf}\u{5206}\u{949f}\u{989d}\u{5ea6}\u{5df2}\u{7528}\u{5c3d}", "rate_limited", true),
        (401, "Invalid credential; monthly quota unavailable", "authentication", false),
        (400, "Invalid tool arguments", "invalid_request", false),
        (400, "Prompt was flagged as potentially violating usage policy", "invalid_request", false),
        (500, "Monthly quota lookup unavailable", "service_unavailable", true),
    ] {
        let body = json!({"error":{"code":"gateway_decision_error","message":message}});
        let error = crate::model::failure::provider(Some(status), &body, Some(1000), None).info();
        assert_eq!((error.code.as_str(), error.retryable), (expected, retryable), "{message}");
    }
}

#[tokio::test]
async fn permanent_gateway_rejections_preserve_completed_tools_without_retry_after_restart() {
    use aros_execution::LocalExecutor;
    use aros_protocol::{RunStatus, Scope};
    use crate::{builtin_tools, Harness};

    for (body, expected) in [
        (json!({"error":{"code":"gateway_decision_error","message":"Key \u{5f53}\u{6708}\u{989d}\u{5ea6}\u{5df2}\u{7528}\u{5c3d}"}}), "quota_exhausted"),
        (json!({"error":{"type":"upstream_error","message":"Invalid prompt: your prompt was flagged as potentially violating our usage policy."}}), "invalid_request"),
    ] {
        let first = Plan::json(json!({"choices":[{"message":{"role":"assistant","tool_calls":[{
            "id":"original-write","type":"function","function":{"name":"write_file",
            "arguments":json!({"path":"result.txt","content":"retained result"}).to_string()}
        }]},"finish_reason":"tool_calls"}]}));
        let refused = if expected == "quota_exhausted" {
            let mut refused = Plan::json(body.clone());
            refused.status = 400;
            refused
        } else {
            Plan::sse(vec![chat(body.clone())])
        };
        let (base, requests, task) = server(vec![first, refused]).await;
        let root = tempfile::tempdir().unwrap();
        let executor = Arc::new(LocalExecutor::open(root.path().join("workspace"), root.path().join("execution")).unwrap());
        let database = root.path().join("harness.sqlite");
        let harness = Harness::open(&database, executor.clone()).unwrap();
        let mut original = spec("openai_compatible", base);
        original.run_id = "permanent-rejection".into();
        original.scope = Scope {user_id:"researcher".into(),workspace_id:"lab".into(),..Default::default()};
        original.workspace_root = executor.workspace().root().to_string_lossy().into();
        original.tools = builtin_tools();
        harness.submit_run(original.clone()).unwrap();
        let result = tokio::time::timeout(Duration::from_secs(5), harness.drive(&original.run_id)).await.unwrap().unwrap();
        assert_eq!(result.status, RunStatus::Waiting);
        assert_eq!(result.waiting_reason.as_deref(), Some("model_error"));
        let error = result.error.as_ref().unwrap();
        assert_eq!(error.code, expected);
        assert!(!error.retryable);
        assert_eq!(error.details["provider_error"]["message"], body["error"]["message"]);
        assert_eq!(std::fs::read_to_string(root.path().join("workspace/result.txt")).unwrap(), "retained result");
        task.await.unwrap();
        assert_eq!(requests.lock().unwrap().len(), 2);
        harness.shutdown().await.unwrap();
        drop(harness);
        let reopened = Harness::open(&database, executor).unwrap();
        let waiting = reopened.drive(&original.run_id).await.unwrap();
        assert_eq!(waiting.status, RunStatus::Waiting);
        assert_eq!(waiting.waiting_reason, result.waiting_reason);
        assert_eq!(waiting.messages, result.messages);
        assert_eq!(waiting.turn_count, 2);
        let saved = rusqlite::Connection::open(&database).unwrap();
        assert_eq!(saved.query_row("SELECT COUNT(*) FROM model_attempts", [], |row| row.get::<_, u64>(0)).unwrap(), 2);
        assert_eq!(saved.query_row("SELECT COUNT(*) FROM tool_calls WHERE status='completed'", [], |row| row.get::<_, u64>(0)).unwrap(), 1);
    }
}

#[test]
fn retained_context_error_recovers_explicit_legacy_input_refusal() {
    let error = aros_protocol::ErrorInfo {
        code: "invalid_request".into(),
        message: "model provider rejected the request (HTTP 400); provider code=invalid_parameter_error; type=invalid_request_error; message=<400> InternalError.Algo.InvalidParameter: Range of input length should be [1, 1048576]".into(),
        retryable: false,
        details: Default::default(),
    };
    let request = json!({"messages":[{"role":"user","content":"Retained research"}]});
    let recovered = crate::model::retained_context_error(&error, &request)
        .expect("the recorded provider input limit still has its original nonempty request");
    assert_eq!(recovered, aros_protocol::ErrorInfo {code:"context_limit".into(), ..error.clone()});
    assert!(crate::model::retained_context_error(&error, &json!({"messages":[]})).is_none());
    assert!(crate::model::retained_context_error(&error, &json!({"messages":[{"role":"user","content":""}]})).is_none());

    for (code, message) in [
        ("authentication", error.message.as_str()),
        ("invalid_request", "Range of input length should be [1, 1048576]"),
        ("invalid_request", "model provider rejected the request (HTTP 429); message=Range of input length should be [1, 1048576]"),
        ("invalid_request", "model provider rejected the request (HTTP 400); message=Input is empty. Range of input length should be [1, 1048576]"),
        ("invalid_request", "model provider rejected the request (HTTP 400); message=Range of output length should be [1, 32768]"),
        ("invalid_request", "model provider rejected the request (HTTP 400); message=Range of input length should be [32, 1048576]"),
        ("invalid_request", "model provider rejected the request (HTTP 400); message=API key not valid. Please pass a valid API key."),
        ("invalid_request", "model provider rejected the request (HTTP 400); message=Invalid tool arguments"),
    ] {
        let other = aros_protocol::ErrorInfo {code:code.into(), message:message.into(), ..error.clone()};
        assert!(crate::model::retained_context_error(&other, &request).is_none(), "{message}");
    }
    let mut structured = error.clone();
    structured.details.insert("provider_error".into(), json!({"message":"Invalid tool arguments"}));
    assert!(crate::model::retained_context_error(&structured, &request).is_none());
}

#[test]
fn retained_context_error_resume_keeps_original_turn_and_later_human_pause() {
    use aros_execution::LocalExecutor;
    use aros_protocol::{ControlRequest, ErrorInfo, RunEventKind, RunStatus, Scope};
    use crate::{store::{emit, queries}, Harness};

    let root = tempfile::tempdir().unwrap();
    let executor = Arc::new(LocalExecutor::open(root.path().join("workspace"), root.path().join("execution")).unwrap());
    let database = root.path().join("harness.sqlite");
    let harness = Harness::open(&database, executor.clone()).unwrap();
    let mut original = spec("openai_compatible", "http://127.0.0.1:9/v1".into());
    original.run_id = "retained-length-refusal".into();
    original.scope = Scope {user_id:"researcher".into(),workspace_id:"lab".into(),..Default::default()};
    original.workspace_root = executor.workspace().root().to_string_lossy().into();
    let error = ErrorInfo {
        code: "invalid_request".into(),
        message: "model provider rejected the request (HTTP 400); provider code=invalid_parameter_error; type=invalid_request_error; message=<400> InternalError.Algo.InvalidParameter: Range of input length should be [1, 1048576]".into(),
        retryable: false,
        details: Default::default(),
    };
    let request = serde_json::to_string(&ModelClient::request_body(&original, &original.messages).unwrap()).unwrap();
    harness.submit_run(original.clone()).unwrap();
    harness.inner.store.mutate(&original.run_id, |transaction, snapshot| {
        transaction.execute(queries::INSERT_TURN, aros_storage::params!["original-turn", original.run_id, 1, request])?;
        transaction.execute(queries::RETRY_TURN, ["original-turn"])?;
        snapshot.status = RunStatus::Waiting;
        snapshot.waiting_reason = Some("model_error".into());
        snapshot.error = Some(error.clone());
        snapshot.turn_count = 1;
        emit(transaction, snapshot, RunEventKind::StatusChanged,
            json!({"status":"waiting","waiting_reason":"model_error","error":error}))?;
        Ok(())
    }).unwrap();
    let before = harness.get_run(&original.run_id).unwrap();
    let command = ControlRequest {command_id:"continue-retained-input".into(),expected_revision:Some(before.revision)};
    let resumed = harness.control_command(&original.run_id, "resume", command.clone()).unwrap();
    assert_eq!(resumed.status, RunStatus::Waiting);
    assert_eq!(resumed.waiting_reason.as_deref(), Some("context_limit"));
    assert_eq!(resumed.error, Some(ErrorInfo {code:"context_limit".into(),..error.clone()}));
    assert_eq!(resumed.spec, before.spec);
    assert_eq!(resumed.messages, before.messages);
    assert_eq!((resumed.turn_count, resumed.context_version), (before.turn_count, before.context_version));
    let db = rusqlite::Connection::open(&database).unwrap();
    let saved: (String, String, String) = db.query_row("SELECT turn_id,status,request FROM turns WHERE run_id=?1",
        [&original.run_id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))).unwrap();
    assert_eq!(saved, ("original-turn".into(), "retryable".into(), request));
    assert_eq!(db.query_row("SELECT COUNT(*) FROM model_attempts", [], |row| row.get::<_, u64>(0)).unwrap(), 0);
    let paused = harness.pause(&original.run_id).unwrap();
    assert_eq!(harness.control_command(&original.run_id, "resume", command).unwrap(), resumed);
    assert_eq!(harness.get_run(&original.run_id).unwrap(), paused);
    let events = harness.read_events(&original.run_id, before.last_event_seq, 100).unwrap();
    assert_eq!(events.iter().filter(|event| event.data["waiting_reason"] == "context_limit").count(), 1);
}

#[tokio::test]
async fn stream_error_details_match_http_and_survive_failed_attempt() {
    use aros_execution::LocalExecutor;
    use aros_protocol::{DomainRef, RunEventKind, RunStatus, Scope};
    use crate::{builtin_tools, Harness};

    let private = "Unpublished research text in this local error fixture";
    let secret = "synthetic-stream-error-key/with+symbols";
    let provider_error = json!({
        "code":"invalid_request_error", "type":"validation_error", "param":"input[3].call_id",
        "message":format!("Unknown tool call identifier. Key={secret}; input='{private}'"),
        "request":{"input":[private]}, "headers":{"Authorization":secret}
    });
    let mut http = Plan::json(json!({"error":provider_error}));
    http.status = 400;
    let first = Plan::json(json!({"id":"first","status":"completed","output":[{
        "type":"function_call","id":"first-call","call_id":"call-list","name":"list_files",
        "arguments":"{\"path\":\".\"}","status":"completed"
    }]}));
    let stream = Plan::sse(vec![
        event("response.created", json!({"type":"response.created","response":{"id":"second","status":"in_progress","output":[]}})),
        event("response.in_progress", json!({"type":"response.in_progress","response":{"id":"second","status":"in_progress","output":[]}})),
        event("response.failed", json!({"type":"response.failed","response":{"id":"second","status":"failed","error":provider_error}})),
    ]);
    let event_error = Plan::sse(vec![event("error", json!({"type":"error","error":provider_error}))]);
    let in_band_json = Plan::json(json!({"error":provider_error}));
    let (base, requests, task) = server(vec![http, first, stream, event_error, in_band_json]).await;
    let key_name = format!("AROS_TEST_STREAM_ERROR_{}", uuid::Uuid::new_v4().simple());
    std::env::set_var(&key_name, secret);
    let mut spec = spec("openai_responses", base);
    spec.model.api_key_env = Some(key_name.clone());
    spec.messages.push(Message::text("private", MessageRole::User, private));
    let body = ModelClient::request_body(&spec, &spec.messages).unwrap();
    let client = ModelClient::new().unwrap();
    let http_error = client.complete_stream(&spec.model, &body, noop()).await.unwrap_err().info();

    let temp = tempfile::tempdir().unwrap();
    let executor = Arc::new(LocalExecutor::open(temp.path().join("workspace"), temp.path().join("execution")).unwrap());
    let database = temp.path().join("harness.sqlite");
    let harness = Harness::open(&database, executor.clone()).unwrap();
    spec.run_id = "sse-error-details".into();
    spec.scope = Scope {user_id:"user".into(),workspace_id:"workspace".into(),..Default::default()};
    spec.domain = DomainRef {id:"knowledge-task".into(),..Default::default()};
    spec.workspace_root = executor.workspace().root().to_string_lossy().into();
    spec.tools = builtin_tools();
    harness.submit_run(spec.clone()).unwrap();
    let waiting = tokio::time::timeout(Duration::from_secs(5), harness.drive(&spec.run_id)).await.unwrap().unwrap();
    assert_eq!(waiting.status, RunStatus::Waiting);
    assert_eq!(waiting.waiting_reason.as_deref(), Some("model_error"));
    assert_eq!(waiting.turn_count, 2);
    let error = waiting.error.unwrap();
    assert_eq!(error.code, "invalid_request");
    assert!(!error.retryable);
    assert_eq!(error.details, http_error.details);
    assert_eq!(error.details["provider_error"]["code"], "invalid_request_error");
    assert_eq!(error.details["provider_error"]["param"], "input[3].call_id");
    assert!(error.message.contains("Unknown tool call identifier"));
    let serialized = serde_json::to_string(&error).unwrap();
    for absent in [secret, private, "Authorization", "\"request\""] {
        assert!(!serialized.contains(absent));
    }
    assert!(serialized.contains("[redacted]"));
    assert!(serialized.contains("[request content omitted]"));
    let events = harness.read_events(&spec.run_id, 0, 1000).unwrap();
    let saved = events.iter().rev().find(|event| event.kind == RunEventKind::StatusChanged).unwrap();
    assert_eq!(saved.data["error"], serde_json::to_value(&error).unwrap());
    let connection = rusqlite::Connection::open(&database).unwrap();
    let attempt: String = connection.query_row(
        "SELECT a.error FROM model_attempts a JOIN turns t ON a.turn_id=t.turn_id WHERE t.run_id=?1 AND a.status='failed'",
        [&spec.run_id], |row| row.get(0)).unwrap();
    assert_eq!(serde_json::from_str::<Value>(&attempt).unwrap(), serde_json::to_value(&error).unwrap());
    for _ in 0..2 {
        let other = client.complete_stream(&spec.model, &body, noop()).await.unwrap_err().info();
        assert_eq!(other, error);
    }
    task.await.unwrap();
    assert_eq!(requests.lock().unwrap().len(), 5, "error reporting must not retry inference");
    std::env::remove_var(key_name);
}

#[tokio::test]
async fn http_error_details_keep_cause_without_credentials_or_request_echo() {
    let private = "Unpublished research text belonging only to this synthetic fixture";
    let secret = "synthetic-fixture-key/with+symbols";
    let mut json = Plan::json(json!({"error":{
        "code":"invalid_request_error", "type":"validation_error", "param":"messages[3].content",
        "message":format!("Message contains 1970000 characters; maximum is 1000000. Key={secret}; input='{private}'"),
        "request":{"messages":[private]}, "headers":{"Authorization":secret}
    }}));
    json.status = 400;
    let mut xml = Plan::json(Value::Null);
    xml.status = 400;
    xml.content_type = "application/xml";
    xml.frames = vec![format!("<ErrorResponse><Error><Code>ValidationException</Code><Type>Sender</Type><Param>messages</Param><Message>Input exceeds max &gt; 1000000; key={secret}; quoted &quot;research text belonging only to this synthetic fixture&quot;</Message><RequestId>private-request-id</RequestId></Error></ErrorResponse>").into_bytes()];
    let mut html = Plan::json(Value::Null);
    html.status = 502;
    html.content_type = "text/html";
    html.frames = vec![format!("<html><body>{secret}: {private}</body></html>").into_bytes()];
    let (base, requests, task) = server(vec![json, xml, html]).await;
    let client = ModelClient::new()
        .unwrap()
        .with_credential_resolver(Arc::new(move |_, _| Ok(secret.into())));
    let mut spec = spec("openai_compatible", base);
    spec.model.credential_ref = Some("synthetic".into());
    spec.messages
        .push(Message::text("private", MessageRole::User, private));
    let body = ModelClient::request_body(&spec, &spec.messages).unwrap();
    for expected in [
        "maximum is 1000000",
        "Input exceeds max > 1000000",
        "HTTP 502",
    ] {
        let error = client
            .complete_stream(&spec.model, &body, noop())
            .await
            .unwrap_err();
        let info = error.info();
        assert!(info.message.contains(expected), "{}", info.message);
        let serialized = serde_json::to_string(&info).unwrap();
        assert!(!serialized.contains(secret));
        assert!(!serialized.contains(private));
        assert!(!serialized.contains("research text belonging"));
        assert!(!serialized.contains("private-request-id"));
        if expected.starts_with("maximum") {
            assert!(info.message.contains("code=invalid_request_error"));
            assert!(info.message.contains("type=validation_error"));
            assert!(info.message.contains("param=messages[3].content"));
            assert!(info.message.contains("[redacted]"));
            assert!(info.message.contains("[request content omitted]"));
            assert_eq!(info.code, "invalid_request");
        } else if expected.starts_with("Input") {
            assert!(info.message.contains("code=ValidationException"));
        }
    }
    task.await.unwrap();
    assert_eq!(requests.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn http_error_catalog_redacts_custom_headers_and_url_credentials() {
    let key = "synthetic-custom-header-key";
    let query_key = "synthetic-query-key";
    let mut plan = Plan::json(
        json!({"error":{"code":"invalid_api_key", "message":format!("Connection rejected header={key}, query={query_key}")}}),
    );
    plan.status = 401;
    let (base, requests, task) = server(vec![plan]).await;
    let client = ModelClient::new().unwrap();
    let mut model = spec("openai_compatible", format!("{base}?key={query_key}")).model;
    model
        .provider_options
        .insert("api_key_header".into(), json!("x-provider-secret"));
    let error = client
        .discover_catalog(&model, Some(key))
        .await
        .unwrap_err();
    assert_eq!(error.info().code, "authentication");
    assert!(error.to_string().contains("Connection rejected"));
    assert!(!error.to_string().contains(key));
    assert!(!error.to_string().contains(query_key));
    task.await.unwrap();
    assert_eq!(requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn input_length_ranges_require_nonempty_input_and_preserve_parameter_errors() {
    let cases = [
        (400, "<400> InternalError.Algo.InvalidParameter: Range of input length should be [1, 1048576]", "Retained research", "context_limit"),
        (422, "Range of input length should be [0, 65536]", "Retained research", "context_limit"),
        (400, "Range of input length should be [1, 1048576]", "", "invalid_request"),
        (400, "Input is empty. Range of input length should be [1, 1048576]", "Retained research", "invalid_request"),
        (400, "Range of output length should be [1, 32768]", "Retained research", "invalid_request"),
        (400, "max_tokens should be in [1, 32768]", "Retained research", "invalid_request"),
        (400, "Range of input length should be [32, 65536]", "Short", "invalid_request"),
        (429, "Range of input length should be [1, 1048576]", "Retained research", "rate_limited"),
    ];
    let plans = cases.iter().map(|(status, message, _, _)| {
        let mut plan = Plan::json(json!({"error":{
            "code":"invalid_parameter_error", "type":"invalid_request_error", "message":message}}));
        plan.status = *status;
        plan
    }).collect();
    let (base, requests, task) = server(plans).await;
    let client = ModelClient::new().unwrap();
    let spec = spec("openai_compatible", base);
    for (_, message, input, expected) in cases {
        let mut body = ModelClient::request_body(&spec, &spec.messages).unwrap();
        body["messages"] = json!([{"role":"user", "content":input}]);
        let error = client.complete_stream(&spec.model, &body, noop()).await.unwrap_err().info();
        assert_eq!(error.code, expected, "{message}");
        assert_eq!(error.details["provider_error"]["message"], message);
        assert_eq!(error.retryable, expected == "rate_limited");
    }
    task.await.unwrap();
    assert_eq!(requests.lock().unwrap().len(), cases.len());
}

#[tokio::test]
async fn generic_request_codes_retain_explicit_context_recovery_meaning() {
    let cases = [
        (400, "This model's maximum context length is 1048576 tokens. However, you requested 3104291 tokens (3087907 in the messages, 16384 in the completion). Please reduce the length of the messages or completion.", "context_limit"),
        (400, "prompt is too long: 210000 tokens > 200000 maximum", "context_limit"),
        (400, "The input token count (1080000) exceeds the maximum number of tokens allowed (1048576).", "context_limit"),
        (400, "Invalid request: Your request exceeded model token limit: 1048576 (requested: 1074464)", "context_limit"),
        (400, "too many images and documents: 104 + 1 > 100", "context_limit"),
        (422, "The request contains too many images: 21 images were provided, but the model supports a maximum of 20 images.", "context_limit"),
        (400, "image exceeds 5 MB maximum: 6 MB", "invalid_request"),
        (400, "At least one of the image dimensions exceed max allowed size for many-image requests: 2000 pixels", "invalid_request"),
        (413, "Request exceeds the maximum size", "invalid_request"),
        (400, "max_tokens must be less than or equal to 32768", "invalid_request"),
        (400, "Message contains 1970000 characters; maximum is 1000000.", "invalid_request"),
        (429, "Rate limit reached while you requested tokens within the maximum context length", "rate_limited"),
        (429, "Your request exceeded model token limit per minute (requested: 1074464)", "rate_limited"),
        (429, "Too many images per minute", "rate_limited"),
    ];
    let plans = cases.iter().map(|(status, message, _)| {
        let mut plan = Plan::json(json!({"error":{"code":"invalid_request_error","message":message}}));
        plan.status = *status;
        plan
    }).collect();
    let (base, requests, task) = server(plans).await;
    let client = ModelClient::new().unwrap();
    let spec = spec("openai_compatible", base);
    let body = ModelClient::request_body(&spec, &spec.messages).unwrap();
    for (_, message, expected) in cases {
        let error = client.complete_stream(&spec.model, &body, noop()).await.unwrap_err().info();
        assert_eq!(error.code, expected);
        assert!(error.message.contains(message));
        assert_eq!(error.retryable, expected == "rate_limited");
    }
    task.await.unwrap();
    assert_eq!(requests.lock().unwrap().len(), cases.len());
}
