//! Native protocol loopback fixtures; no AWS endpoint or credentials are used.
use super::super::{bedrock, catalog_endpoint, endpoint, reported_usage, Provider};
use super::*;
use aws_smithy_eventstream::frame::write_message_to;
use aws_smithy_types::event_stream::{Header, HeaderValue, Message as AwsMessage};

pub(super) fn frame(kind: &str, data: Value) -> Vec<u8> {
    let message = AwsMessage::new(data.to_string().into_bytes())
        .add_header(Header::new(
            ":message-type",
            HeaderValue::String("event".into()),
        ))
        .add_header(Header::new(
            ":event-type",
            HeaderValue::String(kind.to_owned().into()),
        ))
        .add_header(Header::new(
            ":content-type",
            HeaderValue::String("application/json".into()),
        ));
    let mut bytes = Vec::new();
    write_message_to(&message, &mut bytes).unwrap();
    bytes
}
fn plan(frames: Vec<Vec<u8>>) -> Plan {
    Plan {
        frames,
        content_type: "application/vnd.amazon.eventstream",
        ..Plan::sse(vec![])
    }
}
fn start() -> Vec<u8> {
    frame("messageStart", json!({"role":"assistant"}))
}
fn delta(index: u64, data: Value) -> Vec<u8> {
    frame(
        "contentBlockDelta",
        json!({"contentBlockIndex":index,"delta":data}),
    )
}
fn stop(index: u64) -> Vec<u8> {
    frame("contentBlockStop", json!({"contentBlockIndex":index}))
}
fn end(reason: &str) -> Vec<u8> {
    frame("messageStop", json!({"stopReason":reason}))
}
fn metadata() -> Vec<u8> {
    frame(
        "metadata",
        json!({"usage":{"inputTokens":10,"outputTokens":7,"totalTokens":17,"cacheReadInputTokens":5,"cacheWriteInputTokens":3},"metrics":{"latencyMs":12}}),
    )
}
fn final_reply() -> Value {
    json!({"output":{"message":{"role":"assistant","content":[{"text":"完成"}]}},"stopReason":"end_turn","usage":{"inputTokens":2,"outputTokens":1,"totalTokens":3}})
}

#[test]
fn bedrock_paths_assets_native_controls_and_accounting_are_not_openai_aliases() {
    use aros_protocol::AssetRef;
    let mut spec = spec(
        bedrock::PROVIDER,
        "https://bedrock-runtime.us-east-1.amazonaws.com".into(),
    );
    spec.model.model = "arn:aws:bedrock:us-east-1:123456789012:inference-profile/example".into();
    let url = endpoint(&spec.model, Provider::Bedrock, true).unwrap();
    assert!(
        url.path()
            .ends_with("inference-profile%2Fexample/converse-stream"),
        "{url}"
    );
    spec.model.base_url = url.to_string();
    assert!(endpoint(&spec.model, Provider::Bedrock, false)
        .unwrap()
        .path()
        .ends_with("/converse"));
    assert!(catalog_endpoint(&spec.model, Provider::Bedrock).is_err());
    spec.model.provider_options.insert(
        "catalog_url".into(),
        json!("https://bedrock.us-east-1.amazonaws.com/foundation-models"),
    );
    assert_eq!(
        catalog_endpoint(&spec.model, Provider::Bedrock)
            .unwrap()
            .path(),
        "/foundation-models"
    );
    spec.model
        .extra_body
        .insert("inferenceConfig".into(), json!({"maxTokens":80,"topP":0.9}));
    spec.model.extra_body.insert(
        "additionalModelRequestFields".into(),
        json!({"thinking":{"type":"enabled","budget_tokens":64}}),
    );
    spec.messages[1].content.push(ContentBlock::Image {
        source: AssetRef {
            uri: "data:image/png;base64,AA==".into(),
            media_type: "image/png".into(),
            ..Default::default()
        },
        detail: None,
    });
    spec.messages[1].content.push(ContentBlock::File {
        source: AssetRef {
            uri: "s3://bucket/paper.pdf".into(),
            media_type: "application/pdf".into(),
            ..Default::default()
        },
    });
    let body = ModelClient::request_body(&spec, &spec.messages).unwrap();
    assert_eq!(body["inferenceConfig"]["maxTokens"], 80);
    assert_eq!(
        body["additionalModelRequestFields"]["thinking"]["budget_tokens"],
        64
    );
    assert_eq!(
        body["messages"][0]["content"][1]["image"]["source"]["bytes"],
        "AA=="
    );
    assert_eq!(
        body["messages"][0]["content"][2]["document"]["source"]["s3Location"]["uri"],
        "s3://bucket/paper.pdf"
    );
    assert!(body.get("model").is_none() && body.get("stream").is_none());
    assert!(body["toolConfig"]["tools"][0]["toolSpec"]["inputSchema"]["json"].is_object());
    let usage = ModelClient::usage(
        bedrock::PROVIDER,
        &json!({"usage":{"inputTokens":10,"outputTokens":7,"totalTokens":17,"cacheReadInputTokens":5,"cacheWriteInputTokens":3}}),
    );
    assert_eq!(usage.input_tokens, Some(18));
    assert_eq!(usage.total_tokens, Some(25));
    assert_eq!(
        ModelClient::usage(bedrock::PROVIDER, &json!({"usage":{"inputTokens":10}})).total_tokens,
        None
    );
    let reply = bedrock::parse_response(json!({"output":{"message":{"role":"assistant","content":[{"toolUse":{"toolUseId":"native","name":"write_file","input":{}}}]}},"stopReason":"tool_use"})).unwrap();
    let mut tool_error = result(&reply.message.tool_calls[0].tool_call_id, "file conflict");
    tool_error
        .provider_extensions
        .insert("is_error".into(), json!(true));
    let mut with_error = spec.messages.clone();
    with_error.extend([reply.message, tool_error]);
    let body = ModelClient::request_body(&spec, &with_error).unwrap();
    assert!(body["messages"][2]["content"][0]["toolResult"]
        .get("status")
        .is_none());
    assert_eq!(
        body["messages"][2]["content"][0]["toolResult"]["content"][0]["text"],
        "Tool execution reported an error."
    );
    spec.messages.push(Message::text(
        "late",
        MessageRole::Developer,
        "later instruction",
    ));
    assert!(ModelClient::request_body(&spec, &spec.messages).is_err());
}

