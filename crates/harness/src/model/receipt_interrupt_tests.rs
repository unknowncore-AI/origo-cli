use super::*;
use crate::Harness;
use aros_execution::LocalExecutor;
use aros_protocol::{ControlRequest, RunEvent, RunEventKind, RunSnapshot, RunStatus, Scope};
use std::{
    future::{poll_fn, Future},
    pin::Pin,
    task::Poll,
};
use tokio::runtime::{Builder, Runtime};

const RUN: &str = "terminal-receipt";
const ACCEPTED: &str = "The original complete answer";
const TOOL_PATH: &str = "must-not-be-written.txt";
const TOOL_CALL: &str = "accepted-write";

#[derive(Clone, Copy, PartialEq)]
enum Control {
    Pause,
    Interrupt,
    Cancel,
    CancelDuringShutdown,
}

fn response(id: &str, text: &str) -> Value {
    json!({"id":id,"status":"completed","output":[{
        "type":"message","role":"assistant","status":"completed",
        "content":[{"type":"output_text","text":text,"annotations":[]}]
    }],"usage":{"input_tokens":2,"output_tokens":1,"total_tokens":3}})
}

fn delta(harness: &Harness, kind: &str) -> Option<RunEvent> {
    harness
        .read_events(RUN, 0, 100)
        .unwrap()
        .into_iter()
        .find(|event| event.kind == RunEventKind::ModelDelta && event.data["data"]["type"] == kind)
}

async fn wait_delta(harness: &Harness, kind: &str) -> RunEvent {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(event) = delta(harness, kind) {
                return event;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("provider event was not persisted")
}

async fn poll_on<F: Future>(runtime: &Runtime, mut future: Pin<&mut F>) -> Poll<F::Output> {
    poll_fn(|cx| {
        let _entered = runtime.enter();
        Poll::Ready(future.as_mut().poll(cx))
    })
    .await
}

fn has_answer(snapshot: &RunSnapshot) -> bool {
    snapshot.messages.iter().any(|message| {
        message.role == MessageRole::Assistant
            && message
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::Text { text } if text == ACCEPTED))
    })
}

