use super::super::{cohere, reported_usage};
use super::*;

fn start() -> Value {
    json!({"type":"message-start","id":"native-response","delta":{"message":{"role":"assistant","content":[],"tool_plan":"","tool_calls":[],"citations":[]}}})
}
fn end(reason: &str) -> Value {
    json!({"type":"message-end","delta":{"finish_reason":reason,"usage":{"tokens":{"input_tokens":913.0,"output_tokens":83.0},"billed_units":{"input_tokens":7.0,"output_tokens":2.0}}}})
}

#[tokio::test]
async fn native_cohere_stream_tools_and_citations_share_harness_state() {
    use crate::{builtin_tools, Harness};
    use aros_execution::LocalExecutor;
    use aros_protocol::{DomainRef, RunStatus, Scope};
    let args = json!({"path":"研究.txt","content":"Cohere tool execution"}).to_string();
    let first=Plan::sse(vec![
        start(),
        json!({"type":"tool-plan-delta","delta":{"message":{"tool_plan":"Write the requested file."}}}),
        json!({"type":"tool-call-start","index":0,"delta":{"message":{"tool_calls":{"id":"cohere-call","type":"function","function":{"name":"write_file","arguments":""}}}}}),
        json!({"type":"tool-call-delta","index":0,"delta":{"message":{"tool_calls":{"function":{"arguments":args}}}}}),
        json!({"type":"tool-call-end","index":0}),end("TOOL_CALL")
    ].into_iter().map(chat).collect());
    let citation = json!({"start":0,"end":4,"text":"Done","sources":[{"type":"tool","id":"cohere-call:0"}],"type":"TEXT_CONTENT"});
    let last=Plan::sse(vec![start(),
        json!({"type":"content-start","index":0,"delta":{"message":{"content":{"type":"text","text":""}}}}),
        json!({"type":"content-delta","index":0,"delta":{"message":{"content":{"text":"Done"}}}}),
        json!({"type":"content-end","index":0}),
        json!({"type":"citation-start","index":0,"delta":{"message":{"citations":citation}}}),
        json!({"type":"citation-end","index":0}),end("COMPLETE")
    ].into_iter().map(chat).collect());
    let (base, requests, task) = server(vec![first, last]).await;
    let tmp = tempfile::tempdir().unwrap();
    let executor = Arc::new(
        LocalExecutor::open(tmp.path().join("workspace"), tmp.path().join("execution")).unwrap(),
    );
    let harness = Harness::open(tmp.path().join("harness.sqlite"), executor.clone()).unwrap();
    let mut spec = spec("cohere", base);
    spec.run_id = "cohere-native".into();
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
    spec.model.pricing=Some(aros_protocol::ModelPricing{currency:"USD".into(),version:"fixture".into(),source:"test rate".into(),input_per_million:2.0,output_per_million:8.0,..Default::default()});
    harness.submit_run(spec).unwrap();
    let done = tokio::time::timeout(Duration::from_secs(10), harness.drive("cohere-native"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        done.status,
        RunStatus::Completed,
        "{:?}",
        done.waiting_reason
    );
    assert_eq!(done.turn_count, 2);
    let cost=harness.run_usage_summary("cohere-native").unwrap().costs;
    assert!((cost.currencies[0].estimate.unwrap()-0.00006).abs()<1e-12);
    assert_eq!(harness.attempt_costs("cohere-native",0,100).unwrap().len(),2);
    assert_eq!(
        std::fs::read_to_string(executor.workspace().root().join("研究.txt")).unwrap(),
        "Cohere tool execution"
    );
    task.await.unwrap();
    let requests = requests.lock().unwrap();
    assert!(requests[0].head.starts_with("POST /v2/chat "));
    assert!(requests[0].body.get("stream_options").is_none());
    assert_eq!(
        requests[1].body["messages"][2]["tool_plan"],
        "Write the requested file."
    );
    assert_eq!(
        requests[1].body["messages"][3]["tool_call_id"],
        "cohere-call"
    );
    let events = harness.read_events("cohere-native", 0, 1000).unwrap();
    let deltas: Vec<_> = events
        .iter()
        .filter(|e| e.kind == aros_protocol::RunEventKind::ModelDelta)
        .map(|e| e.data.clone())
        .collect();
    assert!(deltas.iter().any(|e| e["text_delta"] == "Done"));
    let usage = reported_usage::reported_usage("cohere", &deltas).unwrap();
    assert_eq!(usage.total_tokens, Some(996));
    let response=cohere::parse_response(json!({"message":{"role":"assistant","content":[{"type":"text","text":"Done"}],"citations":[citation]},"finish_reason":"COMPLETE"})).unwrap();
    assert_eq!(
        response.message.provider_extensions["citations"][0],
        citation
    );
}

#[tokio::test]
async fn cohere_terminal_usage_survives_bad_message_but_not_incomplete_stream() {
    for complete in [false, true] {
        let mut frames = vec![start()];
        if complete {
            frames.push(json!({"type":"tool-call-start","index":0,"delta":{"message":{"tool_calls":{"id":"bad","type":"function","function":{"name":"write_file"}}}}}));
            frames.push(end("TOOL_CALL"));
        }
        let (base, _, task) = server(vec![Plan::sse(frames.into_iter().map(chat).collect())]).await;
        let spec = spec("cohere", base);
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = events.clone();
        let reply = ModelClient::new()
            .unwrap()
            .complete_stream(
                &spec.model,
                &ModelClient::request_body(&spec, &spec.messages).unwrap(),
                Arc::new(move |v| sink.lock().unwrap().push(v)),
            )
            .await;
        assert!(reply.is_err());
        task.await.unwrap();
        let observed = events.lock().unwrap();
        let usage = reported_usage::reported_usage("cohere", observed.iter());
        assert_eq!(
            usage.map(|v| v.total_tokens),
            if complete { Some(Some(996)) } else { None }
        );
    }
}

#[test]
fn cohere_keeps_native_documents_and_unknown_usage() {
    let mut spec = spec("cohere", "https://api.cohere.com".into());
    let reply=cohere::parse_response(json!({"message":{"role":"assistant","content":[],"tool_plan":"Read evidence","tool_calls":[{"id":"source","type":"function","function":{"name":"read_file","arguments":"{}"}}]},"finish_reason":"TOOL_CALL","usage":{"billed_units":{"input_tokens":11}}})).unwrap();
    assert_eq!(reply.usage.total_tokens, None);
    let mut result = result(&reply.message.tool_calls[0].tool_call_id, "");
    result.content=vec![serde_json::from_value(json!({"type":"native","provider":"cohere","data":{"type":"document","document":{"id":"source-v1","data":"{\"text\":\"evidence\"}"}}})).unwrap()];
    spec.messages.extend([reply.message, result]);
    let body = ModelClient::request_body(&spec, &spec.messages).unwrap();
    assert_eq!(
        body["messages"][3]["content"][0]["document"]["id"],
        "source-v1"
    );
    assert_eq!(body["messages"][3]["tool_call_id"], "source");
    assert_eq!(
        cohere::usage(&json!({"usage":{"tokens":{"input_tokens":10.5,"output_tokens":2}}}))
            .total_tokens,
        None
    );
}