#[tokio::test]
async fn bedrock_binary_stream_executes_a_real_tool_and_preserves_signed_continuation() {
    use crate::{builtin_tools, Harness};
    use aros_execution::LocalExecutor;
    use aros_protocol::{DomainRef, RunEventKind, RunStatus, Scope};
    let args = json!({"path":"研究.txt","content":"written once"}).to_string();
    let frames = vec![
        start(),
        delta(0, json!({"reasoningContent":{"text":"private reasoning"}})),
        delta(
            0,
            json!({"reasoningContent":{"signature":"opaque-signature"}}),
        ),
        stop(0),
        frame(
            "contentBlockStart",
            json!({"contentBlockIndex":1,"start":{"toolUse":{"toolUseId":"native-call","name":"write_file"}}}),
        ),
        delta(1, json!({"toolUse":{"input":&args[..5]}})),
        delta(1, json!({"toolUse":{"input":&args[5..]}})),
        stop(1),
        end("tool_use"),
        metadata(),
    ];
    let (base, requests, task) = server(vec![plan(frames), Plan::json(final_reply())]).await;
    let temp = tempfile::tempdir().unwrap();
    let executor = Arc::new(
        LocalExecutor::open(temp.path().join("workspace"), temp.path().join("execution")).unwrap(),
    );
    let database = temp.path().join("harness.sqlite");
    let harness = Harness::open(&database, executor.clone()).unwrap();
    let mut spec = spec(bedrock::PROVIDER, base);
    spec.run_id = "bedrock-tools".into();
    spec.scope = Scope {
        user_id: "owner".into(),
        workspace_id: "workspace".into(),
        ..Default::default()
    };
    spec.domain = DomainRef {
        id: "research".into(),
        ..Default::default()
    };
    spec.workspace_root = executor.workspace().root().to_string_lossy().into();
    spec.tools = builtin_tools();
    let key = format!("AROS_BEDROCK_FIXTURE_{}", uuid::Uuid::new_v4().simple());
    std::env::set_var(&key, "fixture-secret");
    spec.model.api_key_env = Some(key.clone());
    spec.model
        .provider_options
        .insert("tool_result_status".into(), json!(true));
    harness.submit_run(spec).unwrap();
    let done = tokio::time::timeout(Duration::from_secs(10), harness.drive("bedrock-tools"))
        .await
        .unwrap()
        .unwrap();
    std::env::remove_var(key);
    assert_eq!(
        done.status,
        RunStatus::Completed,
        "{:?}",
        done.waiting_reason
    );
    assert_eq!(done.turn_count, 2);
    assert_eq!(
        std::fs::read_to_string(executor.workspace().root().join("研究.txt")).unwrap(),
        "written once"
    );
    let events = harness.read_events("bedrock-tools", 0, 1000).unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|e| e.kind == RunEventKind::ToolCompleted)
            .count(),
        1
    );
    let deltas: Vec<_> = events
        .iter()
        .filter(|e| e.kind == RunEventKind::ModelDelta)
        .map(|e| e.data.clone())
        .collect();
    // First attempt's binary metadata remains native and is separately eligible
    // for accounting even if later content projection fails.
    let first: Vec<_> = deltas
        .iter()
        .take_while(|e| e["event_type"] != "response")
        .collect();
    assert_eq!(
        reported_usage::reported_usage(bedrock::PROVIDER, first)
            .unwrap()
            .total_tokens,
        Some(25)
    );
    task.await.unwrap();
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests[0]
        .head
        .starts_with("POST /model/configured-model/converse-stream "));
    assert!(requests
        .iter()
        .all(|r| r.head.contains("authorization: Bearer fixture-secret")));
    assert!(requests[0].body.get("stream").is_none());
    let messages = &requests[1].body["messages"];
    assert_eq!(
        messages[1]["content"][0]["reasoningContent"]["reasoningText"]["signature"],
        "opaque-signature"
    );
    assert_eq!(
        messages[1]["content"][1]["toolUse"]["toolUseId"],
        "native-call"
    );
    assert_eq!(messages[1]["content"].as_array().unwrap().len(), 2);
    assert_eq!(
        messages[2]["content"][0]["toolResult"]["toolUseId"],
        "native-call"
    );
    assert_eq!(messages[2]["content"][0]["toolResult"]["status"], "success");
    assert!(requests
        .iter()
        .all(|r| !r.body.to_string().contains("fixture-secret")));
    let connection = rusqlite::Connection::open(database).unwrap();
    assert_eq!(
        connection
            .query_row("SELECT COUNT(*) FROM model_attempts", [], |r| r
                .get::<_, u64>(0))
            .unwrap(),
        2
    );
    let persisted: String = connection
        .query_row(
            "SELECT request FROM model_attempts ORDER BY rowid LIMIT 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(!persisted.contains("fixture-secret"));
}

