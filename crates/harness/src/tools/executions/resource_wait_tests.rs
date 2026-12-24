use crate::Harness;
use aros_execution::{ExecutorOptions, LocalExecutor, LocalResourcePool, LocalResourcePoolConfig};
use aros_protocol::*;
use serde_json::{json, Value};
use std::{fs, path::PathBuf, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    task::JoinHandle,
    time::{sleep, timeout, Instant},
};

const RUN: &str = "main";
const BLOCKER: &str = "capacity-owner";
const WAIT: Duration = Duration::from_secs(8);
const MEMORY: u64 = 64 * 1024 * 1024;

struct Fixture {
    executor: Arc<LocalExecutor>,
    pool: Arc<LocalResourcePool>,
    root: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let pool = Arc::new(
            LocalResourcePool::open(
                root.path().join("pool"),
                LocalResourcePoolConfig {
                    max_processes: 4,
                    cpu_millis: Some(1000),
                    memory_bytes: Some(4 * MEMORY),
                    default_memory_bytes: MEMORY,
                    ..Default::default()
                },
            )
            .unwrap(),
        );
        let executor = Arc::new(
            LocalExecutor::open_with_options(
                root.path().join("workspace"),
                root.path().join("execution"),
                ExecutorOptions { max_concurrent: 4, ..Default::default() },
            )
            .unwrap(),
        );
        executor.bind_local_resources(pool.clone(), "owner").unwrap();
        fs::create_dir_all(executor.workspace().root().join("Sessions/main/workspace")).unwrap();
        Self { executor, pool, root }
    }

    fn database(&self) -> PathBuf {
        self.root.path().join("harness.sqlite")
    }

    fn open(&self) -> Harness {
        Harness::open(self.database(), self.executor.clone()).unwrap()
    }

    fn file(&self, name: &str) -> PathBuf {
        self.executor.workspace().root().join("Sessions/main/workspace").join(name)
    }

    fn submit(&self, harness: &Harness, url: &str) {
        self.submit_with_scope(harness, url, None);
    }

    fn submit_with_scope(&self, harness: &Harness, url: &str, write_scope: Option<WorkspaceWriteScope>) {
        harness
            .submit_run(RunSpec {
                run_id: RUN.into(),
                scope: Scope {
                    user_id: "owner".into(),
                    workspace_id: "research".into(),
                    ..Default::default()
                },
                domain: DomainRef {
                    kind: DomainKind::ResearchStep,
                    id: "step".into(),
                    session_id: Some("session".into()),
                    loop_id: Some("agent_loop".into()),
                    ..Default::default()
                },
                model: ModelConfig {
                    base_url: url.into(),
                    model: "local-fixture".into(),
                    request_timeout_ms: Some(3000),
                    ..Default::default()
                },
                messages: vec![Message::text(
                    "goal",
                    MessageRole::User,
                    "Run the command and continue independent work.",
                )],
                workspace_root: self.executor.workspace().root().to_string_lossy().into_owned(),
                working_directory: "Sessions/main/workspace".into(),
                write_scope,
                tools: crate::builtin_tools(),
                ..Default::default()
            })
            .unwrap();
    }

    async fn occupy_cpu(&self) {
        self.executor
            .start(ExecutionRequest {
                execution_id: BLOCKER.into(),
                command: vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    "while [ ! -e release-capacity ]; do sleep .02; done; printf released".into(),
                ],
                resources: Some(ExecutionResources {
                    cpu_millis: Some(1000),
                    memory_bytes: Some(MEMORY),
                    ..Default::default()
                }),
                timeout_ms: Some(60_000),
                ..Default::default()
            })
            .unwrap();
        let receipt = self.wait_status(BLOCKER, ExecutionStatus::Running).await;
        assert!(receipt.pid.is_some());
        assert_eq!(receipt.resources.unwrap().cpu_millis, 1000);
        self.assert_capacity(0);
    }

    fn assert_capacity(&self, queued: u64) {
        let snapshot = self.pool.snapshot().unwrap();
        assert_eq!(snapshot.used.cpu_millis, snapshot.capacity.cpu_millis);
        assert_eq!(snapshot.used.processes, 1);
        assert!(snapshot.used.processes < snapshot.capacity.max_processes);
        assert!(snapshot.used.memory_bytes + MEMORY <= snapshot.capacity.memory_bytes);
        assert_eq!(snapshot.queued, queued);
        assert_eq!(snapshot.uncertain, 0);
    }

    async fn release_cpu(&self) {
        fs::write(self.executor.workspace().root().join("release-capacity"), b"release").unwrap();
        let receipt = self.wait_status(BLOCKER, ExecutionStatus::Completed).await;
        assert_eq!(receipt.exit_code, Some(0));
    }

    async fn wait_status(&self, id: &str, expected: ExecutionStatus) -> ExecutionReceipt {
        let deadline = Instant::now() + WAIT;
        loop {
            let receipt = self.executor.receipt_snapshot(id).unwrap().unwrap();
            if receipt.status == expected {
                return receipt;
            }
            assert!(Instant::now() < deadline, "expected {expected:?}: {receipt:?}");
            sleep(Duration::from_millis(10)).await;
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Ok(page) = self.executor.list(None, 100, None) {
            for receipt in page.receipts.iter().rev() {
                let _ = self.executor.request_cancel(&receipt.execution_id);
            }
            for receipt in &page.receipts {
                let _ = self.executor.wait(&receipt.execution_id, Duration::from_secs(2));
            }
        }
    }
}

