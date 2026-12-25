use aros_protocol::{ContentBlock, Message, MessageRole, ModelConfig, RunSpec, ToolSpec};
use serde_json::{json, Value};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::Notify,
};

use super::ModelClient;

#[path = "cache_tests.rs"]
mod cache_tests;

#[path = "bedrock_tests.rs"]
mod bedrock_tests;
#[path = "bedrock_iam_tests.rs"]
mod bedrock_iam_tests;
#[path = "cloud_tests.rs"]
mod cloud_tests;
#[path = "catalog_tests.rs"]
mod catalog_tests;

#[path = "cohere_tests.rs"]
mod cohere_tests;
#[path = "transport_timeout_tests.rs"]
mod transport_timeout_tests;
#[path = "http_error_tests.rs"]
mod http_error_tests;
#[path = "tool_schema_tests.rs"]
mod tool_schema_tests;
#[path = "native_tool_schema_tests.rs"]
mod native_tool_schema_tests;
#[path = "persistence_tests.rs"]
mod persistence_tests;
#[path = "receipt_interrupt_tests.rs"]
mod receipt_interrupt_tests;
#[path = "reasoning_content_tests.rs"]
mod reasoning_content_tests;

struct Plan {
    status: u16,
    content_type: &'static str,
    headers: &'static str,
    frames: Vec<Vec<u8>>,
    first_delta: Option<Arc<Notify>>,
    end_http: bool,
    expect_disconnect: bool,
    frame_delay: Duration,
}
impl Plan {
    fn sse(frames: Vec<String>) -> Self {
        Self {
            status: 200,
            content_type: "text/event-stream",
            headers: "",
            frames: frames.into_iter().map(String::into_bytes).collect(),
            first_delta: None,
            end_http: true,
            expect_disconnect: false,
            frame_delay: Duration::ZERO,
        }
    }
    fn json(raw: Value) -> Self {
        Self {
            status: 200,
            content_type: "application/json",
            headers: "",
            frames: vec![raw.to_string().into_bytes()],
            first_delta: None,
            end_http: true,
            expect_disconnect: false,
            frame_delay: Duration::ZERO,
        }
    }
    fn ndjson(frames: Vec<Value>) -> Self {
        let mut plan = Self::sse(
            frames
                .into_iter()
                .map(|frame| format!("{frame}\r\n"))
                .collect(),
        );
        plan.content_type = "application/x-ndjson";
        plan
    }
}
struct Request {
    head: String,
    body: Value,
}

async fn server(
    plans: Vec<Plan>,
) -> (
    String,
    Arc<Mutex<Vec<Request>>>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let saved = requests.clone();
    let task = tokio::spawn(async move {
        for plan in plans {
            let (mut socket, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
                .await
                .unwrap()
                .unwrap();
            let mut bytes = Vec::new();
            let boundary = loop {
                let mut chunk = [0; 4096];
                let n = socket.read(&mut chunk).await.unwrap();
                assert!(n > 0);
                bytes.extend_from_slice(&chunk[..n]);
                if let Some(index) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                    break index + 4;
                }
            };
            let head = String::from_utf8(bytes[..boundary].to_vec()).unwrap();
            let length: usize = head
                .lines()
                .find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .map(|n| n.trim().parse().unwrap())
                })
                .unwrap_or(0);
            while bytes.len() < boundary + length {
                let mut chunk = [0; 4096];
                let n = socket.read(&mut chunk).await.unwrap();
                assert!(n > 0);
                bytes.extend_from_slice(&chunk[..n]);
            }
            saved.lock().unwrap().push(Request {
                head,
                body: if length == 0 {
                    Value::Null
                } else {
                    serde_json::from_slice(&bytes[boundary..boundary + length]).unwrap()
                },
            });
            socket.write_all(format!("HTTP/1.1 {} Test\r\nContent-Type: {}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n{}\r\n", plan.status, plan.content_type, plan.headers).as_bytes()).await.unwrap();
            for (index, frame) in plan.frames.iter().enumerate() {
                if index > 0 && !plan.frame_delay.is_zero() {
                    tokio::time::sleep(plan.frame_delay).await;
                }
                // Real HTTP framing splits Unicode, SSE lines and JSON tokens.
                for chunk in frame.chunks(7) {
                    socket
                        .write_all(format!("{:x}\r\n", chunk.len()).as_bytes())
                        .await
                        .unwrap();
                    socket.write_all(chunk).await.unwrap();
                    socket.write_all(b"\r\n").await.unwrap();
                }
                socket.flush().await.unwrap();
                if index == 0 {
                    if let Some(notify) = &plan.first_delta {
                        // A buffered implementation deadlocks here: final events
                        // are sent only after the first callback reached its caller.
                        tokio::time::timeout(Duration::from_secs(2), notify.notified())
                            .await
                            .unwrap();
                    }
                    if plan.expect_disconnect {
                        let mut byte = [0];
                        let result =
                            tokio::time::timeout(Duration::from_secs(2), socket.read(&mut byte))
                                .await
                                .unwrap();
                        assert!(
                            matches!(result, Ok(0)) || result.is_err(),
                            "cancelled response must close its connection"
                        );
                        break;
                    }
                }
            }
            // The client may close at its protocol terminal marker.
            if plan.end_http && !plan.expect_disconnect {
                let _ = socket.write_all(b"0\r\n\r\n").await;
            }
        }
    });
    (base, requests, task)
}

fn event(kind: &str, data: Value) -> String {
    format!("event: {kind}\r\ndata: {data}\r\n\r\n")
}
fn chat(data: Value) -> String {
    format!("data: {data}\n\n")
}
fn spec(provider: &str, base_url: String) -> RunSpec {
    RunSpec {
        model: ModelConfig {
            provider: provider.into(),
            base_url,
            model: "configured-model".into(),
            max_output_tokens: Some(512),
            ..Default::default()
        },
        messages: vec![
            Message::text("system", MessageRole::System, "help"),
            Message::text("user", MessageRole::User, "work"),
        ],
        tools: vec![ToolSpec {
            name: "write_file".into(),
            description: "write file".into(),
            input_schema: json!({"type":"object","properties":{"path":{"type":"string"}},"additionalProperties":true}),
        }],
        ..Default::default()
    }
}

#[test]
fn mcp_schema_references_are_checked_before_provider_projection_without_rewriting() {
    for provider in ["openai", "anthropic", "gemini", "openai_responses", "ollama", "cohere", "bedrock_converse"] {
        let mut spec = spec(provider, "http://127.0.0.1:1".into());
        spec.tools = vec![ToolSpec { name:"mcp_retained".into(),description:"retained MCP tool".into(),
            input_schema:json!({"type":"object","properties":{"value":{"$ref":"#/$defs/missing"}}}) }];
        let error = ModelClient::request_body(&spec, &spec.messages).unwrap_err().to_string();
        assert!(error.contains("mcp_retained inputSchema"), "{provider}: {error}");
    }
    let mut spec = spec("openai", "http://127.0.0.1:1".into());
    let schema = json!({"type":"object","properties":{"child":{"$ref":"#"}}});
    spec.tools = vec![ToolSpec { name:"mcp_retained".into(),description:"recursive".into(),input_schema:schema.clone() }];
    let body = ModelClient::request_body(&spec, &spec.messages).unwrap();
    assert_eq!(body["tools"][0]["function"]["parameters"], schema);
    assert_eq!(spec.tools[0].input_schema, schema);
}
fn result(id: &str, text: &str) -> Message {
    Message {
        tool_call_id: Some(id.into()),
        ..Message::text("result", MessageRole::Tool, text)
    }
}
fn noop() -> Arc<dyn Fn(Value) + Send + Sync> {
    Arc::new(|_| {})
}
fn final_chat() -> Value {
    json!({"choices":[{"index":0,"message":{"role":"assistant","content":"done"},"finish_reason":"stop"}],"usage":{"prompt_tokens":2,"completion_tokens":1,"total_tokens":3}})
}