#[tokio::test]
async fn bedrock_streams_early_and_joins_redacted_bytes_without_exposing_reasoning_as_text() {
    let early = Arc::new(Notify::new());
    let mut first = plan(vec![
        start(),
        delta(0, json!({"text":"雪"})),
        delta(0, json!({"text":"花"})),
        stop(0),
        delta(1, json!({"reasoningContent":{"redactedContent":"AQ=="}})),
        delta(1, json!({"reasoningContent":{"redactedContent":"AgM="}})),
        stop(1),
        end("end_turn"),
        metadata(),
    ]);
    first.first_delta = Some(early.clone());
    let (base, _, task) = server(vec![first]).await;
    let spec = spec(bedrock::PROVIDER, base);
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = events.clone();
    let reply = ModelClient::new()
        .unwrap()
        .complete_stream(
            &spec.model,
            &ModelClient::request_body(&spec, &spec.messages).unwrap(),
            Arc::new(move |v| {
                sink.lock().unwrap().push(v);
                early.notify_one();
            }),
        )
        .await
        .unwrap();
    assert_eq!(
        reply.message.content[0],
        ContentBlock::Text {
            text: "雪花".into()
        }
    );
    assert_eq!(
        reply.raw["output"]["message"]["content"][1]["reasoningContent"]["redactedContent"],
        "AQID"
    );
    assert_eq!(
        events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| e["text_delta"].as_str())
            .collect::<String>(),
        "雪花"
    );
    assert_eq!(reply.usage.total_tokens, Some(25));
    task.await.unwrap();
}