struct Model {
    url: String,
    server: Option<JoinHandle<Vec<Value>>>,
}

impl Model {
    async fn new(queued: bool) -> Self {
        Self::with_companion(queued, false).await
    }

    async fn with_companion(queued: bool, companion: bool) -> Self {
        let tool = |id: &str, name: &str, arguments: Value| json!({"id":id,"type":"function","function":{"name":name,"arguments":arguments.to_string()}});
        let tools = |calls: Value| {
            json!({"choices":[{"message":{"role":"assistant","content":null,"tool_calls":calls},"finish_reason":"tool_calls"}],
                "usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}})
        };
        let mut replies = vec![tools(json!([tool(
            "capacity-shell",
            "shell",
            json!({
                "command":["/bin/sh","-c","printf 'once\\n' >> effect; printf 'original-result\\n'"],
                "resources":{"cpu_millis":1000,"memory_bytes":MEMORY},"timeout_ms":60_000
            })
        )]))];
        if companion {
            replies[0]["choices"][0]["message"]["tool_calls"].as_array_mut().unwrap()
                .push(tool("capacity-observer", "job", json!({"action":"resources"})));
        }
        if queued {
            replies.push(tools(json!([tool("queued-status", "job", json!({"action":"status"}))])));
            replies.push(tools(json!([
                tool(
                    "independent-write",
                    "write_file",
                    json!({
                        "path":"independent.txt","content":"independent work","expected_sha256":""
                    })
                ),
                tool(
                    "continue-question",
                    "ask",
                    json!({"question":"Continue after the pending result?"})
                )
            ])));
        }
        replies.push(json!({"choices":[{"message":{"role":"assistant","content":"Result received."},"finish_reason":"stop"}],
            "usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}));
        let turns = replies.len();
        let mut replies = replies.into_iter();
        Self::serve(turns, move |turn, request| {
            let mut reply = replies.next().unwrap();
            if queued && turn == 1 {
                let receipts = model_values(request, "tool");
                let receipts = receipts.into_iter().filter(|value| value.get("execution_id").is_some()).collect::<Vec<_>>();
                assert_eq!(receipts.len(), 1);
                assert_eq!(receipts[0]["status"], "queued");
                let id = receipts[0]["execution_id"].as_str().unwrap();
                reply["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"] =
                    json!(json!({"action":"status","execution_id":id}).to_string());
            }
            reply
        })
        .await
    }

    async fn serve(
        turns: usize,
        mut reply: impl FnMut(usize, &Value) -> Value + Send + 'static,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let mut requests = Vec::new();
            for turn in 0..turns {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut bytes = Vec::new();
                let header = loop {
                    let mut buf = [0; 4096];
                    let read = socket.read(&mut buf).await.unwrap();
                    assert!(read > 0);
                    bytes.extend_from_slice(&buf[..read]);
                    if let Some(index) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
                        break index + 4;
                    }
                };
                let size: usize = String::from_utf8_lossy(&bytes[..header])
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .map(|n| n.trim().parse().unwrap())
                    })
                    .unwrap();
                while bytes.len() < header + size {
                    let mut buf = [0; 4096];
                    let read = socket.read(&mut buf).await.unwrap();
                    assert!(read > 0);
                    bytes.extend_from_slice(&buf[..read]);
                }
                let request = serde_json::from_slice(&bytes[header..header + size]).unwrap();
                let body = reply(turn, &request).to_string();
                requests.push(request);
                socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
            }
            requests
        });
        Self { url, server: Some(server) }
    }

    async fn finish(&mut self) -> Vec<Value> {
        timeout(WAIT, self.server.as_mut().unwrap()).await.unwrap().unwrap()
    }
}

impl Drop for Model {
    fn drop(&mut self) {
        if let Some(server) = &self.server {
            server.abort();
        }
    }
}

fn text_value(content: &[ContentBlock]) -> Value {
    let [ContentBlock::Text { text }] = content else {
        panic!("expected one text receipt: {content:?}")
    };
    serde_json::from_str(text).unwrap()
}

fn shell_call(harness: &Harness) -> ToolCall {
    harness
        .get_run(RUN)
        .unwrap()
        .messages
        .iter()
        .flat_map(|message| &message.tool_calls)
        .find(|call| call.name == "shell")
        .unwrap()
        .clone()
}

fn shell_results(harness: &Harness) -> Vec<ToolResult> {
    let call = shell_call(harness);
    tool_results(harness, &call.tool_call_id)
}

fn tool_results(harness: &Harness, call_id: &str) -> Vec<ToolResult> {
    harness
        .read_events(RUN, 0, 1000)
        .unwrap()
        .into_iter()
        .filter(|event| event.kind == RunEventKind::ToolCompleted)
        .map(|event| serde_json::from_value::<ToolResult>(event.data["result"].clone()).unwrap())
        .filter(|result| result.tool_call_id == call_id)
        .collect()
}