#[tokio::test]
async fn chat_streams_before_completion_and_preserves_parallel_tool_arguments() {
    let early = Arc::new(Notify::new());
    let frames = vec![
        chat(
            json!({"id":"reply","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"role":"assistant","content":"雪","reasoning_content":"思"},"finish_reason":null}]}),
        ),
        chat(
            json!({"choices":[{"index":0,"delta":{"content":"花","reasoning_content":"考","tool_calls":[{"index":0,"id":"native-a","type":"function","function":{"name":"write_file","arguments":"{\"path\":\""}},{"index":1,"id":"native-b","type":"function","function":{"name":"other","arguments":"{"}}]}}]}),
        ),
        chat(
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":1,"function":{"arguments":"}"}},{"index":0,"function":{"arguments":"雪.txt\"}"}}]},"finish_reason":"tool_calls"}]}),
        ),
        chat(
            json!({"choices":[],"usage":{"prompt_tokens":11,"completion_tokens":4,"total_tokens":15}}),
        ),
        "data: [DONE]\n\n".into(),
    ];
    let mut plan = Plan::sse(frames);
    plan.first_delta = Some(early.clone());
    let (base, requests, task) = server(vec![plan, Plan::json(final_chat())]).await;
    let spec = spec("openai_compatible", format!("{base}/v1"));
    let client = ModelClient::new().unwrap();
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = events.clone();
    let reply = client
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
    assert_eq!(reply.usage.total_tokens, Some(15));
    assert_eq!(reply.message.tool_calls.len(), 2);
    assert_eq!(
        reply.message.tool_calls[0].arguments,
        json!({"path":"雪.txt"})
    );
    assert_eq!(
        reply.message.provider_extensions["reasoning_content"],
        "思考"
    );
    let deltas = events.lock().unwrap();
    assert_eq!(
        deltas
            .iter()
            .filter_map(|v| v["text_delta"].as_str())
            .collect::<String>(),
        "雪花"
    );
    assert!(deltas
        .iter()
        .all(|v| v["text_delta"].as_str() != Some("思考")));
    drop(deltas);
    let mut history = spec.messages.clone();
    for call in &reply.message.tool_calls {
        assert!(call.provider_call_id.is_some());
    }
    history.push(reply.message.clone());
    history.extend(
        reply
            .message
            .tool_calls
            .iter()
            .map(|call| result(&call.tool_call_id, "ok")),
    );
    let body = ModelClient::request_body(&spec, &history).unwrap();
    let final_reply = client
        .complete_stream(&spec.model, &body, noop())
        .await
        .unwrap();
    assert_eq!(final_reply.finish_reason, "stop");
    task.await.unwrap();
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 2); // JSON fallback did not resend.
    assert_eq!(requests[0].body["stream"], true);
    assert_eq!(requests[0].body["stream_options"]["include_usage"], true);
    assert_eq!(requests[1].body["messages"][3]["tool_call_id"], "native-a");
    assert_eq!(requests[1].body["messages"][4]["tool_call_id"], "native-b");
}

#[tokio::test]
async fn anthropic_stream_preserves_signed_blocks_citations_and_tool_result() {
    let frames = vec![
        event(
            "message_start",
            json!({"type":"message_start","message":{"id":"a","type":"message","role":"assistant","content":[],"usage":{"input_tokens":5,"cache_read_input_tokens":3,"cache_creation_input_tokens":2,"output_tokens":1}}}),
        ),
        event(
            "content_block_start",
            json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}),
        ),
        event(
            "content_block_delta",
            json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"private native thought"}}),
        ),
        event(
            "content_block_delta",
            json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"signed-opaque"}}),
        ),
        event(
            "content_block_stop",
            json!({"type":"content_block_stop","index":0}),
        ),
        event(
            "content_block_start",
            json!({"type":"content_block_start","index":1,"content_block":{"type":"text","text":"","citations":[]}}),
        ),
        event(
            "content_block_delta",
            json!({"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"visible"}}),
        ),
        event(
            "content_block_delta",
            json!({"type":"content_block_delta","index":1,"delta":{"type":"citations_delta","citation":{"type":"char_location","document_index":0,"start_char_index":0,"end_char_index":1,"cited_text":"x"}}}),
        ),
        event(
            "content_block_stop",
            json!({"type":"content_block_stop","index":1}),
        ),
        event(
            "content_block_start",
            json!({"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"native-tool","name":"write_file","input":{}}}),
        ),
        event(
            "content_block_delta",
            json!({"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"path\":"}}),
        ),
        event(
            "content_block_delta",
            json!({"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"\"x.txt\"}"}}),
        ),
        event(
            "content_block_stop",
            json!({"type":"content_block_stop","index":2}),
        ),
        event(
            "new_provider_event",
            json!({"type":"new_provider_event","extension":true}),
        ),
        event(
            "message_delta",
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use","stop_sequence":null},"usage":{"output_tokens":4}}),
        ),
        event("message_stop", json!({"type":"message_stop"})),
    ];
    let final_raw = json!({"role":"assistant","content":[{"type":"text","text":"done"}],"stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":1}});
    let (base, requests, task) = server(vec![Plan::sse(frames), Plan::json(final_raw)]).await;
    let spec = spec("anthropic", base);
    let events = Arc::new(Mutex::new(Vec::new()));
    let saved = events.clone();
    let client = ModelClient::new().unwrap();
    let reply = client
        .complete_stream(
            &spec.model,
            &ModelClient::request_body(&spec, &spec.messages).unwrap(),
            Arc::new(move |v| saved.lock().unwrap().push(v)),
        )
        .await
        .unwrap();
    assert_eq!(reply.raw["content"][0]["signature"], "signed-opaque");
    assert_eq!(reply.raw["content"][1]["citations"][0]["cited_text"], "x");
    assert_eq!(reply.usage.input_tokens, Some(10));
    assert_eq!(reply.usage.total_tokens, Some(14));
    assert_eq!(
        events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| e["text_delta"].as_str())
            .collect::<String>(),
        "visible"
    );
    let mut history = spec.messages.clone();
    history.push(reply.message.clone());
    let mut tool = result(&reply.message.tool_calls[0].tool_call_id, "failed safely");
    tool.provider_extensions
        .insert("is_error".into(), json!(true));
    history.push(tool);
    client
        .complete(
            &spec.model,
            &ModelClient::request_body(&spec, &history).unwrap(),
        )
        .await
        .unwrap();
    task.await.unwrap();
    let requests = requests.lock().unwrap();
    assert!(requests[0].head.starts_with("POST /v1/messages "));
    assert!(requests[0].head.contains("anthropic-version: 2023-06-01"));
    assert_eq!(
        requests[1].body["messages"][1]["content"][0]["signature"],
        "signed-opaque"
    );
    assert_eq!(
        requests[1].body["messages"][2]["content"][0]["tool_use_id"],
        "native-tool"
    );
    assert_eq!(
        requests[1].body["messages"][2]["content"][0]["is_error"],
        true
    );
}