#[tokio::test]
async fn bedrock_rejects_crc_truncation_and_missing_terminal_without_dispatching_partial_tools() {
    let mut crc = start();
    let last = crc.len() - 1;
    crc[last] ^= 1;
    let mut truncated = start();
    truncated.truncate(truncated.len() - 3);
    for (frames, reason) in [
        (vec![crc], "checksum"),
        (vec![truncated], "within an EventStream"),
        (vec![start()], "before messageStop"),
    ] {
        let (base, _, task) = server(vec![plan(frames)]).await;
        let spec = spec(bedrock::PROVIDER, base);
        let error = ModelClient::new()
            .unwrap()
            .complete_stream(
                &spec.model,
                &ModelClient::request_body(&spec, &spec.messages).unwrap(),
                noop(),
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains(reason), "{error}");
        task.await.unwrap();
    }
    let message = AwsMessage::new(b"{\"message\":\"sensitive server detail\"}".to_vec())
        .add_header(Header::new(
            ":message-type",
            HeaderValue::String("exception".into()),
        ))
        .add_header(Header::new(
            ":exception-type",
            HeaderValue::String("throttlingException".into()),
        ));
    let mut bytes = Vec::new();
    write_message_to(&message, &mut bytes).unwrap();
    let (base, _, task) = server(vec![plan(vec![bytes])]).await;
    let spec = spec(bedrock::PROVIDER, base);
    let error = ModelClient::new()
        .unwrap()
        .complete_stream(
            &spec.model,
            &json!({}),
            Arc::new(|_| panic!("exception bodies must not be persisted")),
        )
        .await
        .unwrap_err();
    let info = error.info();
    assert_eq!(info.code, "rate_limited");
    assert!(info.retryable);
    assert!(!info.message.contains("sensitive server detail"));
    task.await.unwrap();
}

#[tokio::test]
async fn bedrock_failed_content_preserves_only_explicit_terminal_usage_and_json_observation() {
    let frames = vec![
        start(),
        frame(
            "contentBlockStart",
            json!({"contentBlockIndex":0,"start":{"toolUse":{"toolUseId":"bad","name":"write_file"}}}),
        ),
        delta(0, json!({"toolUse":{"input":"{"}})),
        stop(0),
        end("tool_use"),
        metadata(),
    ];
    let malformed = json!({"output":{},"stopReason":"end_turn","usage":{"inputTokens":8,"outputTokens":2,"totalTokens":10}});
    let (base, _, task) = server(vec![plan(frames), Plan::json(malformed)]).await;
    let spec = spec(bedrock::PROVIDER, base);
    let client = ModelClient::new().unwrap();
    for (streaming, total) in [(true, 25), (false, 10)] {
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = events.clone();
        let callback: Arc<dyn Fn(Value) + Send + Sync> =
            Arc::new(move |e| sink.lock().unwrap().push(e));
        let response = if streaming {
            client
                .complete_stream(&spec.model, &json!({}), callback)
                .await
        } else {
            client
                .complete_observed(&spec.model, &json!({}), callback)
                .await
        };
        assert!(response.is_err());
        let events = events.lock().unwrap();
        assert_eq!(
            reported_usage::reported_usage(bedrock::PROVIDER, events.iter())
                .unwrap()
                .total_tokens,
            Some(total)
        );
    }
    let metadata = json!({"event_type":"metadata","data":{"usage":{"inputTokens":10,"outputTokens":7,"totalTokens":17}}});
    assert!(reported_usage::reported_usage(bedrock::PROVIDER, [&metadata]).is_none());
    task.await.unwrap();
}

#[tokio::test]
async fn cancelling_bedrock_closes_the_binary_response_without_an_extra_request() {
    let early = Arc::new(Notify::new());
    let mut first = plan(vec![start()]);
    first.expect_disconnect = true;
    let (base, requests, server_task) = server(vec![first]).await;
    let spec = spec(bedrock::PROVIDER, base);
    let sink = early.clone();
    let attempt = tokio::spawn(async move {
        ModelClient::new()
            .unwrap()
            .complete_stream(
                &spec.model,
                &json!({}),
                Arc::new(move |_| sink.notify_one()),
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(2), early.notified())
        .await
        .unwrap();
    attempt.abort();
    assert!(attempt.await.unwrap_err().is_cancelled());
    server_task.await.unwrap();
    assert_eq!(requests.lock().unwrap().len(), 1);
}