fn assert_queued(fixture: &Fixture, harness: &Harness, call: &ToolCall) -> String {
    let id = format!("exec-{}", call.tool_call_id);
    let receipt = fixture.executor.receipt_snapshot(&id).unwrap().unwrap();
    assert_eq!(receipt.status, ExecutionStatus::Queued);
    assert!(!receipt.status.is_terminal());
    assert!(receipt.pid.is_none());
    assert!(receipt.started_at.is_none());
    assert!(receipt.completed_at.is_none());
    assert_eq!(receipt.run_id.as_deref(), Some(RUN));
    assert_eq!(receipt.tool_call_id.as_deref(), Some(call.tool_call_id.as_str()));
    let results = shell_results(harness);
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].tool_call_id, call.tool_call_id);
    assert_eq!(results[0].execution_id.as_deref(), Some(id.as_str()));
    assert!(!results[0].is_error);
    let value = text_value(&results[0].content);
    assert_eq!(value["execution_id"], id);
    assert_eq!(value["status"], "queued");
    assert_eq!(value["waiting_reason"], "resources");
    assert!(value.get("exit_code").is_none_or(Value::is_null));
    assert_eq!(harness.pending_job_ids(None, 100).unwrap(), [id.clone()]);
    let spec = harness.get_run(RUN).unwrap().spec;
    let jobs = harness
        .jobs_for_run(&spec.scope, "session", Some("agent_loop"), RUN, false, None, 100)
        .unwrap();
    assert_eq!(jobs.items.len(), 1);
    assert_eq!(jobs.items[0].execution_id, id);
    assert_eq!(jobs.items[0].origin_tool_call_id, call.tool_call_id);
    harness.refresh_jobs().unwrap();
    assert!(harness.job_inbox(None, 0, 100).unwrap().items.is_empty());
    fixture.assert_capacity(1);
    assert!(!fixture.file("effect").exists());
    id
}

async fn continue_main(fixture: &Fixture, harness: &Harness) -> String {
    let snapshot = timeout(WAIT, harness.drive(RUN))
        .await
        .expect("Main waited for CPU capacity instead of continuing after a queued shell receipt")
        .unwrap();
    assert_eq!(snapshot.status, RunStatus::Waiting);
    assert_eq!(snapshot.waiting_reason.as_deref(), Some("human"));
    assert_eq!(snapshot.turn_count, 3);
    assert_eq!(fs::read(fixture.file("independent.txt")).unwrap(), b"independent work");
    assert_eq!(
        fixture.executor.receipt_snapshot(BLOCKER).unwrap().unwrap().status,
        ExecutionStatus::Running
    );
    let call = shell_call(harness);
    assert_queued(fixture, harness, &call)
}

async fn start_queued(fixture: &Fixture, harness: &Harness, model: &Model) -> String {
    fixture.occupy_cpu().await;
    fixture.submit(harness, &model.url);
    continue_main(fixture, harness).await
}

fn model_values(request: &Value, role: &str) -> Vec<Value> {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == role)
        .filter_map(|message| message["content"].as_str())
        .filter_map(|content| serde_json::from_str(content).ok())
        .collect()
}

fn provider_call(harness: &Harness, provider_id: &str) -> ToolCall {
    let calls: Vec<_> = harness
        .get_run(RUN)
        .unwrap()
        .messages
        .into_iter()
        .flat_map(|message| message.tool_calls)
        .filter(|call| call.provider_call_id.as_deref() == Some(provider_id))
        .collect();
    assert_eq!(calls.len(), 1, "provider call {provider_id}");
    calls.into_iter().next().unwrap()
}

fn model_tool_value(request: &Value, provider_id: &str) -> Value {
    let messages: Vec<_> = request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "tool" && message["tool_call_id"] == provider_id)
        .collect();
    assert_eq!(messages.len(), 1, "provider result {provider_id}");
    serde_json::from_str(messages[0]["content"].as_str().unwrap()).unwrap()
}

fn assert_dependency(value: &Value, execution_id: &str) {
    assert_eq!(value["error"]["code"], "dependency_not_ready");
    assert!(!value["error"]["message"].as_str().unwrap().is_empty());
    assert_eq!(value["execution_id"], execution_id);
    assert_eq!(value["executed"], false);
    assert!(value.get("text").is_none());
}

fn assert_no_tool_start(harness: &Harness, calls: &[ToolCall]) {
    let events = harness.read_events(RUN, 0, 1000).unwrap();
    for call in calls {
        assert!(
            !events.iter().any(|event| event.kind == RunEventKind::ToolStarted
                && event.data["tool_call"]["tool_call_id"] == call.tool_call_id),
            "{call:?}"
        );
    }
}