#[tokio::test]
async fn gemini_stream_keeps_part_signatures_multimodal_input_and_native_ids() {
    let frames = vec![
        chat(
            json!({"candidates":[{"index":0,"content":{"role":"model","parts":[{"text":"thought","thought":true,"thoughtSignature":"sig-thought"}]}}]}),
        ),
        chat(
            json!({"candidates":[{"index":0,"content":{"role":"model","parts":[{"text":"visible"},{"functionCall":{"id":"call-native","name":"write_file","args":{"path":"x.txt"}},"thoughtSignature":"sig-call"},{"functionCall":{"name":"clock"}},{"text":"","thoughtSignature":"sig-empty"}]},"finishReason":"STOP","safetyRatings":[]}],"usageMetadata":{"promptTokenCount":10,"cachedContentTokenCount":2,"candidatesTokenCount":3,"thoughtsTokenCount":4,"totalTokenCount":17}}),
        ),
    ];
    let last = json!({"candidates":[{"content":{"role":"model","parts":[{"text":"done"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":1,"candidatesTokenCount":1,"totalTokenCount":2}});
    let (base, requests, task) = server(vec![Plan::sse(frames), Plan::json(last)]).await;
    let mut spec = spec("gemini", format!("{base}/v1beta"));
    spec.tools.push(ToolSpec {
        name: "clock".into(),
        description: "read clock".into(),
        input_schema: json!({"type":"object","properties":{}}),
    });
    spec.model.extra_body.insert(
        "generationConfig".into(),
        json!({"thinkingConfig":{"thinkingBudget":128}}),
    );
    spec.messages[1].content.push(ContentBlock::Native {
        provider: "gemini".into(),
        data: json!({"inlineData":{"mimeType":"image/png","data":"aGVsbG8="}}),
    });
    let key_env = format!("AROS_TEST_MODEL_KEY_{}", uuid::Uuid::new_v4().simple());
    std::env::set_var(&key_env, "deterministic-test-key");
    spec.model.api_key_env = Some(key_env.clone());
    let events = Arc::new(Mutex::new(Vec::new()));
    let saved = events.clone();
    let client = ModelClient::new().unwrap();
    let reply = client
        .complete_stream(
            &spec.model,
            &ModelClient::request_body(&spec, &spec.messages).unwrap(),
            Arc::new(move |v| saved.lock().unwrap().push(v)),
        )
        .await
        .unwrap();
    assert_eq!(reply.finish_reason, "tool_calls");
    assert_eq!(reply.usage.input_tokens, Some(10));
    assert_eq!(reply.usage.output_tokens, Some(7));
    assert_eq!(reply.message.tool_calls.len(), 2);
    assert_eq!(reply.message.tool_calls[1].arguments, json!({}));
    assert_eq!(reply.message.tool_calls[1].provider_call_id, None);
    assert_eq!(reply.usage.total_tokens, Some(17));
    assert_eq!(
        events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| e["text_delta"].as_str())
            .collect::<String>(),
        "visible"
    );
    let mut history = spec.messages.clone();
    history.push(reply.message.clone());
    history.extend(
        reply
            .message
            .tool_calls
            .iter()
            .map(|call| result(&call.tool_call_id, "{\"ok\":true}")),
    );
    let tool = history.last_mut().unwrap();
    tool.provider_extensions.insert(
        crate::runtime_observation::USAGE_EXTENSION.into(),
        json!({"content_index":tool.content.len(),"facts":{"kind":"runtime_usage","turn_count":1}}),
    );
    tool.content.push(ContentBlock::Text {
        text: "\nRuntime usage observation\n{\"kind\":\"runtime_usage\",\"turn_count\":1}".into(),
    });
    client
        .complete(
            &spec.model,
            &ModelClient::request_body(&spec, &history).unwrap(),
        )
        .await
        .unwrap();
    std::env::remove_var(key_env);
    task.await.unwrap();
    let requests = requests.lock().unwrap();
    assert!(requests[0]
        .head
        .starts_with("POST /v1beta/models/configured-model:streamGenerateContent?alt=sse "));
    assert!(requests[0]
        .head
        .contains("x-goog-api-key: deterministic-test-key"));
    assert!(!requests[0].head.lines().next().unwrap().contains("key="));
    assert_eq!(
        requests[0].body["generationConfig"]["thinkingConfig"]["thinkingBudget"],
        128
    );
    assert_eq!(
        requests[0].body["contents"][0]["parts"][1]["inlineData"]["mimeType"],
        "image/png"
    );
    assert_eq!(
        requests[1].body["contents"][1]["parts"][0]["thoughtSignature"],
        "sig-thought"
    );
    assert_eq!(
        requests[1].body["contents"][1]["parts"][2]["thoughtSignature"],
        "sig-call"
    );
    assert_eq!(
        requests[1].body["contents"][1]["parts"][4]["thoughtSignature"],
        "sig-empty"
    );
    assert_eq!(
        requests[1].body["contents"][1]["parts"]
            .as_array()
            .unwrap()
            .len(),
        5
    );
    assert!(
        requests[1].body["contents"][2]["parts"][1]["functionResponse"]
            .get("id")
            .is_none()
    );
    assert_eq!(
        requests[1].body["contents"][2]["parts"][0]["functionResponse"]["id"],
        "call-native"
    );
    assert_eq!(
        requests[1].body["contents"][2]["parts"][0]["functionResponse"]["response"]["result"]["ok"],
        true
    );
    let observed = &requests[1].body["contents"][2]["parts"][1]["functionResponse"]["response"];
    assert_eq!(observed["result"]["ok"], true);
    assert_eq!(observed["runtime_usage"]["turn_count"], 1);
}

#[tokio::test]
async fn typed_failures_do_not_expose_credentials_or_complete_partial_streams() {
    let mut quota =
        Plan::json(json!({"error":{"code":"insufficient_quota","message":"secret-echo"}}));
    quota.status = 429;
    quota.headers = "Retry-After: 60\r\n";
    let mut rate =
        Plan::json(json!({"error":{"code":"rate_limit_exceeded","message":"secret-echo"}}));
    rate.status = 429;
    rate.headers = "Retry-After: 2\r\n";
    let mut auth =
        Plan::json(json!({"error":{"type":"authentication_error","message":"secret-echo"}}));
    auth.status = 401;
    let error_stream = Plan::sse(vec![event(
        "error",
        json!({"type":"error","error":{"type":"overloaded_error","message":"secret-echo"}}),
    )]);
    let unfinished = Plan::sse(vec![chat(
        json!({"choices":[{"index":0,"delta":{"content":"partial"},"finish_reason":null}]}),
    )]);
    let missing_finish_reason = Plan::sse(vec![
        chat(
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"c","type":"function","function":{"name":"write_file","arguments":"{\"path\":"}}]},"finish_reason":null}]}),
        ),
        "data: [DONE]\n\n".into(),
    ]);
    let missing_done = Plan::sse(vec![chat(
        json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"c","type":"function","function":{"name":"write_file","arguments":"{\"path\":"}}]},"finish_reason":"tool_calls"}]}),
    )]);
    let (base, requests, task) = server(vec![
        quota,
        rate,
        auth,
        error_stream,
        unfinished,
        missing_finish_reason,
        missing_done,
    ])
    .await;
    let mut spec = spec("openai_compatible", base);
    spec.model.credential_ref = Some("failure-fixture".into());
    let body = ModelClient::request_body(&spec, &spec.messages).unwrap();
    let client = ModelClient::new().unwrap().with_credential_resolver(Arc::new(|_, _| Ok("secret-echo".into())));
    for (code, retryable, delay) in [
        ("quota_exhausted", false, None),
        ("rate_limited", true, Some(2000)),
        ("authentication", false, None),
        ("service_unavailable", true, None),
        ("stream_interrupted", true, None),
        ("stream_interrupted", true, None),
        ("stream_interrupted", true, None),
    ] {
        let error = client
            .complete_stream(
                &spec.model,
                &body,
                Arc::new(|v: Value| assert!(!v.to_string().contains("secret-echo"))),
            )
            .await
            .unwrap_err();
        let info = error.info();
        assert_eq!(info.code, code);
        assert_eq!(info.retryable, retryable);
        assert_eq!(
            info.details.get("retry_after_ms").and_then(Value::as_u64),
            delay
        );
        assert!(!error.to_string().contains("secret-echo"));
    }
    task.await.unwrap();
    assert_eq!(requests.lock().unwrap().len(), 7); // No adapter-level retry loop.
}