async fn run_case(parser: &Runtime, control: Control, terminal: bool) -> Value {
    let cancelling = matches!(control, Control::Cancel | Control::CancelDuringShutdown);
    let mut original = response("accepted-response", ACCEPTED);
    if cancelling {
        original["output"].as_array_mut().unwrap().push(json!({
            "type":"function_call","call_id":TOOL_CALL,"name":"files",
            "arguments":json!({"action":"write","path":TOOL_PATH,"content":"must not execute"}).to_string()
        }));
    }
    let send_terminal = Arc::new(Notify::new());
    let mut plan = Plan::sse(vec![
        event(
            "response.created",
            json!({"type":"response.created","response":{
                "id":"accepted-response","status":"in_progress","output":[]
            }}),
        ) + &event(
            "response.output_text.delta",
            json!({
                "type":"response.output_text.delta","delta":"partial answer"
            }),
        ),
        event(
            "response.completed",
            json!({"type":"response.completed","response":original}),
        ),
    ]);
    plan.first_delta = Some(send_terminal.clone());
    if !terminal {
        plan.frames.truncate(1);
        plan.expect_disconnect = true;
    }
    let (base, requests, server) = server(vec![
        plan,
        Plan::json(if terminal {
            response("reissued-response", "A second physical request was made")
        } else {
            original.clone()
        }),
    ])
    .await;
    let temp = tempfile::tempdir().unwrap();
    let executor = Arc::new(
        LocalExecutor::open(temp.path().join("workspace"), temp.path().join("execution")).unwrap(),
    );
    let harness = Harness::open(temp.path().join("harness.sqlite"), executor.clone()).unwrap();
    let mut request = spec("openai_responses", base);
    request.run_id = RUN.into();
    request.scope = Scope {
        user_id: "fixture".into(),
        workspace_id: "fixture".into(),
        ..Default::default()
    };
    request.workspace_root = executor.workspace().root().to_string_lossy().into();
    request.tools.clear();
    if cancelling {
        request.tools = crate::builtin_tools();
    }
    harness.submit_run(request).unwrap();
    let owner = harness.clone();
    let mut drive = Box::pin(async move { owner.drive(RUN).await });
    let started = tokio::select! {
        result = &mut drive => panic!("driver ended before its first event: {result:?}"),
        event = wait_delta(&harness, "response.output_text.delta") => event,
    };
    let attempt = started.data["attempt_id"].as_str().unwrap().to_owned();
    let pending = harness.read_model_attempt(RUN, &attempt).unwrap();
    assert_eq!(pending.status, "requesting");

    let (release, released) = std::sync::mpsc::channel();
    let (entered, blocked) = tokio::sync::oneshot::channel();
    let blocker = parser.spawn_blocking(move || {
        entered.send(()).unwrap();
        let _ = released.recv();
    });
    blocked.await.unwrap();
    if terminal {
        send_terminal.notify_one();
        let received = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                assert!(poll_on(parser, drive.as_mut()).await.is_pending());
                if let Some(event) = delta(&harness, "response.completed") {
                    break event;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("terminal response was not accepted before control");
        assert_eq!(received.data["data"]["response"], original);
    } else {
        assert!(delta(&harness, "response.completed").is_none());
    }
    assert_eq!(requests.lock().unwrap().len(), 1);

    let controlled = match control {
        Control::Interrupt => harness
            .interrupt_model_attempt(
                RUN,
                &attempt,
                ControlRequest {
                    command_id: "interrupt-received-response".into(),
                    ..Default::default()
                },
            )
            .unwrap(),
        Control::Pause => harness.pause(RUN).unwrap(),
        Control::Cancel | Control::CancelDuringShutdown => harness.cancel(RUN).unwrap(),
    };
    assert_eq!(
        controlled.status,
        if cancelling {
            RunStatus::Cancelling
        } else {
            RunStatus::Paused
        }
    );
    if control == Control::CancelDuringShutdown {
        assert!(terminal);
        let mut queued = Box::pin(harness.drive(RUN));
        assert!(poll_on(parser, queued.as_mut()).await.is_pending());
        harness.begin_shutdown().unwrap();
        let waiting = tokio::time::timeout(Duration::from_secs(5), queued)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(waiting.status, RunStatus::Cancelling);
        let late = tokio::time::timeout(Duration::from_secs(5), harness.drive(RUN))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(late.status, RunStatus::Cancelling);
        assert!(harness.inner.driving.lock().unwrap().contains(RUN));
        assert_eq!(harness.read_model_attempt(RUN, &attempt).unwrap().status, "requesting");
        assert!(!harness.read_events(RUN, 0, 100).unwrap().iter().any(|event| {
            event.kind == RunEventKind::StatusChanged && event.data["status"] == "cancelled"
        }));
    }
    if !terminal {
        send_terminal.notify_one();
    }
    assert!(poll_on(parser, drive.as_mut()).await.is_pending());
    release.send(()).unwrap();
    blocker.await.unwrap();
    let stopped = tokio::time::timeout(Duration::from_secs(5), drive)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        stopped.status,
        if cancelling {
            RunStatus::Cancelled
        } else {
            RunStatus::Paused
        }
    );
    let settled = harness.read_model_attempt(RUN, &attempt).unwrap();
    assert_eq!(settled.request, pending.request);
    let usage_before_resume = harness.run_usage_summary(RUN).unwrap().known_total_tokens;
    let completed = if cancelling {
        stopped.clone()
    } else {
        harness.resume(RUN).unwrap();
        let completed = tokio::time::timeout(Duration::from_secs(5), harness.drive(RUN))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(completed.status, RunStatus::Completed);
        completed
    };
    assert_eq!(completed.turn_count, 1);
    let (physical_requests, original_requests_only) = {
        let requests = requests.lock().unwrap();
        (
            requests.len(),
            requests
                .iter()
                .all(|request| request.body == pending.request),
        )
    };
    let events = harness.read_events(RUN, 0, 100).unwrap();
    let dispatched_tool = events
        .iter()
        .any(|event| {
            matches!(
                event.kind,
                RunEventKind::ToolStarted | RunEventKind::ToolCompleted
            )
        });
    let report = json!({
        "control": match control { Control::Pause => "pause", Control::Interrupt => "interrupt_attempt", Control::Cancel => "cancel", Control::CancelDuringShutdown => "cancel_during_shutdown" },
        "terminal_durable_before_control": terminal,
        "attempt_before_resume": settled.status,
        "response_before_resume": !settled.response.is_null(),
        "original_response_retained": settled.response == original,
        "original_answer_before_resume": has_answer(&stopped),
        "usage_before_resume": usage_before_resume,
        "physical_requests": physical_requests,
        "original_requests_only": original_requests_only,
        "original_answer_after_resume": has_answer(&completed),
        "usage_after_resume": harness.run_usage_summary(RUN).unwrap().known_total_tokens,
        "turn_count": completed.turn_count,
        "tool_call_retained": stopped.messages.iter().flat_map(|message| &message.tool_calls).any(|call| call.provider_call_id.as_deref() == Some(TOOL_CALL)),
        "tool_dispatched": dispatched_tool,
        "tool_file_exists": executor.workspace().root().join(TOOL_PATH).exists(),
        "cancelled_events": events.iter().filter(|event| event.kind == RunEventKind::StatusChanged && event.data["status"] == "cancelled").count(),
    });
    server.abort();
    if let Err(error) = server.await {
        assert!(error.is_cancelled(), "provider failed: {error}");
    }
    harness.shutdown().await.unwrap();
    report
}