async fn deliver_once(
    fixture: &Fixture,
    harness: &Harness,
    model: &mut Model,
    id: &str,
    status: ExecutionStatus,
) {
    let receipt = fixture.wait_status(id, status).await;
    harness.refresh_jobs().unwrap();
    harness.refresh_jobs().unwrap();
    let inbox = harness.job_inbox(Some("session"), 0, 100).unwrap();
    assert_eq!(inbox.items.len(), 1);
    let result = &inbox.items[0];
    assert_eq!(result.receipt, receipt);
    assert_eq!(result.origin_run_id, RUN);
    assert_eq!(result.origin_tool_call_id, shell_call(harness).tool_call_id);
    assert_eq!(result.domain, harness.get_run(RUN).unwrap().spec.domain);
    assert_eq!(result.scope, harness.get_run(RUN).unwrap().spec.scope);
    if status == ExecutionStatus::Completed {
        assert_eq!(receipt.exit_code, Some(0));
        assert_eq!(result.stdout.data, b"original-result\n");
        assert_eq!(fs::read(fixture.file("effect")).unwrap(), b"once\n");
    } else {
        assert!(receipt.pid.is_none());
        assert!(result.stdout.data.is_empty());
        assert!(!fixture.file("effect").exists());
    }
    let pending = harness.pending_tools(RUN).unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].name, "ask");
    harness
        .complete_tool_command(
            RUN,
            ToolResultRequest {
                command_id: "answer-question".into(),
                result: ToolResult {
                    tool_call_id: pending[0].tool_call_id.clone(),
                    content: vec![ContentBlock::Text { text: "Continue.".into() }],
                    ..Default::default()
                },
            },
        )
        .unwrap();
    let done = timeout(WAIT, harness.drive(RUN)).await.unwrap().unwrap();
    assert_eq!(done.status, RunStatus::Completed);
    let delivered = harness.job_result(&result.delivery_id).unwrap();
    assert_eq!(delivered.sequence, result.sequence);
    assert_eq!(delivered.delivered_to_run_id.as_deref(), Some(RUN));
    let delivery =
        JobDeliveryRequest { command_id: "deliver-original".into(), target_run_id: RUN.into() };
    assert_eq!(harness.deliver_job(&result.delivery_id, delivery.clone()).unwrap(), delivered);
    assert_eq!(harness.deliver_job(&result.delivery_id, delivery).unwrap(), delivered);
    assert_eq!(
        harness
            .deliver_job(
                &result.delivery_id,
                JobDeliveryRequest {
                    command_id: "deliver-again".into(),
                    target_run_id: RUN.into()
                }
            )
            .unwrap(),
        delivered
    );
    assert_eq!(
        done.messages
            .iter()
            .filter(|message| Some(message.message_id.as_str()) == delivered.message_id.as_deref())
            .count(),
        1
    );
    assert_eq!(
        harness
            .read_events(RUN, 0, 1000)
            .unwrap()
            .iter()
            .filter(|event| event.kind == RunEventKind::InputReceived
                && event.data["job_delivery_id"] == result.delivery_id)
            .count(),
        1
    );
    assert_eq!(shell_results(harness).len(), 1);
    assert_eq!(harness.drive(RUN).await.unwrap().status, RunStatus::Completed);
    harness.refresh_jobs().unwrap();
    assert!(harness.pending_job_ids(None, 100).unwrap().is_empty());
    assert!(harness.job_inbox(None, 0, 100).unwrap().items.is_empty());
    let executions = fixture.executor.list(Some(RUN), 100, None).unwrap();
    assert_eq!(executions.receipts.len(), 1);
    assert_eq!(executions.receipts[0].execution_id, id);
    assert_eq!(executions.receipts[0].status, status);
    let requests = model.finish().await;
    assert_eq!(requests.len(), 4);
    let queued: Vec<_> = model_values(&requests[1], "tool")
        .into_iter()
        .filter(|value| value["execution_id"] == id)
        .collect();
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0]["status"], "queued");
    let observed: Vec<_> = model_values(&requests[2], "tool")
        .into_iter()
        .filter(|value| value["action"] == "status")
        .collect();
    assert_eq!(observed.len(), 1);
    assert_eq!(observed[0]["execution_id"], id);
    assert_eq!(observed[0]["status"], "queued");
    let final_results: Vec<_> = model_values(&requests[3], "user")
        .into_iter()
        .filter(|value| value["kind"] == "background_execution_result")
        .collect();
    assert_eq!(final_results.len(), 1);
    assert_eq!(final_results[0]["receipt"]["execution_id"], id);
    assert_eq!(final_results[0]["receipt"]["status"], serde_json::to_value(status).unwrap());
    if status == ExecutionStatus::Completed {
        assert_eq!(final_results[0]["stdout"]["text"], "original-result\n");
        assert_eq!(fs::read(fixture.file("effect")).unwrap(), b"once\n");
    } else {
        assert!(!fixture.file("effect").exists());
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resource_waiting_shell_continues_main_and_delivers_the_original_result_once() {
    let fixture = Fixture::new();
    let harness = fixture.open();
    let mut model = Model::new(true).await;
    let id = start_queued(&fixture, &harness, &model).await;
    fixture.release_cpu().await;
    deliver_once(&fixture, &harness, &mut model, &id, ExecutionStatus::Completed).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelling_resource_waiting_shell_never_executes_the_queued_command() {
    let fixture = Fixture::new();
    let harness = fixture.open();
    let mut model = Model::new(true).await;
    let id = start_queued(&fixture, &harness, &model).await;
    let spec = harness.get_run(RUN).unwrap().spec;
    let request = JobControlRequest {
        command_id: "cancel-queued-shell".into(),
        scope: spec.scope,
        session_id: "session".into(),
        loop_id: spec.domain.loop_id,
        origin_run_id: Some(RUN.into()),
        execution_ids: None,
        action: JobControlAction::Cancel,
    };
    harness.control_jobs(request.clone()).unwrap();
    harness.control_jobs(request).unwrap();
    fixture.wait_status(&id, ExecutionStatus::Cancelled).await;
    assert_eq!(
        fixture.executor.receipt_snapshot(BLOCKER).unwrap().unwrap().status,
        ExecutionStatus::Running
    );
    fixture.release_cpu().await;
    deliver_once(&fixture, &harness, &mut model, &id, ExecutionStatus::Cancelled).await;
    assert_eq!(fixture.pool.snapshot().unwrap().queued, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_watch_write_retains_original_execution_and_collects_independent_tools() {
    let fixture = Fixture::new();
    let harness = fixture.open();
    let mut model = Model::with_companion(true, true).await;
    fixture.occupy_cpu().await;
    fixture.submit(&harness, &model.url);
    let writer = rusqlite::Connection::open(fixture.database()).unwrap();
    writer.execute_batch("CREATE TRIGGER reject_job_watch BEFORE INSERT ON job_watches
        BEGIN SELECT RAISE(ABORT, 'job owner persistence unavailable'); END;").unwrap();
    let driven = timeout(WAIT, harness.drive(RUN)).await;
    let results = shell_results(&harness);
    assert!(results.is_empty(), "accepted execution was reported as a failed tool: {results:?}");
    let error = driven.unwrap().unwrap_err();
    assert!(matches!(error, crate::HarnessError::Database(_)), "{error}");
    let call = shell_call(&harness);
    let id = format!("exec-{}", call.tool_call_id);
    let request = fixture.executor.execution_request(&id).unwrap();
    assert_eq!(fixture.executor.receipt_snapshot(&id).unwrap().unwrap().status, ExecutionStatus::Queued);
    assert!(harness.pending_job_ids(None, 100).unwrap().is_empty());
    let observer = provider_call(&harness, "capacity-observer");
    let observed = tool_results(&harness, &observer.tool_call_id);
    assert_eq!(observed.len(), 1);
    assert!(!observed[0].is_error);
    assert_eq!(harness.get_run(RUN).unwrap().waiting_reason.as_deref(), Some("harness_error"));
    writer.execute_batch("DROP TRIGGER reject_job_watch").unwrap();
    drop(writer);
    timeout(WAIT, harness.shutdown()).await.unwrap().unwrap();
    drop(harness);
    let reopened = fixture.open();
    assert_eq!(fixture.executor.execution_request(&id).unwrap(), request);
    reopened.observe_recovered_executions(RUN).unwrap();
    let deadline = Instant::now() + WAIT;
    while shell_results(&reopened).is_empty() {
        assert!(Instant::now() < deadline);
        sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(assert_queued(&fixture, &reopened, &call), id);
    reopened.resume(RUN).unwrap();
    assert_eq!(continue_main(&fixture, &reopened).await, id);
    fixture.release_cpu().await;
    deliver_once(&fixture, &reopened, &mut model, &id, ExecutionStatus::Completed).await;
    assert_eq!(tool_results(&reopened, &observer.tool_call_id).len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reopen_recovers_resource_waiting_shell_after_watch_but_before_tool_result_commit() {
    for watch_present in [true, false] {
        recover_queued_shell(watch_present).await;
    }
}

async fn recover_queued_shell(watch_present: bool) {
    let fixture = Fixture::new();
    let harness = fixture.open();
    let mut model = Model::new(true).await;
    fixture.occupy_cpu().await;
    fixture.submit(&harness, &model.url);
    let writer = rusqlite::Connection::open(fixture.database()).unwrap();
    writer
        .execute_batch(
            "CREATE TRIGGER reject_queued_shell_result BEFORE UPDATE OF status ON tool_calls
        WHEN OLD.status='running' AND NEW.status='completed'
        BEGIN SELECT RAISE(ABORT, 'queued shell result persistence unavailable'); END;",
        )
        .unwrap();
    let error = timeout(WAIT, harness.drive(RUN))
        .await
        .expect("queued shell did not reach the result persistence boundary")
        .unwrap_err();
    assert!(error.to_string().contains("queued shell result persistence unavailable"), "{error}");
    let call = shell_call(&harness);
    let id = format!("exec-{}", call.tool_call_id);
    let request = fixture.executor.execution_request(&id).unwrap();
    let receipt = fixture.executor.receipt_snapshot(&id).unwrap().unwrap();
    assert_eq!(receipt.status, ExecutionStatus::Queued);
    assert_eq!(harness.pending_job_ids(None, 100).unwrap(), [id.clone()]);
    assert!(shell_results(&harness).is_empty());
    let tool_status: String = writer
        .query_row(
            "SELECT status FROM tool_calls WHERE tool_call_id=?1",
            [&call.tool_call_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(tool_status, "running");
    assert!(!fixture.file("independent.txt").exists());
    writer.execute_batch("DROP TRIGGER reject_queued_shell_result").unwrap();
    if !watch_present {
        assert_eq!(writer.execute(
            "DELETE FROM job_watches WHERE execution_id=?1 AND run_id=?2 AND tool_call_id=?3",
            [id.as_str(), RUN, call.tool_call_id.as_str()],
        ).unwrap(), 1);
        assert!(harness.pending_job_ids(None, 100).unwrap().is_empty());
        assert_eq!(fixture.executor.execution_request(&id).unwrap(), request);
        assert_eq!(fixture.executor.receipt_snapshot(&id).unwrap().unwrap(), receipt);
    }
    drop(writer);
    timeout(WAIT, harness.shutdown())
        .await
        .expect("shutdown waited for queued CPU capacity")
        .unwrap();
    drop(harness);
    let reopened = fixture.open();
    assert_eq!(reopened.recovered_execution_run_ids().unwrap(), [RUN]);
    assert_eq!(fixture.executor.execution_request(&id).unwrap(), request);
    assert_eq!(fixture.executor.receipt_snapshot(&id).unwrap().unwrap(), receipt);
    reopened.observe_recovered_executions(RUN).unwrap();
    reopened.observe_recovered_executions(RUN).unwrap();
    let deadline = Instant::now() + WAIT;
    while shell_results(&reopened).is_empty() {
        assert!(
            Instant::now() < deadline,
            "recovery waited for resources instead of publishing the retained queued handle"
        );
        sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(assert_queued(&fixture, &reopened, &call), id);
    assert_eq!(fixture.executor.execution_request(&id).unwrap(), request);
    assert_eq!(reopened.get_run(RUN).unwrap().turn_count, 1);
    assert!(reopened.recovered_execution_run_ids().unwrap().is_empty());
    reopened.resume(RUN).unwrap();
    assert_eq!(continue_main(&fixture, &reopened).await, id);
    fixture.release_cpu().await;
    deliver_once(&fixture, &reopened, &mut model, &id, ExecutionStatus::Completed).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn immediately_admitted_shell_keeps_its_synchronous_terminal_result() {
    let fixture = Fixture::new();
    let harness = fixture.open();
    let mut model = Model::new(false).await;
    fixture.submit(&harness, &model.url);
    let done = timeout(WAIT, harness.drive(RUN)).await.unwrap().unwrap();
    assert_eq!(done.status, RunStatus::Completed);
    let call = shell_call(&harness);
    let id = format!("exec-{}", call.tool_call_id);
    let results = shell_results(&harness);
    assert_eq!(results.len(), 1);
    assert!(!results[0].is_error);
    assert_eq!(results[0].execution_id.as_deref(), Some(id.as_str()));
    let value = text_value(&results[0].content);
    assert_eq!(value["execution_id"], id);
    assert_eq!(value["status"], "completed");
    assert_eq!(value["exit_code"], 0);
    assert_eq!(value["stdout"], "original-result\n");
    assert!(value.get("waiting_reason").is_none_or(Value::is_null));
    let receipt = fixture.executor.receipt_snapshot(&id).unwrap().unwrap();
    assert_eq!(receipt.status, ExecutionStatus::Completed);
    assert_eq!(receipt.exit_code, Some(0));
    assert_eq!(fs::read(fixture.file("effect")).unwrap(), b"once\n");
    assert!(harness.pending_job_ids(None, 100).unwrap().is_empty());
    harness.refresh_jobs().unwrap();
    assert!(harness.job_inbox(None, 0, 100).unwrap().items.is_empty());
    let requests = model.finish().await;
    assert_eq!(requests.len(), 2);
    let values = model_values(&requests[1], "tool");
    assert_eq!(values.len(), 1);
    assert_eq!(values[0], value);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn same_turn_dependencies_stay_unexecuted_across_reopen_until_explicit_resubmission() {
    let fixture = Fixture::new();
    let harness = fixture.open();
    fixture.occupy_cpu().await;
    fs::write(fixture.file("shared.txt"), b"stale-source").unwrap();
    let mut model = Model::serve(4, |turn, request| {
        let tool = |id: &str, name: &str, arguments: Value| {
            json!({"id":id,"type":"function","function":{"name":name,"arguments":arguments.to_string()}})
        };
        let tools = |calls: Value| {
            json!({"choices":[{"message":{"role":"assistant","content":null,"tool_calls":calls},"finish_reason":"tool_calls"}],
                "usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}})
        };
        let read = json!({"path":"shared.txt"});
        let write = json!({"path":"dependent.txt","content":"applied-once","expected_sha256":""});
        match turn {
            0 => tools(json!([
                tool("source-shell", "shell", json!({
                    "command":["/bin/sh","-c","printf 'once\\n' >> effect; printf fresh-source > shared.txt; printf 'original-result\\n'"],
                    "resources":{"cpu_millis":1000,"memory_bytes":MEMORY},"timeout_ms":60_000
                })),
                tool("dependent-read", "read_file", read),
                tool("dependent-write", "write_file", write),
                tool("capacity-view", "job", json!({"action":"resources"}))
            ])),
            1 => {
                let source = model_tool_value(request, "source-shell");
                assert_eq!(source["status"], "queued");
                let id = source["execution_id"].as_str().unwrap();
                assert_dependency(&model_tool_value(request, "dependent-read"), id);
                assert_dependency(&model_tool_value(request, "dependent-write"), id);
                tools(json!([
                    tool("independent-write", "write_file", json!({
                        "path":"independent.txt","content":"independent work","expected_sha256":""
                    })),
                    tool("continue-question", "ask", json!({"question":"Continue after the pending result?"}))
                ]))
            }
            2 => {
                let source = model_tool_value(request, "source-shell");
                let deliveries: Vec<_> = model_values(request, "user").into_iter()
                    .filter(|value| value["kind"] == "background_execution_result").collect();
                assert_eq!(deliveries.len(), 1);
                assert_eq!(deliveries[0]["receipt"]["execution_id"], source["execution_id"]);
                assert_eq!(deliveries[0]["receipt"]["status"], "completed");
                assert_eq!(deliveries[0]["stdout"]["text"], "original-result\n");
                tools(json!([
                    tool("resubmitted-read", "read_file", read),
                    tool("resubmitted-write", "write_file", write)
                ]))
            }
            3 => {
                assert_eq!(model_tool_value(request, "resubmitted-read")["text"], "fresh-source");
                assert!(model_tool_value(request, "resubmitted-write").get("error").is_none());
                json!({"choices":[{"message":{"role":"assistant","content":"Fresh source read and dependent write completed."},"finish_reason":"stop"}],
                    "usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}})
            }
            _ => unreachable!(),
        }
    }).await;
    fixture.submit(&harness, &model.url);
    let writer = rusqlite::Connection::open(fixture.database()).unwrap();
    writer
        .execute_batch(
            "CREATE TRIGGER reject_dependency_result BEFORE UPDATE OF status ON tool_calls
        WHEN NEW.status='completed' AND json_extract(NEW.call,'$.provider_call_id')='dependent-read'
        BEGIN SELECT RAISE(ABORT, 'dependency result persistence unavailable'); END;",
        )
        .unwrap();
    let error = timeout(WAIT, harness.drive(RUN))
        .await
        .expect("same-Turn dependency handling waited for CPU capacity")
        .unwrap_err();
    assert!(error.to_string().contains("dependency result persistence unavailable"), "{error}");
    let source = shell_call(&harness);
    let id = assert_queued(&fixture, &harness, &source);
    let original_request = fixture.executor.execution_request(&id).unwrap();
    let dependencies =
        [provider_call(&harness, "dependent-read"), provider_call(&harness, "dependent-write")];
    let read_state: (String, Option<String>, Option<String>) = writer
        .query_row(
            "SELECT status,result,execution_id FROM tool_calls WHERE tool_call_id=?1",
            [&dependencies[0].tool_call_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(read_state, ("pending".into(), None, None));
    assert_no_tool_start(&harness, &dependencies);
    assert_eq!(fs::read(fixture.file("shared.txt")).unwrap(), b"stale-source");
    assert!(!fixture.file("dependent.txt").exists());
    assert!(!fixture
        .executor
        .file_command_has_result(&format!("tool-{}", dependencies[1].tool_call_id))
        .unwrap());
    let resource_call = provider_call(&harness, "capacity-view");
    let resource_results = tool_results(&harness, &resource_call.tool_call_id);
    assert_eq!(resource_results.len(), 1);
    assert!(!resource_results[0].is_error);
    assert!(resource_results[0].execution_id.is_none());
    writer.execute_batch("DROP TRIGGER reject_dependency_result").unwrap();
    drop(writer);
    timeout(WAIT, harness.shutdown()).await.unwrap().unwrap();
    drop(harness);

    let reopened = fixture.open();
    assert_eq!(fixture.executor.execution_request(&id).unwrap(), original_request);
    reopened.resume(RUN).unwrap();
    let continued = timeout(WAIT, reopened.drive(RUN))
        .await
        .expect("retained same-Turn dependencies blocked independent next-Turn work")
        .unwrap();
    assert_eq!(continued.status, RunStatus::Waiting);
    assert_eq!(continued.waiting_reason.as_deref(), Some("human"));
    assert_eq!(continued.turn_count, 2);
    assert_eq!(assert_queued(&fixture, &reopened, &source), id);
    for call in &dependencies {
        let results = tool_results(&reopened, &call.tool_call_id);
        assert_eq!(results.len(), 1);
        assert!(results[0].is_error);
        assert!(results[0].execution_id.is_none());
        assert_dependency(&text_value(&results[0].content), &id);
    }
    assert_no_tool_start(&reopened, &dependencies);
    assert_eq!(tool_results(&reopened, &resource_call.tool_call_id), resource_results);
    assert_eq!(fs::read(fixture.file("shared.txt")).unwrap(), b"stale-source");
    assert!(!fixture.file("dependent.txt").exists());
    assert!(!fixture
        .executor
        .file_command_pending(&format!("tool-{}", dependencies[1].tool_call_id))
        .unwrap());
    assert!(!fixture
        .executor
        .file_command_has_result(&format!("tool-{}", dependencies[1].tool_call_id))
        .unwrap());
    assert_eq!(fs::read(fixture.file("independent.txt")).unwrap(), b"independent work");
    let executions = fixture.executor.list(Some(RUN), 100, None).unwrap().receipts;
    assert_eq!(executions.len(), 1);
    assert_eq!(executions[0].execution_id, id);

    fixture.release_cpu().await;
    let receipt = fixture.wait_status(&id, ExecutionStatus::Completed).await;
    assert_eq!(fs::read(fixture.file("shared.txt")).unwrap(), b"fresh-source");
    assert!(!fixture.file("dependent.txt").exists());
    reopened.refresh_jobs().unwrap();
    let inbox = reopened.job_inbox(None, 0, 100).unwrap();
    assert_eq!(inbox.items.len(), 1);
    assert_eq!(inbox.items[0].receipt, receipt);
    let pending = reopened.pending_tools(RUN).unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].name, "ask");
    reopened
        .complete_tool_command(
            RUN,
            ToolResultRequest {
                command_id: "resume-dependent-work".into(),
                result: ToolResult {
                    tool_call_id: pending[0].tool_call_id.clone(),
                    content: vec![ContentBlock::Text { text: "Continue.".into() }],
                    ..Default::default()
                },
            },
        )
        .unwrap();
    let done = timeout(WAIT, reopened.drive(RUN)).await.unwrap().unwrap();
    assert_eq!(done.status, RunStatus::Completed);
    assert_eq!(done.turn_count, 4);
    for (index, provider_id) in ["resubmitted-read", "resubmitted-write"].iter().enumerate() {
        let call = provider_call(&reopened, provider_id);
        assert_ne!(call.tool_call_id, dependencies[index].tool_call_id);
        assert_eq!(call.arguments, dependencies[index].arguments);
        let results = tool_results(&reopened, &call.tool_call_id);
        assert_eq!(results.len(), 1);
        assert!(!results[0].is_error);
        assert!(results[0].execution_id.is_none());
    }
    let written = provider_call(&reopened, "resubmitted-write");
    let write_command = format!("tool-{}", written.tool_call_id);
    let write_receipt =
        fixture.executor.file_command_outcome(&write_command).unwrap().unwrap().result.unwrap();
    assert!(!fixture
        .executor
        .file_command_has_result(&format!("tool-{}", dependencies[1].tool_call_id))
        .unwrap());
    assert_eq!(fs::read(fixture.file("dependent.txt")).unwrap(), b"applied-once");
    assert_eq!(fs::read(fixture.file("effect")).unwrap(), b"once\n");
    let delivered = reopened.job_result(&inbox.items[0].delivery_id).unwrap();
    assert_eq!(delivered.origin_tool_call_id, source.tool_call_id);
    assert_eq!(delivered.delivered_to_run_id.as_deref(), Some(RUN));
    assert_eq!(
        done.messages
            .iter()
            .filter(|message| Some(message.message_id.as_str()) == delivered.message_id.as_deref())
            .count(),
        1
    );
    assert!(reopened.job_inbox(None, 0, 100).unwrap().items.is_empty());
    assert!(reopened.pending_job_ids(None, 100).unwrap().is_empty());
    assert_eq!(reopened.drive(RUN).await.unwrap().status, RunStatus::Completed);
    assert_eq!(
        fixture.executor.file_command_outcome(&write_command).unwrap().unwrap().result.unwrap(),
        write_receipt
    );
    let executions = fixture.executor.list(Some(RUN), 100, None).unwrap().receipts;
    assert_eq!(executions, [receipt]);
    assert_eq!(shell_results(&reopened).len(), 1);
    assert_eq!(model.finish().await.len(), 4);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_scoped_shell_leaves_unrelated_input_readable_in_the_same_turn() {
    let fixture = Fixture::new();
    if !fixture.executor.backend_capabilities().unwrap()[0].write_scope {
        return;
    }
    let harness = fixture.open();
    fs::create_dir(fixture.file("inputs")).unwrap();
    fs::write(fixture.file("inputs/table.txt"), b"original table").unwrap();
    fs::create_dir(fixture.file("out")).unwrap();
    fs::write(fixture.file("out/summary"), b"stale").unwrap();
    fixture.occupy_cpu().await;
    let mut model = Model::serve(2, |turn, _| {
        let tool = |id: &str, name: &str, args: Value| json!({
            "id":id, "type":"function", "function":{"name":name,"arguments":args.to_string()}
        });
        let calls = if turn == 0 {
            vec![
                tool("analyze", "shell", json!({
                    "command":["/bin/sh","-c","cat inputs/table.txt > out/summary"],
                    "resources":{"cpu_millis":1000,"memory_bytes":MEMORY},"timeout_ms":60_000
                })),
                tool("table", "read_file", json!({"path":"inputs/table.txt"})),
                tool("inputs", "list_files", json!({"path":"inputs"})),
                tool("summary", "read_file", json!({"path":"out/summary"})),
                tool("parent", "list_files", json!({"path":"."})),
            ]
        } else {
            vec![tool("question", "ask", json!({"question":"Continue?"}))]
        };
        json!({"choices":[{"message":{"role":"assistant","content":null,"tool_calls":calls},
            "finish_reason":"tool_calls"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}})
    }).await;
    fixture.submit_with_scope(&harness, &model.url, Some(WorkspaceWriteScope {
        roots: vec!["Sessions/main/workspace/out".into()],
    }));
    let snapshot = timeout(WAIT, harness.drive(RUN)).await.unwrap().unwrap();
    assert_eq!(snapshot.waiting_reason.as_deref(), Some("human"));
    let id = assert_queued(&fixture, &harness, &shell_call(&harness));
    let requests = model.finish().await;
    let next = &requests[1];
    assert_dependency(&model_tool_value(next, "summary"), &id);
    assert_dependency(&model_tool_value(next, "parent"), &id);
    assert_eq!(model_tool_value(next, "table")["text"], "original table");
    assert!(model_tool_value(next, "inputs").to_string().contains("table.txt"));
    assert_eq!(fs::read(fixture.file("out/summary")).unwrap(), b"stale");
    fixture.release_cpu().await;
    fixture.wait_status(&id, ExecutionStatus::Completed).await;
    assert_eq!(fs::read(fixture.file("out/summary")).unwrap(), b"original table");
}