#[tokio::test]
async fn completed_chat_arguments_use_the_same_tool_error_projection_in_both_transports() {
    let arguments = ["{\"path\":", "[\"not-an-object\"]", "null", ""];
    let mut plans = Vec::new();
    for arguments in arguments {
        let call = json!({"id":"bad-call","type":"function","function":{"name":"write_file","arguments":arguments}});
        let raw = json!({"choices":[{"message":{"role":"assistant","tool_calls":[call]},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":7,"completion_tokens":3,"total_tokens":10}});
        plans.push(Plan::json(raw));
        let mut delta_call = call;
        delta_call["index"] = json!(0);
        plans.push(Plan::sse(vec![
            chat(json!({"choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[delta_call]},"finish_reason":null}]})),
            chat(json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]})),
            chat(json!({"choices":[],"usage":{"prompt_tokens":7,"completion_tokens":3,"total_tokens":10}})),
            "data: [DONE]\n\n".into(),
        ]));
    }
    let (base, requests, task) = server(plans).await;
    let spec = spec("openai_compatible", base);
    let body = ModelClient::request_body(&spec, &spec.messages).unwrap();
    let client = ModelClient::new().unwrap();
    for arguments in arguments {
        let replies = [
            client.complete(&spec.model, &body).await.unwrap(),
            client
                .complete_stream(&spec.model, &body, noop())
                .await
                .unwrap(),
        ];
        for reply in replies {
            assert_eq!(reply.finish_reason, "tool_calls");
            assert_eq!(reply.usage.total_tokens, Some(10));
            assert_eq!(
                reply.message.tool_calls[0].arguments,
                json!({"_invalid_json_arguments":arguments})
            );
            assert_eq!(
                reply.message.provider_extensions["tool_calls"][0]["function"]["arguments"],
                arguments
            );
            assert_eq!(
                reply.raw["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"],
                arguments
            );
        }
    }
    task.await.unwrap();
    assert_eq!(requests.lock().unwrap().len(), arguments.len() * 2);
}

#[tokio::test]
async fn malformed_completed_tools_return_errors_and_the_next_turn_can_correct_them() {
    use crate::{builtin_tools, Harness};
    use aros_execution::LocalExecutor;
    use aros_protocol::{DomainRef, RunEventKind, RunStatus, Scope, ToolResult};

    let malformed_shell = r#"{"command":["sh","-c","printf incorrect > should-not-exist"],"#;
    let bad_calls = json!([
        {"index":0,"id":"bad-owner","type":"function","function":{"name":"owner_task","arguments":"{"}},
        {"index":1,"id":"bad-list","type":"function","function":{"name":"list_files","arguments":"[]"}},
        {"index":2,"id":"bad-shell","type":"function","function":{"name":"shell","arguments":malformed_shell}},
    ]);
    let first = Plan::sse(vec![
        chat(
            json!({"choices":[{"index":0,"delta":{"role":"assistant","tool_calls":bad_calls},"finish_reason":null}]}),
        ),
        chat(json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]})),
        chat(
            json!({"choices":[],"usage":{"prompt_tokens":7,"completion_tokens":3,"total_tokens":10}}),
        ),
        "data: [DONE]\n\n".into(),
    ]);
    let corrected = Plan::sse(vec![
        chat(
            json!({"choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"index":0,"id":"corrected","type":"function","function":{"name":"write_file","arguments":"{\"path\":\"result.txt\","}}]},"finish_reason":null}]}),
        ),
        chat(
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"content\":\"corrected once\"}"}}]},"finish_reason":"tool_calls"}]}),
        ),
        "data: [DONE]\n\n".into(),
    ]);
    let final_reply = Plan::json(
        json!({"choices":[{"message":{"role":"assistant","content":"recovered"},"finish_reason":"stop"}]}),
    );
    let (base, requests, task) = server(vec![first, corrected, final_reply]).await;
    let temp = tempfile::tempdir().unwrap();
    let executor = Arc::new(
        LocalExecutor::open(temp.path().join("workspace"), temp.path().join("execution")).unwrap(),
    );
    let database = temp.path().join("harness.sqlite");
    let harness = Harness::open(&database, executor.clone()).unwrap();
    let mut spec = spec("openai_compatible", base);
    spec.run_id = "tool-error-recovery".into();
    spec.scope = Scope {
        user_id: "user".into(),
        workspace_id: "workspace".into(),
        ..Default::default()
    };
    spec.domain = DomainRef {
        id: "owner-research".into(),
        ..Default::default()
    };
    spec.workspace_root = executor.workspace().root().to_string_lossy().into();
    spec.tools = builtin_tools();
    spec.tools.push(ToolSpec {
        name: "owner_task".into(),
        description: "Owner-provided tool".into(),
        input_schema: json!({"type":"object"}),
    });
    spec.external_tools = vec!["owner_task".into()];
    harness.submit_run(spec).unwrap();
    let done = tokio::time::timeout(Duration::from_secs(5), harness.drive("tool-error-recovery"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(done.status, RunStatus::Completed);
    assert_eq!(done.turn_count, 3);
    assert!(!executor
        .workspace()
        .root()
        .join("should-not-exist")
        .exists());
    assert_eq!(
        std::fs::read_to_string(executor.workspace().root().join("result.txt")).unwrap(),
        "corrected once"
    );
    let bad_shell = done
        .messages
        .iter()
        .flat_map(|message| &message.tool_calls)
        .find(|call| call.provider_call_id.as_deref() == Some("bad-shell"))
        .unwrap();
    assert!(executor
        .receipt(&format!("exec-{}", bad_shell.tool_call_id))
        .unwrap()
        .is_none());
    let events = harness.read_events("tool-error-recovery", 0, 1000).unwrap();
    let results: Vec<ToolResult> = events
        .iter()
        .filter(|event| event.kind == RunEventKind::ToolCompleted)
        .map(|event| serde_json::from_value(event.data["result"].clone()).unwrap())
        .collect();
    assert_eq!(results.len(), 4);
    assert!(results[..3].iter().all(|result| result.is_error));
    assert!(!results[3].is_error);
    assert!(!events
        .iter()
        .any(|event| event.kind == RunEventKind::ModelAttemptFailed));
    let connection = rusqlite::Connection::open(&database).unwrap();
    let (attempts, failed): (u64, u64) = connection.query_row("SELECT COUNT(*),COUNT(CASE WHEN a.status='failed' THEN 1 END) FROM model_attempts a JOIN turns t ON a.turn_id=t.turn_id WHERE t.run_id='tool-error-recovery'", [], |row|Ok((row.get(0)?,row.get(1)?))).unwrap();
    assert_eq!((attempts, failed), (3, 0));
    let first_usage: String = connection
        .query_row(
            "SELECT usage FROM turns WHERE run_id='tool-error-recovery' AND ordinal=1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&first_usage).unwrap()["total_tokens"],
        10
    );
    task.await.unwrap();
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    let followup = requests[1].body["messages"].as_array().unwrap();
    let assistant = followup
        .iter()
        .find(|message| message["role"] == "assistant")
        .unwrap();
    assert_eq!(assistant["tool_calls"][0]["function"]["arguments"], "{");
    assert_eq!(assistant["tool_calls"][1]["function"]["arguments"], "[]");
    assert_eq!(
        assistant["tool_calls"][2]["function"]["arguments"],
        malformed_shell
    );
    let errors: Vec<&Value> = followup
        .iter()
        .filter(|message| message["role"] == "tool")
        .collect();
    assert_eq!(errors.len(), 3);
    for (result, id) in errors.iter().zip(["bad-owner", "bad-list", "bad-shell"]) {
        assert_eq!(result["tool_call_id"], id);
        assert!(result["content"]
            .to_string()
            .contains("tool arguments were not valid JSON"));
    }
    assert!(requests[2].body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .any(|message| message["role"] == "tool" && message["tool_call_id"] == "corrected"));
}

#[test]
fn sse_framing_supports_multiline_data_and_partial_utf8() {
    let input = "\u{feff}: hello\r\nevent: example\r\ndata: {\"text\":\r\ndata: \"雪\"}\r\n\r\n";
    let mut decoder = super::sse::Decoder::default();
    let mut events = Vec::new();
    for byte in input.as_bytes() {
        events.extend(decoder.push(&[*byte]).unwrap());
    }
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, "example");
    assert_eq!(
        serde_json::from_str::<Value>(&events[0].data).unwrap()["text"],
        "雪"
    );
    assert!(!decoder.has_partial_event());
}