fn run_cases(cases: &[(Control, bool)]) -> Vec<Value> {
    let io = Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let parser = Builder::new_current_thread()
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let reports = io.block_on(async {
        let mut reports = Vec::new();
        for &(control, terminal) in cases {
            reports.push(run_case(&parser, control, terminal).await);
        }
        reports
    });
    for report in &reports {
        eprintln!("{report}");
    }
    reports
}

#[test]
fn interrupt_after_terminal_receipt_does_not_reissue_the_model_request() {
    let reports = run_cases(&[(Control::Pause, true), (Control::Interrupt, true)]);
    for report in reports {
        assert_eq!(
            report["physical_requests"], 1,
            "accepted terminal reply must survive control: {report}"
        );
        assert_eq!(report["attempt_before_resume"], "completed", "{report}");
        assert_eq!(report["response_before_resume"], true, "{report}");
        assert_eq!(report["original_response_retained"], true, "{report}");
        assert_eq!(report["original_answer_after_resume"], true, "{report}");
        assert_eq!(report["usage_before_resume"], 3, "{report}");
        assert_eq!(report["usage_after_resume"], 3, "{report}");
    }
}

fn assert_cancelled_response(control: Control) {
    let report = run_cases(&[(control, true)]).remove(0);
    assert_eq!(report["physical_requests"], 1, "{report}");
    assert_eq!(report["attempt_before_resume"], "completed", "{report}");
    assert_eq!(report["original_response_retained"], true, "{report}");
    assert_eq!(report["original_answer_before_resume"], true, "{report}");
    assert_eq!(report["usage_before_resume"], 3, "{report}");
    assert_eq!(report["usage_after_resume"], 3, "{report}");
    assert_eq!(report["tool_call_retained"], true, "{report}");
    assert_eq!(report["tool_dispatched"], false, "{report}");
    assert_eq!(report["tool_file_exists"], false, "{report}");
    assert_eq!(report["cancelled_events"], 1, "{report}");
}

#[test]
fn cancellation_after_terminal_receipt_retains_response_without_dispatching_tools() {
    assert_cancelled_response(Control::Cancel);
}

#[test]
fn shutdown_waiters_cannot_cancel_the_received_response_owner() {
    assert_cancelled_response(Control::CancelDuringShutdown);
}

#[test]
fn interrupt_before_terminal_receipt_cancels_transport_and_retries_same_turn() {
    let report = run_cases(&[(Control::Interrupt, false)]).remove(0);
    assert_eq!(report["attempt_before_resume"], "interrupted", "{report}");
    assert_eq!(report["response_before_resume"], false, "{report}");
    assert_eq!(report["original_answer_before_resume"], false, "{report}");
    assert_eq!(report["usage_before_resume"], 0, "{report}");
    assert_eq!(report["physical_requests"], 2, "{report}");
    assert_eq!(report["original_requests_only"], true, "{report}");
    assert_eq!(report["original_answer_after_resume"], true, "{report}");
    assert_eq!(report["usage_after_resume"], 3, "{report}");
}
