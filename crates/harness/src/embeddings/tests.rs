use super::*;
use aros_execution::LocalExecutor;
use aros_protocol::*;
use aros_storage::Sql;
use std::time::Duration;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::Semaphore,
};
#[cfg(unix)]
#[path = "../../../storage/tests/support/postgres.rs"]
mod postgres;

struct Provider {
    url: String,
    seen: Arc<Semaphore>,
    sent: Arc<Semaphore>,
    release: Arc<Semaphore>,
    requests: Arc<Mutex<Vec<Value>>>,
    worker: tokio::task::JoinHandle<()>,
}
impl Drop for Provider {
    fn drop(&mut self) {
        self.worker.abort();
    }
}
async fn provider() -> Provider {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let seen = Arc::new(Semaphore::new(0));
    let sent = Arc::new(Semaphore::new(0));
    let release = Arc::new(Semaphore::new(0));
    let requests = Arc::new(Mutex::new(Vec::new()));
    let (recorded, arrived, gate) = (requests.clone(), seen.clone(), release.clone());
    let completed = sent.clone();
    let worker = tokio::spawn(async move {
        for (ordinal, tokens) in [Some(7), None, Some(3), Some(4), Some(2), Some(5), Some(11)]
            .into_iter()
            .enumerate()
        {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            let boundary = loop {
                let mut chunk = [0; 4096];
                let count = socket.read(&mut chunk).await.unwrap();
                assert!(count > 0);
                bytes.extend_from_slice(&chunk[..count]);
                if let Some(at) = bytes.windows(4).position(|v| v == b"\r\n\r\n") {
                    break at + 4;
                }
            };
            let headers = String::from_utf8_lossy(&bytes[..boundary]).to_lowercase();
            assert!(headers.starts_with("post /v1/embeddings http/1.1"));
            assert!(headers.contains("authorization: bearer fixture-secret"));
            let size: usize = headers
                .lines()
                .find_map(|line| {
                    line.strip_prefix("content-length:")
                        .map(|v| v.trim().parse().unwrap())
                })
                .unwrap();
            while bytes.len() < boundary + size {
                let mut chunk = [0; 4096];
                let count = socket.read(&mut chunk).await.unwrap();
                assert!(count > 0);
                bytes.extend_from_slice(&chunk[..count]);
            }
            recorded
                .lock()
                .unwrap()
                .push(serde_json::from_slice(&bytes[boundary..boundary + size]).unwrap());
            arrived.add_permits(1);
            if ordinal == 0 {
                gate.acquire().await.unwrap().forget();
            }
            let mut body = json!({"data":[{"index":0,"embedding":[1.0,0.0]}]});
            if let Some(tokens) = tokens {
                body["usage"] = json!({"prompt_tokens":tokens,"total_tokens":tokens});
            }
            if ordinal == 2 {
                body["data"] = json!([]);
            }
            if ordinal == 4 {
                body["error"] = json!({"message":"temporarily unavailable"});
            }
            let body = body.to_string();
            let status = if ordinal == 4 { 503 } else { 200 };
            socket.write_all(format!("HTTP/1.1 {status} Fixture\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).as_bytes()).await.unwrap();
            completed.add_permits(1);
        }
    });
    Provider {
        url,
        seen,
        sent,
        release,
        requests,
        worker,
    }
}
fn scope() -> Scope {
    Scope {
        user_id: "reader".into(),
        workspace_id: "research".into(),
        ..Default::default()
    }
}
fn request(url: &str, command: &str) -> EmbeddingRequest {
    EmbeddingRequest {
        scope: scope(),
        command_id: command.into(),
        operation_id: "source-window".into(),
        purpose: "index".into(),
        budget_group_id: "knowledge".into(),
        input: vec!["source evidence".into()],
        configuration: KnowledgeEmbeddingConfiguration {
            provider: "openai_compatible".into(),
            model: "fixture".into(),
            base_url: Some(url.into()),
            credential_ref: Some("secret:embedding".into()),
            dimensions: Some(2),
            max_input_characters: Some(100),
            pricing: Some(ModelPricing {
                currency: "USD".into(),
                version: "fixture".into(),
                source: "local fixture".into(),
                input_per_million: 1.0,
                output_per_million: 0.0,
                ..Default::default()
            }),
            ..Default::default()
        },
        ..Default::default()
    }
}
fn budget(h: &Harness, limit: u64, command: &str) {
    h.write_budget_group(
        "knowledge",
        BudgetGroupWrite {
            command_id: command.into(),
            scope: scope(),
            max_total_tokens: Some(limit),
            ..Default::default()
        },
    )
    .unwrap();
}

fn persistence_fixture(root: &std::path::Path) -> (Harness, rusqlite::Connection, Arc<Semaphore>) {
    let executor = Arc::new(LocalExecutor::open(root.join("workspace"), root.join("execution")).unwrap());
    let database = root.join("harness.sqlite");
    let harness = Harness::open(&database, executor).unwrap();
    let admission = Arc::new(Semaphore::new(1));
    harness.bind_model_admission(admission.clone()).unwrap();
    harness.save_stored_credential("embedding", StoredCredentialWrite {
        label: "local fixture".into(), api_key: Some("fixture-secret".into()),
    }).unwrap();
    budget(&harness, 100, "initial-budget");
    harness.inner.store.connection.lock().unwrap()
        .execute_batch(Sql::new("short fixture lock wait", "PRAGMA busy_timeout=1", "")).unwrap();
    (harness, rusqlite::Connection::open(database).unwrap(), admission)
}

#[tokio::test]
async fn first_embedding_waits_for_enough_input_allowance_without_creating_an_attempt() {
    let root = tempfile::tempdir().unwrap();
    let (h, _, _) = persistence_fixture(root.path());
    let provider = provider().await;
    provider.release.add_permits(1);
    let first = request(&provider.url, "index-window");
    budget(&h, 1, "too-small");
    let waiting = h.embeddings(first.clone()).await.unwrap();
    assert_eq!(waiting.status, "waiting");
    assert_eq!(waiting.error.unwrap().code, "budget_input_too_large");
    assert!(waiting.attempt_id.is_none());
    assert!(provider.requests.lock().unwrap().is_empty());
    budget(&h, 2, "fits");
    let reply = h.embeddings(first.clone()).await.unwrap();
    assert_eq!(reply.status, "completed");
    assert_eq!(h.embeddings(first).await.unwrap(), reply);
    assert_eq!(provider.requests.lock().unwrap().len(), 1);
    assert_eq!(h.budget_group("knowledge").unwrap().usage.known_total_tokens, 7);
}

#[tokio::test]
async fn received_embedding_retries_storage_without_holding_model_admission() {
    let root = tempfile::tempdir().unwrap();
    let (harness, writer, admission) = persistence_fixture(root.path());
    let provider = provider().await;
    let input = request(&provider.url, "received");
    let saving = tokio::spawn({
        let harness = harness.clone();
        let input = input.clone();
        async move { harness.embeddings(input).await }
    });
    provider.seen.acquire().await.unwrap().forget();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    provider.release.add_permits(1);
    provider.sent.acquire().await.unwrap().forget();
    let permit = tokio::time::timeout(Duration::from_secs(2), admission.acquire()).await.unwrap().unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    writer.execute_batch("ROLLBACK").unwrap();
    let response = tokio::time::timeout(Duration::from_secs(2), saving).await.unwrap().unwrap().unwrap();
    assert_eq!(response.status, "completed");
    assert_eq!(response.embeddings, Some(vec![vec![1.0, 0.0]]));
    assert_eq!(response.usage.as_ref().unwrap().total_tokens, Some(7));
    assert_eq!(harness.embeddings(input).await.unwrap(), response);
    assert_eq!(provider.requests.lock().unwrap().len(), 1);
    assert!(!harness.inner.embedding_operations.active().unwrap());
    let usage = harness.budget_group("knowledge").unwrap().usage;
    assert_eq!(usage.known_total_tokens, 7);
    assert!(usage.in_flight_attempt_ids.is_empty());
    assert!(usage.unknown_attempt_ids.is_empty());
    drop(permit);
}

#[tokio::test]
async fn queued_embedding_observes_the_returned_usage_before_reusing_the_slot() {
    let root = tempfile::tempdir().unwrap();
    let (h, writer, admission) = persistence_fixture(root.path());
    budget(&h, 7, "cap");
    let provider = provider().await;
    let submit = |command| {
        let h = h.clone();
        let input = request(&provider.url, command);
        tokio::spawn(async move { h.embeddings(input).await.unwrap() })
    };
    let first = submit("first");
    provider.seen.acquire().await.unwrap().forget();
    let second = submit("second");
    // Wait for the queued command to be stored before delaying the first reply.
    tokio::time::timeout(Duration::from_secs(2), async {
        while writer
            .query_row("SELECT COUNT(*) FROM model_operations", [], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap()
            < 2
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    provider.release.add_permits(1);
    provider.sent.acquire().await.unwrap().forget();

    let slot = tokio::time::timeout(Duration::from_secs(2), admission.acquire())
        .await
        .unwrap()
        .unwrap();
    drop(slot);
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(!second.is_finished());
    assert_eq!(admission.available_permits(), 1);
    writer.execute_batch("ROLLBACK").unwrap();
    let (paid, blocked) = tokio::time::timeout(Duration::from_secs(3), async {
        tokio::try_join!(first, second).unwrap()
    })
    .await
    .unwrap();
    assert_eq!(paid.usage.unwrap().total_tokens, Some(7));
    assert_eq!(blocked.error.unwrap().code, "budget_exhausted");
    assert!(blocked.attempt_id.is_none());
    assert_eq!(provider.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn removing_a_limit_releases_calls_queued_behind_an_uncommitted_reply() {
    let root = tempfile::tempdir().unwrap();
    let (h, _, admission) = persistence_fixture(root.path());
    h.submit_run(RunSpec {
        run_id: "source".into(),
        scope: scope(),
        workspace_root: h
            .inner
            .executor
            .workspace()
            .root()
            .to_string_lossy()
            .into_owned(),
        model: ModelConfig {
            model: "reader".into(),
            base_url: "http://127.0.0.1:9/v1".into(),
            ..Default::default()
        },
        ..Default::default()
    })
    .unwrap();
    let _saving = h
        .inner
        .settlements
        .begin(crate::budgets::BudgetOwner::Run("source".into()));
    h.bind_budget_group(
        "knowledge",
        BudgetGroupBindRequest {
            command_id: "bind".into(),
            run_ids: vec!["source".into()],
        },
    )
    .unwrap();
    let provider = provider().await;
    let queued = h.embeddings(request(&provider.url, "queued"));
    tokio::pin!(queued);
    assert!(
        tokio::time::timeout(Duration::from_millis(150), &mut queued)
            .await
            .is_err()
    );
    assert!(provider.requests.lock().unwrap().is_empty());
    assert_eq!(admission.available_permits(), 1);
    h.write_budget_group(
        "knowledge",
        BudgetGroupWrite {
            command_id: "unlimited".into(),
            scope: scope(),
            max_total_tokens: None,
            ..Default::default()
        },
    )
    .unwrap();
    provider.release.add_permits(1);
    let result = tokio::time::timeout(Duration::from_secs(3), queued)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.usage.unwrap().total_tokens, Some(7));
    assert_eq!(provider.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn shutdown_retains_the_received_embedding_owner_and_prior_cancellation() {
    let root = tempfile::tempdir().unwrap();
    let (harness, writer, admission) = persistence_fixture(root.path());
    let provider = provider().await;
    harness.submit_run(RunSpec { run_id: "cancelled-parent".into(), scope: scope(),
        budget_group_id: Some("knowledge".into()),
        workspace_root: harness.inner.executor.workspace().root().to_string_lossy().into_owned(),
        model: ModelConfig { model: "not-called".into(), base_url: "http://127.0.0.1:9".into(), ..Default::default() },
        ..Default::default()
    }).unwrap();
    let input = request(&provider.url, "shutdown");
    let saving = tokio::spawn({
        let harness = harness.clone();
        let input = input.clone();
        async move { harness.embeddings(input).await }
    });
    provider.seen.acquire().await.unwrap().forget();
    let cancelled = harness.cancel("cancelled-parent").unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    provider.release.add_permits(1);
    provider.sent.acquire().await.unwrap().forget();
    let permit = tokio::time::timeout(Duration::from_secs(2), admission.acquire()).await.unwrap().unwrap();
    let owner = harness.clone();
    let shutdown = tokio::spawn(async move { owner.shutdown().await });
    tokio::time::sleep(Duration::from_millis(150)).await;
    let retained = (!saving.is_finished(), !shutdown.is_finished(), harness.inner.embedding_operations.active().unwrap());
    writer.execute_batch("ROLLBACK").unwrap();
    let response = tokio::time::timeout(Duration::from_secs(2), saving).await.unwrap().unwrap().unwrap();
    tokio::time::timeout(Duration::from_secs(2), shutdown).await.unwrap().unwrap().unwrap();
    assert_eq!(retained, (true, true, true));
    assert_eq!(response.status, "completed");
    assert_eq!(response.embeddings, Some(vec![vec![1.0, 0.0]]));
    assert_eq!(response.usage.as_ref().unwrap().total_tokens, Some(7));
    assert_eq!(harness.embeddings(input).await.unwrap(), response);
    assert!(!harness.inner.embedding_operations.active().unwrap());
    assert_eq!(harness.budget_group("knowledge").unwrap().usage.known_total_tokens, 7);
    let parent = harness.get_run("cancelled-parent").unwrap();
    assert_eq!(parent.status, RunStatus::Cancelled);
    assert_eq!(parent.revision, cancelled.revision);
    assert_eq!(provider.requests.lock().unwrap().len(), 1);
    drop(permit);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn embedding_admission_preserves_run_closing_and_keeps_unknown_receipts() {
    let temp = tempfile::tempdir().unwrap();
    let executor = Arc::new(LocalExecutor::open(temp.path().join("workspace"), temp.path().join("execution")).unwrap());
    let h = Harness::open(temp.path().join("harness.sqlite"), executor.clone()).unwrap();
    h.save_stored_credential("embedding", StoredCredentialWrite {
        label: "local fixture".into(), api_key: Some("fixture-secret".into()),
    }).unwrap();
    budget(&h, 1_000, "shared");
    h.submit_run(RunSpec { run_id: "parent".into(), scope: scope(), budget_group_id: Some("knowledge".into()),
        workspace_root: executor.workspace().root().to_string_lossy().into(),
        model: ModelConfig { model: "parent".into(), base_url: "http://127.0.0.1:9/v1".into(), ..Default::default() },
        messages: vec![Message::text("goal", MessageRole::User, "Retain the unresolved question.")],
        finalization: Some(RunFinalizationPolicy { last_work_instructions: "Return the contribution.".into(),
            final_response_instructions: "Retain unresolved work.".into(), ..Default::default() }),
        ..Default::default() }).unwrap();
    assert!(!h.should_stop("parent").unwrap());
    let run = h.get_run("parent").unwrap();
    let body = crate::model::ModelClient::request_body(&run.spec, &run.messages).unwrap();
    let (turn, attempt) = h.begin_attempt_prepared("parent", run.revision, None, &body, &run.spec.model, &[],
        &crate::budgets::RequestForecast { request_tokens: Some(500), remaining_closing_tokens: Some(500), closing_tokens: Some(500),
            ..Default::default() }).unwrap().unwrap();
    h.commit_reply("parent", &turn, &attempt, &crate::model::ModelReply {
        raw: json!({"fixture":true}), message: Message::text("observation", MessageRole::Assistant, "A condition remains unresolved."),
        usage: Usage { input_tokens: Some(500), output_tokens: Some(0), total_tokens: Some(500) }, finish_reason: "stop".into(),
    }).unwrap();
    let provider = provider().await;
    provider.release.add_permits(1);
    let first = request(&provider.url, "first");
    let blocked = h.embeddings(first.clone()).await.unwrap();
    assert_eq!(blocked.status, "waiting");
    assert_eq!(blocked.error.unwrap().code, "budget_headroom_reserved");
    assert!(blocked.attempt_id.is_none());
    assert!(provider.requests.lock().unwrap().is_empty());
    budget(&h, 1_010, "increase");
    let completed = h.embeddings(first.clone()).await.unwrap();
    assert_eq!(completed.status, "completed");
    assert_eq!(h.embeddings(first).await.unwrap().attempt_id, completed.attempt_id);
    let second = request(&provider.url, "second");
    let waiting = h.embeddings(second.clone()).await.unwrap();
    assert_eq!(waiting.status, "waiting");
    assert_eq!(waiting.error.unwrap().code, "budget_headroom_reserved");
    assert!(waiting.attempt_id.is_none());
    assert_eq!(provider.requests.lock().unwrap().len(), 1);
    h.finish_completed("parent").unwrap();
    let accepted = h.embeddings(second).await.unwrap();
    assert_eq!(accepted.status, "completed");
    assert_eq!(accepted.usage.as_ref().unwrap().total_tokens, None);
    let group = h.budget_group("knowledge").unwrap();
    assert_eq!(group.max_total_tokens, Some(1_010));
    assert_eq!(group.usage.known_total_tokens, 507);
    assert_eq!(group.usage.unknown_attempt_ids, [accepted.attempt_id.unwrap()]);
    let db = h.inner.store.reader().unwrap();
    assert_eq!(crate::budgets::provisional_usage(&db, "knowledge", true).unwrap(), 7);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn embedding_attempts_share_admission_budget_and_durable_results_without_runs() {
    let temp = tempfile::tempdir().unwrap();
    let executor = Arc::new(
        LocalExecutor::open(temp.path().join("workspace"), temp.path().join("execution")).unwrap(),
    );
    let path = temp.path().join("harness.sqlite");
    let h = Harness::open_with_options(
        &path,
        executor.clone(),
        crate::HarnessOptions {
            concurrent_models: 1,
            concurrent_models_per_user: 1,
            ..Default::default()
        },
    )
    .unwrap();
    h.save_stored_credential(
        "embedding",
        StoredCredentialWrite {
            label: "local fixture".into(),
            api_key: Some("fixture-secret".into()),
        },
    )
    .unwrap();
    budget(&h, 7, "first-budget");
    let provider = provider().await;
    let first_request = request(&provider.url, "first");
    let first = tokio::spawn({
        let h = h.clone();
        let r = first_request.clone();
        async move { h.embeddings(r).await.unwrap() }
    });
    provider.seen.acquire().await.unwrap().forget();
    let same = tokio::spawn({
        let h = h.clone();
        let r = first_request.clone();
        async move { h.embeddings(r).await.unwrap() }
    });
    let second_request = request(&provider.url, "second");
    let second = tokio::spawn({
        let h = h.clone();
        let r = second_request.clone();
        async move { h.embeddings(r).await.unwrap() }
    });
    assert!(
        tokio::time::timeout(Duration::from_millis(30), provider.seen.acquire())
            .await
            .is_err()
    );
    assert_eq!(
        h.budget_group("knowledge")
            .unwrap()
            .usage
            .in_flight_attempt_ids
            .len(),
        1
    );
    provider.release.add_permits(1);
    let first = first.await.unwrap();
    assert_eq!(first, same.await.unwrap());
    let blocked = second.await.unwrap();
    assert_eq!(blocked.status, "waiting");
    assert_eq!(blocked.error.unwrap().code, "budget_exhausted");
    assert!(blocked.attempt_id.is_none());
    assert_eq!(first.usage.as_ref().unwrap().output_tokens, Some(0));
    assert_eq!(first.usage.as_ref().unwrap().total_tokens, Some(7));
    assert_eq!(h.embeddings(first_request.clone()).await.unwrap(), first);
    assert_eq!(provider.requests.lock().unwrap().len(), 1);
    {
        let db = h.inner.store.connection.lock().unwrap();
        let cost: String = db
            .query_row(
                Sql::new(
                    "assert embedding price",
                    "SELECT projection FROM attempt_costs",
                    "",
                ),
                [],
                |r| r.get(0),
            )
            .unwrap();
        let cost: AttemptCost = serde_json::from_str(&cost).unwrap();
        assert_eq!(cost.estimate, Some(0.000007));
        let no_runs: u64 = db
            .query_row(
                Sql::new(
                    "no fabricated Runs",
                    "SELECT (SELECT count(*) FROM runs)+(SELECT count(*) FROM turns)",
                    "",
                ),
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(no_runs, 0);
    }
    budget(&h, 100, "more-budget");
    let second = h.embeddings(second_request).await.unwrap();
    assert_eq!(second.status, "completed");
    assert_eq!(second.usage.as_ref().unwrap().input_tokens, None);
    assert_eq!(
        h.budget_group("knowledge")
            .unwrap()
            .usage
            .unknown_attempt_ids,
        [second.attempt_id.clone().unwrap()]
    );
    let mut wrong = request(&provider.url, "wrong-owner");
    wrong.scope.user_id = "other".into();
    assert!(matches!(
        h.embeddings(wrong).await,
        Err(HarnessError::Conflict(_))
    ));
    let mut invalid = request(&provider.url, "invalid-vectors");
    let malformed = h.embeddings(invalid.clone()).await.unwrap();
    assert_eq!(malformed.status, "failed");
    assert_eq!(malformed.error.as_ref().unwrap().code, "response_shape");
    assert_eq!(malformed.usage.as_ref().unwrap().input_tokens, Some(3));
    assert_eq!(h.embeddings(invalid.clone()).await.unwrap(), malformed);
    invalid.retry_attempt_id = malformed.attempt_id.clone();
    let repaired = h.embeddings(invalid.clone()).await.unwrap();
    assert_eq!(repaired.status, "completed");
    assert_eq!(h.embeddings(invalid).await.unwrap(), repaired);
    let mut retry = request(&provider.url, "retry");
    let failure = h.embeddings(retry.clone()).await.unwrap();
    assert!(failure.error.as_ref().unwrap().retryable);
    retry.retry_attempt_id = failure.attempt_id;
    let resumed = h.embeddings(retry.clone()).await.unwrap();
    assert_eq!(resumed.status, "completed");
    assert_eq!(h.embeddings(retry).await.unwrap(), resumed);
    let mut crash = request(&provider.url, "process-loss");
    // Simulate process loss after real admission but before its response commit.
    let key = format!(
        "embedding:{:x}",
        Sha256::digest(serde_json::to_vec(&json!([crash.scope, crash.command_id])).unwrap())
    );
    assert!(persistence::prepare(&h, &key, &crash).unwrap().is_none());
    let admitted = persistence::admit(&h, &key, &crash).unwrap().unwrap();
    drop(h);
    let h = Harness::open(&path, executor).unwrap();
    let interrupted = h.embeddings(crash.clone()).await.unwrap();
    assert_eq!(interrupted.status, "interrupted");
    assert_eq!(interrupted.usage.as_ref().unwrap().total_tokens, None);
    crash.retry_attempt_id = Some(admitted.clone());
    assert_eq!(h.embeddings(crash).await.unwrap().status, "completed");
    assert_eq!(h.embeddings(first_request).await.unwrap(), first);
    let usage = h.budget_group_for_display("knowledge").unwrap().0.usage;
    assert_eq!(usage.known_total_tokens, 32);
    assert_eq!(usage.total_tokens, None);
    assert!(usage.unknown_attempt_ids.contains(&admitted));
    assert_eq!(provider.requests.lock().unwrap().len(), 7);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "isolated PostgreSQL fixture; set AROS_TEST_PG_BIN and AROS_TEST_PG_SHARE"]
async fn legacy_attempt_owners_upgrade_and_transfer_with_embedding_receipts_to_postgres() {
    use aros_storage::{BackendConfig, Connection, PostgresConfig, StoreConfig, TlsMode};
    let pg = postgres::Pg::launch();
    let variable = "AROS_EMBEDDING_STORAGE_FIXTURE";
    std::env::set_var(
        variable,
        format!(
            "host=localhost port={} user=aros_fixture dbname=postgres",
            pg.port
        ),
    );
    let storage = StoreConfig {
        namespace: "embedding_fixture".into(),
        backend: BackendConfig::Postgres(PostgresConfig {
            connection_ref: variable.into(),
            tls_mode: TlsMode::VerifyFull,
            tls_ca_file: Some(pg.directory.path().join("server.crt")),
            connect_timeout_ms: 3000,
            operation_timeout_ms: 10000,
        }),
    };
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("harness.sqlite");
    let executor = Arc::new(
        LocalExecutor::open(temp.path().join("workspace"), temp.path().join("execution")).unwrap(),
    );
    let legacy = RunSnapshot {
        spec: RunSpec {
            run_id: "legacy".into(),
            scope: scope(),
            workspace_root: executor.workspace().root().to_string_lossy().into(),
            model: ModelConfig {
                base_url: "http://127.0.0.1/unused".into(),
                model: "retained-model".into(),
                ..Default::default()
            },
            ..Default::default()
        },
        status: RunStatus::Paused,
        created_at: crate::store::now(),
        updated_at: crate::store::now(),
        revision: 1,
        turn_count: 1,
        ..Default::default()
    };
    let old_response =
        json!({"choices":[],"usage":{"prompt_tokens":2,"completion_tokens":3,"total_tokens":5}})
            .to_string();
    let old_cost = AttemptCost {
        attempt_id: "legacy-attempt".into(),
        provider: "openai_compatible".into(),
        model: "retained-model".into(),
        reason: Some("price_not_configured".into()),
        ..Default::default()
    };
    {
        let db = Connection::open_sqlite(&path).unwrap();
        db.execute_batch(crate::store::queries::BASE_SCHEMA)
            .unwrap();
        db.execute_batch(Sql::new("pre-embedding physical ledger fixture",r#"
            PRAGMA foreign_keys=OFF;
            DROP TABLE model_attempts;
            DROP TABLE model_operations;
            CREATE TABLE model_attempts(attempt_id TEXT PRIMARY KEY,turn_id TEXT NOT NULL REFERENCES turns(turn_id),
                status TEXT NOT NULL,started_at TEXT NOT NULL,finished_at TEXT,response TEXT,error TEXT,request TEXT);
            CREATE INDEX model_attempts_by_turn ON model_attempts(turn_id);
            CREATE TABLE attempt_usage(attempt_id TEXT PRIMARY KEY REFERENCES model_attempts(attempt_id),
                run_id TEXT NOT NULL REFERENCES runs(run_id),input_tokens INTEGER,output_tokens INTEGER,total_tokens INTEGER,usage_source TEXT);
            CREATE TABLE attempt_costs(attempt_id TEXT PRIMARY KEY REFERENCES model_attempts(attempt_id),
                run_id TEXT NOT NULL REFERENCES runs(run_id),projection TEXT NOT NULL);
            UPDATE harness_meta SET value='3' WHERE key='schema_version';
            PRAGMA foreign_keys=ON;
        "#,"" )).unwrap();
        db.execute(
            Sql::new(
                "retained Run fixture",
                "INSERT INTO runs VALUES('legacy',?1)",
                "",
            ),
            [serde_json::to_string(&legacy).unwrap()],
        )
        .unwrap();
        db.execute(Sql::new("retained contexts fixture","INSERT INTO run_contexts VALUES('legacy','initial','[]'),('legacy','result','null')",""),[]).unwrap();
        db.execute(Sql::new("retained Turn fixture","INSERT INTO turns VALUES('legacy-turn','legacy',1,'completed','{}',?1,'{\"input_tokens\":2,\"output_tokens\":3,\"total_tokens\":5}')",""),[&old_response]).unwrap();
        db.execute(Sql::new("retained attempt fixture","INSERT INTO model_attempts(rowid,attempt_id,turn_id,status,started_at,finished_at,response,request) VALUES(41,'legacy-attempt','legacy-turn','completed','2026-01-01T00:00:00Z','2026-01-01T00:00:01Z',?1,'{}')",""),[&old_response]).unwrap();
        db.execute(
            crate::store::queries::INSERT_ATTEMPT_MODEL,
            aros_storage::params![
                "legacy-attempt",
                serde_json::to_string(&legacy.spec.model).unwrap()
            ],
        )
        .unwrap();
        db.execute(
            Sql::new(
                "retained usage fixture",
                "INSERT INTO attempt_usage VALUES('legacy-attempt','legacy',2,3,5,'response')",
                "",
            ),
            [],
        )
        .unwrap();
        db.execute(Sql::new("retained cost fixture","INSERT INTO attempt_costs(rowid,attempt_id,run_id,projection) VALUES(19,'legacy-attempt','legacy',?1)",""),[serde_json::to_string(&old_cost).unwrap()]).unwrap();
    }
    let h = Harness::open(&path, executor.clone()).unwrap();
    assert_eq!(h.get_run("legacy").unwrap().status, RunStatus::Paused);
    assert_eq!(h.run_usage_summary("legacy").unwrap().known_total_tokens, 5);
    assert_eq!(
        h.attempt_costs("legacy", 0, 10).unwrap(),
        vec![old_cost.clone()]
    );
    {
        let db = h.inner.store.connection.lock().unwrap();
        assert_eq!(
            db.query_row(
                Sql::new(
                    "retained order",
                    "SELECT rowid FROM model_attempts WHERE attempt_id='legacy-attempt'",
                    ""
                ),
                [],
                |r| r.get::<_, u64>(0)
            )
            .unwrap(),
            41
        );
        assert!(db
            .query(
                Sql::new("retained foreign keys", "PRAGMA foreign_key_check", ""),
                []
            )
            .unwrap()
            .is_empty());
    }
    budget(&h, 100, "budget");
    h.bind_budget_group(
        "knowledge",
        BudgetGroupBindRequest {
            command_id: "bind-legacy".into(),
            run_ids: vec!["legacy".into()],
        },
    )
    .unwrap();
    h.save_stored_credential(
        "embedding",
        StoredCredentialWrite {
            label: "fixture".into(),
            api_key: Some("fixture-secret".into()),
        },
    )
    .unwrap();
    let provider = provider().await;
    provider.release.add_permits(1);
    let request = request(&provider.url, "source-batch");
    let receipt = h.embeddings(request.clone()).await.unwrap();
    assert_eq!(receipt.status, "completed");
    assert_eq!(
        h.budget_group("knowledge")
            .unwrap()
            .usage
            .known_total_tokens,
        12
    );
    drop(h);
    Harness::migrate_sqlite_to_postgres(&path, &executor, &storage).unwrap();
    let h = Harness::open_with_storage(
        &path,
        executor.clone(),
        crate::HarnessOptions::default(),
        storage.clone(),
    )
    .unwrap();
    assert_eq!(h.embeddings(request.clone()).await.unwrap(), receipt);
    assert_eq!(provider.requests.lock().unwrap().len(), 1);
    assert_eq!(h.run_usage_summary("legacy").unwrap().known_total_tokens, 5);
    assert_eq!(h.attempt_costs("legacy", 0, 10).unwrap(), vec![old_cost]);
    let usage = h.budget_group_for_display("knowledge").unwrap().0.usage;
    assert_eq!(usage.known_total_tokens, 12);
    assert_eq!(usage.costs.unpriced_attempt_ids, ["legacy-attempt"]);
    let mut next = request.clone();
    next.command_id = "pg-batch".into();
    let unknown = h.embeddings(next.clone()).await.unwrap();
    assert_eq!(unknown.status, "completed");
    assert_eq!(unknown.usage.as_ref().unwrap().total_tokens, None);
    drop(h);
    pg.stop();
    pg.start();
    let h = Harness::open_with_storage(&path, executor, crate::HarnessOptions::default(), storage)
        .unwrap();
    assert_eq!(h.embeddings(next).await.unwrap(), unknown);
    assert_eq!(h.embeddings(request).await.unwrap(), receipt);
    assert_eq!(provider.requests.lock().unwrap().len(), 2);
    let usage = h.budget_group("knowledge").unwrap().usage;
    assert_eq!(usage.known_total_tokens, 12);
    assert_eq!(usage.total_tokens, None);
    assert_eq!(usage.unknown_attempt_ids, [unknown.attempt_id.unwrap()]);
}