#[tokio::test]
async fn responses_stream_replays_native_items_and_original_call_ids() {
    let native_output = json!([
        {"type":"reasoning","id":"reason-1","summary":[{"type":"summary_text","text":"opaque method"}],"encrypted_content":"opaque-encrypted-reasoning"},
        {"type":"message","id":"message-1","role":"assistant","status":"completed","content":[{"type":"output_text","text":"visible","annotations":[{"type":"url_citation","url":"https://example.test/","title":"source","start_index":0,"end_index":1}]}]},
        {"type":"function_call","id":"item-call-1","call_id":"call-1","name":"write_file","arguments":"{\"path\":\"x.txt\"}","status":"completed"}
    ]);
    let raw = json!({"id":"resp-1","object":"response","status":"completed","output":native_output,"usage":{"input_tokens":9,"output_tokens":5,"total_tokens":14}});
    let frames = vec![
        event(
            "response.created",
            json!({"type":"response.created","sequence_number":0,"response":{"id":"resp-1","status":"in_progress","output":[]}}),
        ),
        event(
            "response.reasoning_summary_text.delta",
            json!({"type":"response.reasoning_summary_text.delta","delta":"opaque method","sequence_number":1}),
        ),
        event(
            "response.output_text.delta",
            json!({"type":"response.output_text.delta","delta":"vis","item_id":"message-1","output_index":1,"content_index":0,"sequence_number":2}),
        ),
        event(
            "response.output_text.delta",
            json!({"type":"response.output_text.delta","delta":"ible","item_id":"message-1","output_index":1,"content_index":0,"sequence_number":3}),
        ),
        event(
            "response.function_call_arguments.delta",
            json!({"type":"response.function_call_arguments.delta","delta":"{\"path\":","item_id":"item-call-1","output_index":2,"sequence_number":4}),
        ),
        event(
            "response.function_call_arguments.delta",
            json!({"type":"response.function_call_arguments.delta","delta":"\"x.txt\"}","item_id":"item-call-1","output_index":2,"sequence_number":5}),
        ),
        event(
            "response.completed",
            json!({"type":"response.completed","sequence_number":6,"response":raw}),
        ),
    ];
    let final_raw = json!({"id":"resp-2","status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"done","annotations":[]}]}],"usage":{"input_tokens":4,"output_tokens":2,"total_tokens":6}});
    let (base, requests, task) = server(vec![Plan::sse(frames), Plan::json(final_raw)]).await;
    let mut spec = spec("openai_responses", format!("{base}/v1"));
    spec.model
        .extra_body
        .insert("reasoning".into(), json!({"effort":"high"}));
    spec.messages[1].content.push(ContentBlock::Native { provider:"openai_responses".into(), data:json!({"type":"input_image","image_url":"data:image/png;base64,aGVsbG8=","detail":"auto"}) });
    let client = ModelClient::new().unwrap();
    let events = Arc::new(Mutex::new(Vec::new()));
    let saved = events.clone();
    let reply = client
        .complete_stream(
            &spec.model,
            &ModelClient::request_body(&spec, &spec.messages).unwrap(),
            Arc::new(move |v| saved.lock().unwrap().push(v)),
        )
        .await
        .unwrap();
    assert_eq!(reply.raw, raw);
    assert_eq!(reply.finish_reason, "tool_calls");
    assert_eq!(reply.usage.total_tokens, Some(14));
    assert_eq!(
        reply.message.tool_calls[0].arguments,
        json!({"path":"x.txt"})
    );
    assert_eq!(
        events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|event| event["text_delta"].as_str())
            .collect::<String>(),
        "visible"
    );
    let mut history = spec.messages.clone();
    history.push(reply.message.clone());
    history.push(result(&reply.message.tool_calls[0].tool_call_id, "ok"));
    // Imported or cross-provider history has no native response_output items.
    let draft = r#"{"answer":"The quadrature error satisfies e=O(h^2)."}"#;
    history.push(Message::text("retained-draft", MessageRole::Assistant, draft));
    history.push(Message::text("follow-up", MessageRole::User, "Explain the result in prose."));
    let final_reply = client
        .complete(
            &spec.model,
            &ModelClient::request_body(&spec, &history).unwrap(),
        )
        .await
        .unwrap();
    assert!(ModelClient::is_final_response(
        "openai_responses",
        &final_reply.raw
    ));
    task.await.unwrap();
    let requests = requests.lock().unwrap();
    assert!(requests[0].head.starts_with("POST /v1/responses "));
    assert_eq!(requests[0].body["store"], false);
    assert_eq!(requests[0].body["reasoning"]["effort"], "high");
    assert_eq!(requests[0].body["tools"][0]["strict"], false);
    assert_eq!(
        &requests[1].body["input"].as_array().unwrap()[2..5],
        native_output.as_array().unwrap()
    );
    assert_eq!(requests[1].body["input"][5]["type"], "function_call_output");
    assert_eq!(requests[1].body["input"][5]["call_id"], "call-1");
    assert_eq!(requests[1].body["input"][5]["output"], "ok");
    assert_eq!(requests[1].body["input"][6], json!({
        "role": "assistant", "content": [{"type": "output_text", "text": draft}],
    }));
    assert_eq!(requests[1].body["input"][7], json!({
        "role": "user", "content": [{"type": "input_text", "text": "Explain the result in prose."}],
    }));
}

#[tokio::test]
async fn responses_errors_and_missing_terminal_events_never_become_completed_calls() {
    let failed = Plan::sse(vec![event(
        "response.failed",
        json!({"type":"response.failed","response":{"status":"failed","error":{"code":"server_error","message":"secret-echo"},"output":[]}}),
    )]);
    let unfinished = Plan::sse(vec![event(
        "response.output_item.done",
        json!({"type":"response.output_item.done","item":{"type":"function_call","call_id":"x","name":"write_file","arguments":"{}"}}),
    )]);
    let malformed = Plan::sse(vec![event(
        "response.completed",
        json!({"type":"response.completed","response":{"status":"completed","output":[{"type":"function_call","call_id":"x","name":"write_file","arguments":"{\"path\":"}]}}),
    )]);
    let (base, _, task) = server(vec![failed, unfinished, malformed]).await;
    let spec = spec("openai_responses", base);
    let body = ModelClient::request_body(&spec, &spec.messages).unwrap();
    let client = ModelClient::new().unwrap();
    for code in [
        "service_unavailable",
        "stream_interrupted",
        "invalid_response",
    ] {
        let error = client
            .complete_stream(
                &spec.model,
                &body,
                Arc::new(|event: Value| assert!(!event.to_string().contains("secret-echo"))),
            )
            .await
            .unwrap_err();
        assert_eq!(error.info().code, code);
    }
    task.await.unwrap();
}

#[tokio::test]
async fn responses_invalid_tool_arguments_keep_provider_incomplete_reason() {
    // Reduced from a terminal response whose parallel arguments degenerated
    // into error-like text before the provider's output limit was reached.
    let arguments = r#"{"tool_uses":[{"recipient_name":"functions.shell","parameters":{"command":["python3","-c","print('reading')]}}]} tool_schema / system error: <json parse error> (This tool use failed and DID NOT run; correct your parameters and try again if you still need this tool.)"#;
    let raw = json!({
        "id": "incomplete-tool-response",
        "status": "incomplete",
        "incomplete_details": {"reason": "max_output_tokens"},
        "max_output_tokens": null,
        "output": [{"type": "function_call", "call_id": "parallel-call", "name": "parallel",
                    "status": "incomplete", "arguments": arguments}],
        "usage": {"input_tokens": 9944, "output_tokens": 128000, "total_tokens": 137944}
    });
    let frames = vec![
        event(
            "response.function_call_arguments.done",
            json!({"type":"response.function_call_arguments.done","arguments":arguments}),
        ),
        event(
            "response.incomplete",
            json!({"type":"response.incomplete","response":raw}),
        ),
    ];
    let mut completed = raw.clone();
    completed["status"] = json!("completed");
    completed["incomplete_details"] = Value::Null;
    let (base, requests, task) =
        server(vec![Plan::sse(frames), Plan::json(raw), Plan::json(completed)]).await;
    let mut spec = spec("openai_responses", base);
    spec.model.max_output_tokens = None;
    let body = ModelClient::request_body(&spec, &spec.messages).unwrap();
    let client = ModelClient::new().unwrap();
    let original_message = "Responses tool arguments are not complete JSON";
    for (streaming, suffix) in [
        (true, "; response incomplete: max_output_tokens"),
        (false, "; response incomplete: max_output_tokens"),
        (false, ""),
    ] {
        let result = if streaming {
            client.complete_stream(&spec.model, &body, noop()).await
        } else {
            client.complete(&spec.model, &body).await
        };
        let error = result.unwrap_err().info();
        assert_eq!(error.code, "invalid_response");
        assert!(!error.retryable);
        assert!(error.details.is_empty());
        assert_eq!(error.message, format!("{original_message}{suffix}"));
    }
    task.await.unwrap();
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert!(requests
        .iter()
        .all(|request| request.body.get("max_output_tokens").is_none()));
}

#[tokio::test]
async fn credential_references_are_resolved_at_dispatch_and_endpoint_queries_survive() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let (base, requests, task) =
        server(vec![Plan::json(final_chat()), Plan::json(final_chat())]).await;
    let mut spec = spec("openai_compatible",format!("{base}/compatible/deployments/custom/chat/completions?api-version=from-url&feature=keep"));
    spec.model.credential_ref = Some("local-route".into());
    spec.model
        .provider_options
        .insert("api_key_header".into(), json!("api-key"));
    spec.model.provider_options.insert(
        "query".into(),
        json!({"api-version":"configured","route":"a b"}),
    );
    let body = ModelClient::request_body(&spec, &spec.messages).unwrap();
    let count = Arc::new(AtomicUsize::new(0));
    let called = count.clone();
    let client = ModelClient::new()
        .unwrap()
        .with_credential_resolver(Arc::new(move |reference, _| {
            assert_eq!(reference, "local-route");
            called.fetch_add(1, Ordering::SeqCst);
            Ok("test-resolved-key".into())
        }));
    ModelClient::check_configuration(&spec.model).unwrap();
    assert_eq!(count.load(Ordering::SeqCst), 0);
    assert_eq!(
        ModelClient::new()
            .unwrap()
            .complete(&spec.model, &body)
            .await
            .unwrap_err()
            .info()
            .code,
        "configuration_incomplete"
    );
    let mut conflicting = spec.model.clone();
    conflicting.api_key_env = Some("UNUSED_TEST_VAR".into());
    assert!(ModelClient::check_configuration(&conflicting).is_err());
    client
        .complete_stream(&spec.model, &body, noop())
        .await
        .unwrap();
    client.complete(&spec.model, &body).await.unwrap();
    assert_eq!(count.load(Ordering::SeqCst), 2);
    task.await.unwrap();
    let requests = requests.lock().unwrap();
    for request in requests.iter() {
        let target = request
            .head
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap();
        let url = reqwest::Url::parse(&format!("{base}{target}")).unwrap();
        assert_eq!(
            url.path(),
            "/compatible/deployments/custom/chat/completions"
        );
        let query: std::collections::BTreeMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(query.get("api-version").unwrap(), "configured");
        assert_eq!(query.get("feature").unwrap(), "keep");
        assert_eq!(query.get("route").unwrap(), "a b");
        assert!(request.head.contains("api-key: test-resolved-key"));
        assert!(!request.head.contains("authorization:"));
        assert!(!request.body.to_string().contains("test-resolved-key"));
        assert!(!request.body.to_string().contains("credential_ref"));
    }
}

