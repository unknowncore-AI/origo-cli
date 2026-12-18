//! Loopback HTTP timing checks use the production transport with a short idle clock.
use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

const IDLE: Duration = Duration::from_millis(400);
const GAP: Duration = Duration::from_millis(100);

fn progressing(provider: &str) -> Plan {
    let mut plan = match provider {
        "openai_compatible" => {
            let mut frames = vec![
                chat(
                    json!({"choices":[{"index":0,"delta":{"content":"part"},"finish_reason":null}]})
                );
                8
            ];
            frames.push(chat(json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":8,"total_tokens":9}})));
            frames.push("data: [DONE]\n\n".into());
            Plan::sse(frames)
        }
        "ollama" => {
            let mut frames =
                vec![json!({"message":{"role":"assistant","content":"part"},"done":false}); 8];
            frames.push(json!({"message":{"role":"assistant","content":""},"done":true,"done_reason":"stop","prompt_eval_count":1,"eval_count":8}));
            Plan::ndjson(frames)
        }
        "bedrock_converse" => {
            let frame = bedrock_tests::frame;
            let mut frames = vec![frame("messageStart", json!({"role":"assistant"}))];
            frames.extend((0..8).map(|_| {
                frame(
                    "contentBlockDelta",
                    json!({"contentBlockIndex":0,"delta":{"text":"part"}}),
                )
            }));
            frames.extend([
                frame("contentBlockStop", json!({"contentBlockIndex":0})),
                frame("messageStop", json!({"stopReason":"end_turn"})),
                frame(
                    "metadata",
                    json!({"usage":{"inputTokens":1,"outputTokens":8,"totalTokens":9}}),
                ),
            ]);
            let mut plan = Plan::sse(vec![]);
            plan.content_type = "application/vnd.amazon.eventstream";
            plan.frames = frames;
            plan
        }
        "json" => {
            let raw = json!({"choices":[{"message":{"role":"assistant","content":"complete"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}});
            let mut plan = Plan::json(raw.clone());
            plan.frames = raw
                .to_string()
                .as_bytes()
                .chunks(20)
                .map(<[u8]>::to_vec)
                .collect();
            plan
        }
        _ => unreachable!(),
    };
    plan.frame_delay = GAP;
    plan
}

async fn request(
    client: &ModelClient,
    kind: &str,
    spec: &RunSpec,
) -> crate::Result<super::super::ModelReply> {
    let body = ModelClient::request_body(spec, &spec.messages).unwrap();
    if kind == "json" {
        client.complete_observed(&spec.model, &body, noop()).await
    } else {
        client.complete_stream(&spec.model, &body, noop()).await
    }
}

#[tokio::test]
async fn progressing_native_bodies_outlive_multiple_idle_periods() {
    for kind in ["openai_compatible", "ollama", "bedrock_converse", "json"] {
        let (base, requests, task) = server(vec![progressing(kind)]).await;
        let spec = spec(
            if kind == "json" {
                "openai_compatible"
            } else {
                kind
            },
            base,
        );
        let client = ModelClient::with_read_timeout(IDLE).unwrap();
        let started = Instant::now();
        let reply = tokio::time::timeout(Duration::from_secs(4), request(&client, kind, &spec))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reply.finish_reason, "stop", "{kind}");
        assert!(
            started.elapsed() > IDLE,
            "{kind} did not span an idle period"
        );
        assert!(reply.usage.total_tokens.unwrap() > 0);
        task.await.unwrap();
        assert_eq!(requests.lock().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn stalled_native_bodies_timeout_and_close_their_connections() {
    for kind in ["openai_compatible", "ollama", "bedrock_converse", "json"] {
        let mut plan = progressing(kind);
        plan.frames.truncate(1);
        plan.expect_disconnect = true;
        let (base, _, task) = server(vec![plan]).await;
        let spec = spec(
            if kind == "json" {
                "openai_compatible"
            } else {
                kind
            },
            base,
        );
        let client = ModelClient::with_read_timeout(IDLE).unwrap();
        let error = tokio::time::timeout(Duration::from_secs(2), request(&client, kind, &spec))
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(error.info().code, "timeout", "{kind}: {error}");
        assert!(error.info().retryable);
        task.await.unwrap(); // The peer actually observes HTTP connection closure.
    }
}

#[tokio::test]
async fn explicit_total_deadline_still_stops_a_progressing_stream() {
    let (base, requests, task) = server(vec![progressing("openai_compatible")]).await;
    let mut spec = spec("openai_compatible", base);
    spec.model.request_timeout_ms = Some(250);
    let seen = Arc::new(AtomicUsize::new(0));
    let count = seen.clone();
    let client = ModelClient::with_read_timeout(IDLE).unwrap();
    let error = tokio::time::timeout(
        Duration::from_secs(2),
        client.complete_stream(
            &spec.model,
            &ModelClient::request_body(&spec, &spec.messages).unwrap(),
            Arc::new(move |_| {
                count.fetch_add(1, Ordering::SeqCst);
            }),
        ),
    )
    .await
    .unwrap()
    .unwrap_err();
    task.abort();
    assert_eq!(error.info().code, "timeout");
    assert!(
        seen.load(Ordering::SeqCst) >= 2,
        "response must progress before its total deadline"
    );
    assert_eq!(requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn cancelling_a_stream_drops_the_socket_before_the_idle_deadline() {
    let mut plan = progressing("openai_compatible");
    plan.frames.truncate(1);
    plan.expect_disconnect = true;
    let (base, _, peer) = server(vec![plan]).await;
    let spec = spec("openai_compatible", base);
    let first = Arc::new(Notify::new());
    let notify = first.clone();
    let attempt = tokio::spawn(async move {
        ModelClient::with_read_timeout(IDLE)
            .unwrap()
            .complete_stream(
                &spec.model,
                &ModelClient::request_body(&spec, &spec.messages).unwrap(),
                Arc::new(move |_| notify.notify_one()),
            )
            .await
    });
    tokio::time::timeout(Duration::from_secs(2), first.notified())
        .await
        .unwrap();
    attempt.abort();
    assert!(attempt.await.unwrap_err().is_cancelled());
    tokio::time::timeout(IDLE / 2, peer).await.unwrap().unwrap();
}

#[tokio::test]
async fn explicit_deadline_allows_quiet_response_within_its_configured_limit() {
    let raw = json!({"choices":[{"message":{"role":"assistant","content":"complete"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}});
    let text = raw.to_string();
    let mut plan = Plan::json(raw);
    plan.frames = vec![text.as_bytes()[..1].to_vec(), text.as_bytes()[1..].to_vec()];
    plan.frame_delay = IDLE + Duration::from_millis(200);
    let (base, requests, task) = server(vec![plan]).await;
    let mut spec = spec("openai_compatible", base);
    spec.model.request_timeout_ms = Some(2_000);
    let started = Instant::now();
    let reply = ModelClient::with_read_timeout(IDLE)
        .unwrap()
        .complete_observed(
            &spec.model,
            &ModelClient::request_body(&spec, &spec.messages).unwrap(),
            noop(),
        )
        .await
        .unwrap();
    assert!(started.elapsed() > IDLE);
    assert_eq!(reply.finish_reason, "stop");
    task.await.unwrap();
    assert_eq!(requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn catalog_deadline_covers_all_pages_despite_progress() {
    let mut plans = Vec::new();
    for raw in [
        json!({"data":[{"id":"first"}],"next":"/models?page=2"}),
        json!({"data":[{"id":"second"}]}),
    ] {
        let text = raw.to_string();
        let mut plan = Plan::json(raw);
        plan.frames = text
            .as_bytes()
            .chunks(text.len().div_ceil(2))
            .map(<[u8]>::to_vec)
            .collect();
        plan.frame_delay = Duration::from_millis(180);
        plans.push(plan);
    }
    let (base, requests, task) = server(plans).await;
    let mut spec = spec("openai_compatible", base);
    spec.model.request_timeout_ms = Some(300);
    let error = ModelClient::with_read_timeout(IDLE)
        .unwrap()
        .discover_catalog(&spec.model, None)
        .await
        .unwrap_err();
    task.abort();
    assert_eq!(error.info().code, "timeout");
    assert_eq!(
        requests.lock().unwrap().len(),
        2,
        "each page is shorter than the total discovery deadline"
    );
}