#[tokio::test]
async fn json_body_timeout_keeps_its_retryable_transport_classification() {
    let mut plan = Plan::json(Value::Null);
    plan.frames = vec!["{".into()];
    plan.first_delta = Some(Arc::new(Notify::new())); // hold the incomplete body
    let (base, requests, task) = server(vec![plan]).await;
    let mut spec = spec("openai_compatible", base);
    spec.model.request_timeout_ms = Some(50);
    let error = ModelClient::new()
        .unwrap()
        .complete_stream(
            &spec.model,
            &ModelClient::request_body(&spec, &spec.messages).unwrap(),
            noop(),
        )
        .await
        .unwrap_err();
    task.abort();
    assert_eq!(error.info().code, "timeout");
    assert!(error.info().retryable);
    assert_eq!(requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn catalogs_use_native_get_routes_credentials_and_preserve_metadata_and_cursors() {
    let openai = json!({"object":"list","data":[{"id":"route-model","object":"model","owned_by":"configured-provider","native_field":7}]});
    let anthropic = json!({"data":[{"id":"route-model","display_name":"Configured model","created_at":"2026-01-01T00:00:00Z"}],"has_more":true,"last_id":"route-model","first_id":"route-model"});
    let gemini = json!({"models":[{"name":"models/route-model","displayName":"Configured model","inputTokenLimit":1234,"supportedGenerationMethods":["generateContent"]}],"nextPageToken":"opaque-next"});
    let mut unavailable = Plan::json(json!({"error":{"type":"api_error","message":"catalog-test-key"}}));
    unavailable.status = 503;
    let (base, requests, task) = server(vec![
        Plan::json(openai.clone()),
        Plan::json(openai.clone()),
        Plan::json(anthropic.clone()),
        Plan::json(gemini.clone()),
        Plan::json(openai.clone()),
        unavailable,
    ])
    .await;
    let client = ModelClient::new()
        .unwrap()
        .with_credential_resolver(Arc::new(|reference, _| {
            assert_eq!(reference, "catalog-route");
            Ok("catalog-test-key".into())
        }));
    for (provider, path, expected) in [
        (
            "openai_compatible",
            "/proxy/v1/chat/completions?api-version=fixed",
            openai.clone(),
        ),
        (
            "openai_responses",
            "/proxy/v1/responses?api-version=fixed",
            openai.clone(),
        ),
        ("anthropic", "/proxy/v1/messages?limit=2", anthropic),
        (
            "gemini",
            "/proxy/v1beta/models/route-model:streamGenerateContent?alt=sse&pageSize=2",
            gemini,
        ),
    ] {
        let mut model = spec(provider, format!("{base}{path}")).model;
        model.model.clear();
        model.credential_ref = Some("catalog-route".into());
        assert_eq!(client.catalog(&model).await.unwrap(), expected);
    }
    let mut model = spec(
        "openai_compatible",
        format!("{base}/deployment/chat/completions"),
    )
    .model;
    model.credential_ref = Some("catalog-route".into());
    model
        .provider_options
        .insert("api_key_header".into(), json!("api-key"));
    model.provider_options.insert(
        "catalog_url".into(),
        json!("/custom/catalog?api-version=specified"),
    );
    model
        .provider_options
        .insert("query".into(), json!({"page":"next"}));
    assert_eq!(client.catalog(&model).await.unwrap(), openai);
    let error = client.catalog(&model).await.unwrap_err();
    assert_eq!(error.info().code, "service_unavailable");
    assert!(!error.to_string().contains("catalog-test-key"));
    task.await.unwrap();
    let requests = requests.lock().unwrap();
    let expected = [
        "/proxy/v1/models?api-version=fixed",
        "/proxy/v1/models?api-version=fixed",
        "/proxy/v1/models?limit=2",
        "/proxy/v1beta/models?pageSize=2",
        "/custom/catalog?api-version=specified&page=next",
        "/custom/catalog?api-version=specified&page=next",
    ];
    for (request, target) in requests.iter().zip(expected) {
        assert!(
            request.head.starts_with(&format!("GET {target} ")),
            "{}",
            request.head.lines().next().unwrap()
        );
        assert_eq!(request.body, Value::Null);
    }
    assert!(requests[0]
        .head
        .contains("authorization: Bearer catalog-test-key"));
    assert!(requests[1]
        .head
        .contains("authorization: Bearer catalog-test-key"));
    assert!(requests[2].head.contains("x-api-key: catalog-test-key"));
    assert!(requests[2].head.contains("anthropic-version: 2023-06-01"));
    assert!(requests[3]
        .head
        .contains("x-goog-api-key: catalog-test-key"));
    assert!(requests[4].head.contains("api-key: catalog-test-key"));
}

#[tokio::test]
async fn tool_images_use_legal_provider_content_and_chat_waits_for_all_parallel_results() {
    use aros_protocol::{AssetRef, ToolCall};
    const PIXEL: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+/hfoAAAAASUVORK5CYII=";
    let uri = format!("data:image/png;base64,{PIXEL}");
    let (base, requests, task) = server(vec![
        Plan::json(final_chat()),
        Plan::json(json!({"role":"assistant","content":[{"type":"text","text":"done"}],"stop_reason":"end_turn"})),
        Plan::json(json!({"candidates":[{"content":{"role":"model","parts":[{"text":"done"}]},"finishReason":"STOP"}]})),
        Plan::json(json!({"status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"done","annotations":[]}]}]})),
    ]).await;
    let client = ModelClient::new().unwrap();
    for provider in [
        "openai_compatible",
        "anthropic",
        "gemini",
        "openai_responses",
    ] {
        let mut spec = spec(provider, base.clone());
        let calls = vec![
            ToolCall {
                tool_call_id: "global-image".into(),
                provider_call_id: Some("native-image".into()),
                name: "read_image".into(),
                arguments: json!({"path":"source.png"}),
            },
            ToolCall {
                tool_call_id: "global-other".into(),
                provider_call_id: Some("native-other".into()),
                name: "other".into(),
                arguments: json!({}),
            },
        ];
        spec.messages.push(Message {
            tool_calls: calls,
            ..Message::text("assistant", MessageRole::Assistant, "Read evidence")
        });
        let mut image = result(
            "global-image",
            "source.png; original asset retained, rendered image below",
        );
        image.content.push(ContentBlock::Image {
            source: AssetRef {
                asset_id: "rendered-image".into(),
                uri: uri.clone(),
                media_type: "image/png".into(),
                ..Default::default()
            },
            detail: None,
        });
        spec.messages.push(image);
        spec.messages
            .push(result("global-other", "other tool finished"));
        spec.messages.push(Message::text(
            "followup",
            MessageRole::User,
            "Compare the evidence",
        ));
        if provider == "openai_compatible" {
            spec.messages[1].content.push(ContentBlock::Native {provider:provider.into(),data:json!({"type":"text","text":"native cached prefix","prompt_cache_breakpoint":{"mode":"explicit"}})});
            let mut unresolved = spec.messages.clone();
            unresolved.remove(4);
            assert!(ModelClient::request_body(&spec, &unresolved).is_err());
        }
        let body = ModelClient::request_body(&spec, &spec.messages).unwrap();
        client
            .complete_stream(&spec.model, &body, noop())
            .await
            .unwrap();
    }
    task.await.unwrap();
    let requests = requests.lock().unwrap();
    let chat = &requests[0].body["messages"];
    assert_eq!(
        chat[1]["content"][1]["prompt_cache_breakpoint"]["mode"],
        "explicit"
    );
    assert_eq!(chat[3]["role"], "tool");
    assert_eq!(chat[3]["tool_call_id"], "native-image");
    assert!(chat[3]["content"]
        .as_array()
        .unwrap()
        .iter()
        .all(|part| part["type"] == "text"));
    assert_eq!(chat[4]["role"], "tool");
    assert_eq!(chat[4]["tool_call_id"], "native-other");
    assert_eq!(chat[5]["role"], "user");
    assert!(chat[5]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("Tool result 1 images:"));
    assert!(!chat[3]["content"].to_string().contains("native-image"));
    assert!(!chat[5]["content"].to_string().contains("native-image"));
    assert_eq!(chat[5]["content"][1]["image_url"]["url"], uri);
    assert_eq!(chat[6]["content"], "Compare the evidence");
    let anthropic = &requests[1].body["messages"][2]["content"];
    assert_eq!(anthropic[0]["tool_use_id"], "native-image");
    assert_eq!(anthropic[0]["content"][1]["type"], "image");
    assert_eq!(anthropic[0]["content"][1]["source"]["data"], PIXEL);
    assert_eq!(anthropic[1]["tool_use_id"], "native-other");
    assert_eq!(anthropic[2]["text"], "Compare the evidence");
    let gemini = &requests[2].body["contents"][2]["parts"];
    assert_eq!(gemini[0]["functionResponse"]["id"], "native-image");
    assert_eq!(
        gemini[0]["functionResponse"]["parts"][0]["inlineData"]["data"],
        PIXEL
    );
    assert_eq!(
        gemini[0]["functionResponse"]["parts"][0]["inlineData"]["mimeType"],
        "image/png"
    );
    assert_eq!(gemini[1]["functionResponse"]["id"], "native-other");
    let responses = requests[3].body["input"].as_array().unwrap();
    let output = responses
        .iter()
        .find(|item| item["type"] == "function_call_output" && item["call_id"] == "native-image")
        .unwrap();
    assert_eq!(output["output"][0]["type"], "input_text");
    assert_eq!(output["output"][1]["type"], "input_image");
    assert_eq!(output["output"][1]["image_url"], uri);
}

#[test]
fn chat_tool_image_positions_follow_calls_across_reordered_results_and_batches() {
    use aros_protocol::{AssetRef, ToolCall};
    let mut run = spec("openai_compatible", "http://localhost/v1".into());
    for batch in 1..=2 {
        let calls: Vec<_> = (1..=2).map(|position| ToolCall {
            tool_call_id: format!("tool-{batch}-{position}"),
            provider_call_id: Some(format!("provider-{batch}-{position}")),
            name: "read_image".into(),
            arguments: json!({"path":format!("image-{position}.png")}),
        }).collect();
        run.messages.push(Message {
            tool_calls: calls.clone(),
            ..Message::text(format!("batch-{batch}"), MessageRole::Assistant, "")
        });
        for call in calls.iter().rev() {
            let mut image = result(&call.tool_call_id, "image loaded");
            image.content.push(ContentBlock::Image {
                source: AssetRef {
                    uri: "https://example.com/image.png".into(),
                    media_type: "image/png".into(),
                    ..Default::default()
                },
                detail: None,
            });
            run.messages.push(image);
        }
    }
    let body = ModelClient::request_body(&run, &run.messages).unwrap();
    for (batch, messages) in body["messages"].as_array().unwrap()[2..].chunks(4).enumerate() {
        assert_eq!(messages[1]["tool_call_id"], format!("provider-{}-2", batch + 1));
        assert_eq!(messages[2]["tool_call_id"], format!("provider-{}-1", batch + 1));
        assert_eq!(messages[3]["content"][0]["text"], "Tool result 2 images:");
        assert_eq!(messages[3]["content"][2]["text"], "Tool result 1 images:");
        assert!(!messages[3]["content"].to_string().contains("provider-"));
    }
}

#[tokio::test]
async fn broken_http_stream_discards_partial_tool_assembly_before_a_new_attempt() {
    let call = chat(
        json!({"choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"index":0,"type":"function","id":"native-call","function":{"name":"write_file","arguments":"{\"path\":\"x\"}"}}]},"finish_reason":null}]}),
    );
    let mut broken = Plan::sse(vec![call.clone()]);
    broken.end_http = false; // Abrupt TCP close without the HTTP chunk terminator.
    let successful = Plan::sse(vec![
        call,
        chat(json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]})),
        "data: [DONE]\n\n".into(),
    ]);
    let (base, requests, task) = server(vec![broken, successful]).await;
    let spec = spec("openai_compatible", base);
    let body = ModelClient::request_body(&spec, &spec.messages).unwrap();
    let client = ModelClient::new().unwrap();
    let error = client
        .complete_stream(&spec.model, &body, noop())
        .await
        .unwrap_err();
    assert_eq!(error.info().code, "stream_interrupted");
    let reply = client
        .complete_stream(&spec.model, &body, noop())
        .await
        .unwrap();
    assert_eq!(reply.message.tool_calls.len(), 1);
    assert_eq!(reply.message.tool_calls[0].arguments, json!({"path":"x"}));
    task.await.unwrap();
    let requests = requests.lock().unwrap();
    assert_eq!(requests[0].body, requests[1].body);
}

#[tokio::test]
async fn ollama_native_stream_preserves_thinking_tools_images_options_and_catalog() {
    use aros_protocol::AssetRef;
    const PIXEL: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+jRz4AAAAASUVORK5CYII=";
    let image = ContentBlock::Image {
        source: AssetRef {
            uri: format!("data:image/png;base64,{PIXEL}"),
            media_type: "image/png".into(),
            ..Default::default()
        },
        detail: None,
    };
    let call_a = json!({"id":"native-a","function":{"index":0,"name":"write_file","arguments":{"path":"雪.txt"},"native_hint":"retained"}});
    let call_b =
        json!({"function":{"index":1,"name":"write_file","arguments":{"path":"other.txt"}}});
    let early = Arc::new(Notify::new());
    let mut plan = Plan::ndjson(vec![
        json!({"model":"configured-model","message":{"role":"assistant","thinking":"先思"},"done":false}),
        json!({"message":{"role":"assistant","thinking":"考","content":"雪","tool_calls":[call_a]},"logprobs":[{"token":"雪","logprob":-0.2}],"done":false}),
        json!({"message":{"role":"assistant","content":"花","tool_calls":[call_b]},"logprobs":[{"token":"花","logprob":-0.3}],"done":false}),
        json!({"message":{"role":"assistant","content":""},"done":true,"done_reason":"stop","prompt_eval_count":17,"eval_count":4,"prompt_eval_cached_count":5,"total_duration":1234}),
    ]);
    plan.first_delta = Some(early.clone());
    let final_reply = json!({"message":{"role":"assistant","content":"finished"},"done":true,"done_reason":"stop"});
    let directory = json!({"models":[{"name":"configured-model","model":"configured-model","digest":"digest","details":{"family":"fixture","parameter_size":"small"}}]});
    let (base, requests, task) = server(vec![
        plan,
        Plan::json(final_reply),
        Plan::json(directory.clone()),
    ])
    .await;
    let mut spec = spec("ollama", format!("{base}/proxy/api/chat?route=local"));
    spec.messages[0].role = MessageRole::Developer;
    spec.messages[1].provider_extensions.insert("aros".into(), json!({"observation":"dialogue_branch"}));
    spec.messages[1].content.push(image.clone());
    spec.model.temperature = Some(0.25);
    spec.model
        .extra_body
        .insert("options".into(), json!({"num_predict":128,"num_ctx":8192}));
    spec.model.extra_body.insert("think".into(), json!(true));
    spec.model
        .extra_body
        .insert("keep_alive".into(), json!("1m"));
    spec.model
        .extra_body
        .insert("format".into(), json!({"type":"object"}));
    spec.model.provider_options.insert(
        "query".into(),
        json!({"route":"selected","transport":"native"}),
    );
    let client = ModelClient::new().unwrap();
    let events = Arc::new(Mutex::new(Vec::new()));
    let saved = events.clone();
    let reply = client
        .complete_stream(
            &spec.model,
            &ModelClient::request_body(&spec, &spec.messages).unwrap(),
            Arc::new(move |event| {
                saved.lock().unwrap().push(event);
                early.notify_one();
            }),
        )
        .await
        .unwrap();
    assert_eq!(reply.usage.input_tokens, Some(17));
    assert_eq!(reply.usage.output_tokens, Some(4));
    assert_eq!(reply.usage.total_tokens, Some(21));
    assert_eq!(
        ModelClient::usage("ollama", &reply.raw).total_tokens,
        Some(21)
    );
    assert!(!ModelClient::is_final_response("ollama", &reply.raw));
    assert_eq!(reply.raw["prompt_eval_cached_count"], 5);
    assert_eq!(reply.raw["logprobs"].as_array().unwrap().len(), 2);
    assert_eq!(reply.message.provider_extensions["thinking"], "先思考");
    assert_eq!(reply.message.tool_calls.len(), 2);
    assert_eq!(
        reply.message.tool_calls[0].provider_call_id.as_deref(),
        Some("native-a")
    );
    assert!(reply.message.tool_calls[1].provider_call_id.is_none());
    assert_eq!(reply.finish_reason, "tool_calls");
    let events = events.lock().unwrap();
    assert_eq!(
        events
            .iter()
            .filter_map(|event| event["text_delta"].as_str())
            .collect::<String>(),
        "雪花"
    );
    assert!(events[0].get("text_delta").is_none());
    assert_eq!(events[0]["data"]["message"]["thinking"], "先思");
    drop(events);
    let mut history = spec.messages.clone();
    let mut first_result = result(&reply.message.tool_calls[0].tool_call_id, "image of result");
    first_result.content.push(image);
    let mut second_result = result(&reply.message.tool_calls[1].tool_call_id, "second result");
    second_result.provider_extensions.insert(
        crate::runtime_observation::USAGE_EXTENSION.into(),
        json!({"content_index":1,"facts":{"kind":"runtime_usage","turn_count":1}}),
    );
    second_result.content.push(ContentBlock::Text {
        text: "\nRuntime usage observation\n{\"kind\":\"runtime_usage\",\"turn_count\":1}".into(),
    });
    history.push(reply.message);
    history.push(first_result);
    history.push(second_result);
    let final_reply = client
        .complete(
            &spec.model,
            &ModelClient::request_body(&spec, &history).unwrap(),
        )
        .await
        .unwrap();
    assert!(ModelClient::is_final_response("ollama", &final_reply.raw));
    assert!(final_reply.usage.total_tokens.is_none());
    let mut catalog_model = spec.model.clone();
    catalog_model.model.clear();
    assert_eq!(client.catalog(&catalog_model).await.unwrap(), directory);
    task.await.unwrap();
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert!(requests[0]
        .head
        .starts_with("POST /proxy/api/chat?route=selected&transport=native "));
    assert!(!requests[0]
        .head
        .to_ascii_lowercase()
        .contains("authorization:"));
    assert_eq!(requests[0].body["stream"], true);
    assert_eq!(
        requests[0].body["options"],
        json!({"temperature":0.25,"num_predict":128,"num_ctx":8192})
    );
    assert_eq!(requests[0].body["think"], true);
    assert_eq!(requests[0].body["keep_alive"], "1m");
    assert_eq!(requests[0].body["format"], json!({"type":"object"}));
    assert_eq!(
        requests[0].body["tools"][0]["function"]["parameters"],
        spec.tools[0].input_schema
    );
    assert_eq!(requests[0].body["messages"][0]["role"], "system");
    assert!(requests[0].body["messages"][1].get("aros").is_none());
    assert_eq!(requests[0].body["messages"][1]["images"], json!([PIXEL]));
    let followup = &requests[1].body;
    assert_eq!(followup["stream"], false);
    assert_eq!(followup["messages"][2]["thinking"], "先思考");
    assert_eq!(
        followup["messages"][2]["tool_calls"],
        json!([call_a, call_b])
    );
    assert_eq!(followup["messages"][3]["role"], "tool");
    assert_eq!(followup["messages"][3]["tool_name"], "write_file");
    assert_eq!(followup["messages"][3]["tool_call_id"], "native-a");
    assert_eq!(followup["messages"][3]["images"], json!([PIXEL]));
    assert_eq!(followup["messages"][4]["tool_name"], "write_file");
    assert!(followup["messages"][4].get("tool_call_id").is_none());
    assert!(followup["messages"][4].get(crate::runtime_observation::USAGE_EXTENSION).is_none());
    assert!(followup["messages"][4]["content"].as_str().unwrap()
        .starts_with("second result\nRuntime usage observation\n"));
    assert!(requests[2]
        .head
        .starts_with("GET /proxy/api/tags?route=selected&transport=native "));
    drop(requests);
    spec.messages[1].content = vec![ContentBlock::Image {
        source: AssetRef {
            uri: "https://example.test/image.png".into(),
            ..Default::default()
        },
        detail: None,
    }];
    assert!(matches!(
        ModelClient::request_body(&spec, &spec.messages),
        Err(crate::HarnessError::UnsupportedContent(_))
    ));
}

#[tokio::test]
async fn ollama_stream_errors_and_missing_terminal_never_return_partial_tools() {
    let call = json!({"message":{"role":"assistant","tool_calls":[{"function":{"index":0,"name":"write_file","arguments":{"path":"x"}}}]},"done":false});
    let mut truncated = Plan::ndjson(vec![call.clone()]);
    truncated.frames.push("{\"done\":true}".into()); // no NDJSON delimiter
    let mut not_found = Plan::json(json!({"error":"model missing: sensitive private filename"}));
    not_found.status = 404;
    let mut limited = Plan::json(json!({"error":"request limit: sensitive diagnostic"}));
    limited.status = 429;
    limited.headers = "Retry-After: 3\r\n";
    let (base, requests, task) = server(vec![
        Plan::ndjson(vec![call.clone(), json!({"error":"sensitive private path"})]),
        Plan::ndjson(vec![call]),
        truncated,
        Plan::ndjson(vec![json!({"message":{"role":"assistant","tool_calls":[{"function":{"name":"write_file","arguments":"{bad"}}]},"done":true})]),
        not_found, limited,
        Plan::json(json!({"message":{"role":"assistant","content":"JSON fallback"},"done":true})),
    ]).await;
    let spec = spec("ollama", format!("{base}/api"));
    let body = ModelClient::request_body(&spec, &spec.messages).unwrap();
    let client = ModelClient::new().unwrap();
    let events = Arc::new(Mutex::new(Vec::new()));
    for (index, expected) in [
        "stream_interrupted",
        "stream_interrupted",
        "stream_interrupted",
        "invalid_response",
        "invalid_request",
        "rate_limited",
    ]
    .iter()
    .enumerate()
    {
        let saved = events.clone();
        let error = client
            .complete_stream(
                &spec.model,
                &body,
                Arc::new(move |event| saved.lock().unwrap().push(event)),
            )
            .await
            .unwrap_err();
        assert_eq!(&error.info().code, expected);
        if index < 4 {
            assert!(!error.to_string().contains("sensitive"));
        } else {
            let message = if index == 4 {
                "model missing: sensitive private filename"
            } else {
                "request limit: sensitive diagnostic"
            };
            assert!(error.info().message.contains(message));
        }
        if index == 5 {
            assert_eq!(error.info().details["retry_after_ms"], 3000);
        }
    }
    assert!(!serde_json::to_string(&*events.lock().unwrap())
        .unwrap()
        .contains("sensitive"));
    let reply = client
        .complete_stream(&spec.model, &body, noop())
        .await
        .unwrap();
    assert_eq!(reply.finish_reason, "stop");
    task.await.unwrap();
    assert_eq!(requests.lock().unwrap().len(), 7); // no hidden inference retry
}

#[tokio::test]
async fn cancelling_ollama_closes_the_http_body_and_new_attempt_starts_clean() {
    let first = json!({"message":{"role":"assistant","content":"partial","tool_calls":[{"function":{"index":0,"name":"write_file","arguments":{"path":"x"}}}]},"done":false});
    let mut cancelled = Plan::ndjson(vec![first.clone()]);
    cancelled.expect_disconnect = true;
    let completed = Plan::ndjson(vec![
        first,
        json!({"message":{"role":"assistant","content":" complete"},"done":true,"done_reason":"stop"}),
    ]);
    let (base, requests, task) = server(vec![cancelled, completed]).await;
    let spec = spec("ollama", base);
    let body = ModelClient::request_body(&spec, &spec.messages).unwrap();
    let received = Arc::new(Notify::new());
    let observed = received.clone();
    let first_model = spec.model.clone();
    let first_body = body.clone();
    let attempt = tokio::spawn(async move {
        ModelClient::new()
            .unwrap()
            .complete_stream(
                &first_model,
                &first_body,
                Arc::new(move |_| observed.notify_one()),
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(2), received.notified())
        .await
        .unwrap();
    attempt.abort();
    assert!(attempt.await.unwrap_err().is_cancelled());
    let reply = ModelClient::new()
        .unwrap()
        .complete_stream(&spec.model, &body, noop())
        .await
        .unwrap();
    assert_eq!(reply.message.tool_calls.len(), 1);
    assert_eq!(reply.raw["message"]["content"], "partial complete");
    task.await.unwrap();
    let requests = requests.lock().unwrap();
    assert_eq!(requests[0].body, requests[1].body);
}

#[test]
fn retained_refusal_fields_do_not_complete_a_run() {
    for (provider, raw) in [
        ("openai", json!({"choices":[{"finish_reason":"stop","message":{
            "role":"assistant","content":null,"refusal":"Request declined."}}]})),
        ("openai_responses", json!({"status":"completed","output":[{
            "type":"message","role":"assistant","content":[{"type":"refusal","refusal":"Request declined."}]}]})),
    ] {
        let reply = ModelClient::restore_reply(provider, raw.clone()).unwrap();
        assert_eq!(reply.finish_reason, "refusal");
        assert_eq!(reply.raw, raw);
        assert!(!ModelClient::is_final_response(provider, &raw));
    }
    assert!(ModelClient::is_final_response("openai", &json!({"choices":[{
        "finish_reason":"stop","message":{"role":"assistant","refusal":null,"content":"Study refusal rates."}
    }]})));
}

#[tokio::test]
async fn explicit_context_and_output_limits_are_distinct_from_parameter_errors() {
    let mut context_error = Plan::json(
        json!({"error":{"code":"context_length_exceeded","message":"private prompt excerpt"}}),
    );
    context_error.status = 400;
    let mut generic_error = Plan::json(
        json!({"error":{"type":"invalid_request_error","message":"prompt is too long: private excerpt"}}),
    );
    generic_error.status = 400;
    let (base, _, task) = server(vec![
        context_error, generic_error,
        Plan::json(json!({"choices":[{"message":{"role":"assistant","content":"partial"},"finish_reason":"length"}]})),
        Plan::json(json!({"role":"assistant","content":[{"type":"text","text":"partial"}],"stop_reason":"model_context_window_exceeded"})),
        Plan::json(json!({"role":"assistant","content":[{"type":"text","text":"partial"}],"stop_reason":"max_tokens"})),
        Plan::json(json!({"candidates":[{"content":{"role":"model","parts":[{"text":"partial"}]},"finishReason":"MAX_TOKENS"}]})),
        Plan::json(json!({"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"partial","annotations":[]}]}]})),
        Plan::json(json!({"status":"incomplete","incomplete_details":{"reason":"content_filter"},"output":[]})),
    ]).await;
    let client = ModelClient::new().unwrap();
    for (provider, expected) in [
        ("openai_compatible", "context_limit"),
        ("anthropic", "context_limit"),
    ] {
        let spec = spec(provider, base.clone());
        let error = client
            .complete(
                &spec.model,
                &ModelClient::request_body(&spec, &spec.messages).unwrap(),
            )
            .await
            .unwrap_err();
        assert_eq!(error.info().code, expected);
        assert!(!error.info().retryable);
        assert!(error.info().message.contains("private"));
    }
    for (provider, expected) in [
        ("openai_compatible", "output_limit"),
        ("anthropic", "context_limit"),
        ("anthropic", "output_limit"),
        ("gemini", "output_limit"),
        ("openai_responses", "output_limit"),
        ("openai_responses", "responses:incomplete"),
    ] {
        let spec = spec(provider, base.clone());
        let reply = client
            .complete(
                &spec.model,
                &ModelClient::request_body(&spec, &spec.messages).unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(reply.finish_reason, expected);
        assert!(!ModelClient::is_final_response(provider, &reply.raw));
    }
    task.await.unwrap();
}
