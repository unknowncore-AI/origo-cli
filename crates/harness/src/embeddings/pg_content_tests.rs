use super::persistence;
use crate::{Harness, HarnessError, HarnessOptions};
use aros_execution::LocalExecutor;
use aros_protocol::*;
use aros_storage::{BackendConfig, Connection, PostgresConfig, Sql, StoreConfig, TlsMode};
use serde_json::{json, Value};
use std::{path::Path, sync::Arc, time::Duration};

#[path = "../../../storage/tests/support/postgres.rs"]
mod postgres;

fn sql(value: &str) -> Sql<'_> {
    Sql::new("job and embedding content fixture", value, value)
}

fn originals(db: &Connection) -> Vec<(String, String, String)> {
    let mut rows = Vec::new();
    for (table, key, body, extra) in [
        ("job_results", "delivery_id", "payload", "payload"),
        (
            "model_operations",
            "operation_key",
            "request",
            "budget_group_id",
        ),
        ("job_delivery_commands", "command_id", "request", "response"),
    ] {
        rows.extend(
            db.query(
                sql(&format!(
                    "SELECT {key},{body},{extra} FROM {table} ORDER BY {key}"
                )),
                [],
            )
            .unwrap()
            .into_iter()
            .map(|row| {
                (
                    row.get(0).unwrap(),
                    row.get(1).unwrap(),
                    row.get(2).unwrap(),
                )
            }),
        );
    }
    rows
}

fn open(path: &Path, executor: &Arc<LocalExecutor>, config: &StoreConfig) -> Harness {
    Harness::open_with_storage(
        path,
        executor.clone(),
        HarnessOptions::default(),
        config.clone(),
    )
    .unwrap()
}

fn job(h: &Harness, executor: &LocalExecutor, run: &str, id: &str) -> JobResult {
    h.watch_job(
        run,
        &ToolCall {
            tool_call_id: format!("call-{id}"),
            ..Default::default()
        },
        id,
    )
    .unwrap();
    executor
        .start(ExecutionRequest {
            execution_id: id.into(),
            run_id: Some(run.into()),
            tool_call_id: Some(format!("call-{id}")),
            command: vec![
                "sh".into(),
                "-c".into(),
                "printf 'out\\000tail'; printf 'err\\000tail' >&2".into(),
            ],
            ..Default::default()
        })
        .unwrap();
    assert_eq!(
        executor.wait(id, Duration::from_secs(5)).unwrap().status,
        ExecutionStatus::Completed
    );
    let mut result = h.prepare_job_result(id).unwrap().unwrap();
    Harness::read_job_output(executor, &mut result);
    assert_eq!(result.stdout.data, b"out\0tail");
    assert_eq!(result.stderr.data, b"err\0tail");
    result.output_errors = Some(
        [(
            "stderr".into(),
            ErrorInfo {
                code: "retained_native_diagnostic".into(),
                message: "diagnostic\0retained".into(),
                ..Default::default()
            },
        )]
        .into(),
    );
    let id = result.delivery_id.clone();
    h.publish_job_result(result).unwrap();
    h.job_result(&id).unwrap()
}

fn embedding(h: &Harness, request: &EmbeddingRequest, key: &str) -> EmbeddingResponse {
    assert!(persistence::prepare(h, key, request).unwrap().is_none());
    let attempt = persistence::admit(h, key, request).unwrap().unwrap();
    assert_eq!(
        h.account_model_requests_active(&request.scope.user_id)
            .unwrap(),
        1
    );
    let response = persistence::finish(h, key, request, &attempt,
        Some(&json!({"data":[{"index":0,"embedding":[1.0,0.0]}],"usage":{"prompt_tokens":3,"total_tokens":3}})), None).unwrap();
    assert_eq!(
        persistence::prepare(h, key, request).unwrap(),
        Some(response.clone())
    );
    let mut changed = request.clone();
    changed.input.push("different".into());
    assert!(matches!(
        persistence::prepare(h, key, &changed),
        Err(HarnessError::Conflict(_))
    ));
    response
}

#[test]
#[ignore = "isolated PostgreSQL fixture; set AROS_TEST_PG_BIN and AROS_TEST_PG_SHARE"]
fn pg_job_embedding_content_survives_upgrade_replay_and_purge() {
    let pg = postgres::Pg::launch();
    let reference = "AROS_PG_JOB_EMBEDDING_CONTENT_FIXTURE";
    std::env::set_var(
        reference,
        format!(
            "host=localhost port={} user=aros_fixture dbname=postgres",
            pg.port
        ),
    );
    let config = StoreConfig {
        namespace: "job_embedding_content".into(),
        backend: BackendConfig::Postgres(PostgresConfig {
            connection_ref: reference.into(),
            tls_mode: TlsMode::VerifyFull,
            tls_ca_file: Some(pg.directory.path().join("server.crt")),
            connect_timeout_ms: 2000,
            operation_timeout_ms: 5000,
        }),
    };
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("harness.sqlite");
    let executor = Arc::new(
        LocalExecutor::open(temp.path().join("workspace"), temp.path().join("execution")).unwrap(),
    );
    let scope = Scope {
        user_id: "reader".into(),
        workspace_id: "workspace".into(),
        ..Default::default()
    };
    let h = Harness::open(&path, executor.clone()).unwrap();
    h.write_budget_group(
        "embedding-budget",
        BudgetGroupWrite {
            command_id: "budget-command".into(),
            scope: scope.clone(),
            ..Default::default()
        },
    )
    .unwrap();
    for id in ["owner", "keep"] {
        h.submit_run(RunSpec {
            run_id: id.into(),
            scope: scope.clone(),
            domain: DomainRef {
                kind: DomainKind::ResearchStep,
                id: id.into(),
                session_id: Some("session".into()),
                ..Default::default()
            },
            workspace_root: executor.workspace().root().to_string_lossy().into(),
            model: ModelConfig {
                model: "never-called".into(),
                base_url: "http://127.0.0.1:9/v1".into(),
                ..Default::default()
            },
            messages: vec![Message::text(
                format!("goal-{id}"),
                MessageRole::User,
                "Retain original output.",
            )],
            ..Default::default()
        })
        .unwrap();
        h.pause(id).unwrap();
    }
    let result = job(&h, &executor, "owner", "source-job");
    let kept = job(&h, &executor, "keep", "keep-job");
    let delivery = JobDeliveryRequest {
        command_id: "source-delivery".into(),
        target_run_id: "owner".into(),
    };
    let delivered = h
        .deliver_job(&result.delivery_id, delivery.clone())
        .unwrap();
    let control = JobControlRequest {
        command_id: "source-control".into(),
        scope: scope.clone(),
        session_id: "session".into(),
        action: JobControlAction::Pause,
        ..Default::default()
    };
    let page = h.control_jobs(control.clone()).unwrap();
    let request = EmbeddingRequest {
        command_id: "source-embedding".into(),
        operation_id: "source-window".into(),
        purpose: "index".into(),
        scope: scope.clone(),
        budget_group_id: "embedding-budget".into(),
        input: vec!["authored\0evidence".into()],
        configuration: KnowledgeEmbeddingConfiguration {
            provider: "openai_compatible".into(),
            model: "never-called".into(),
            dimensions: Some(2),
            base_url: Some("http://127.0.0.1:9/v1".into()),
            ..Default::default()
        },
        ..Default::default()
    };
    let response = embedding(&h, &request, "source-operation");
    {
        let db = h.inner.store.connection.lock().unwrap();
        db.execute(sql("INSERT INTO model_operations(operation_key,request,budget_group_id) VALUES('partial-operation',$1,'embedding-budget')"),
            [json!({"scope":{"user_id":"legacy"},"input":["partial\0input"]}).to_string()]).unwrap();
        db.execute(sql("INSERT INTO job_results(delivery_id,execution_id,payload) VALUES('partial-result','partial-execution',$1)"),
            [json!({"origin_run_id":"legacy","scope":{"user_id":"legacy"},"stdout":"partial\0output"}).to_string()]).unwrap();
        db.execute(sql("INSERT INTO job_delivery_commands(command_id,request,response) VALUES('partial-command','{}',$1)"),
            [json!({"origin_run_id":"legacy","stderr":"partial\0diagnostic"}).to_string()]).unwrap();
        for table in ["events", "tool_calls", "run_messages", "command_receipts", "job_results", "model_operations", "job_delivery_commands"] {
            db.execute_batch(sql(&format!("UPDATE {table} SET index_data=NULL")))
                .unwrap();
        }
        db.execute(sql("WITH RECURSIVE history(seq) AS (VALUES(100) UNION ALL SELECT seq+1 FROM history WHERE seq<300) INSERT INTO events(run_id,seq,event) SELECT 'owner',seq,json_set($1,'$.seq',seq,'$.event_id','retained-'||seq) FROM history"),
            [json!({"schema_version":1,"event_id":"retained","run_id":"owner","seq":0,"kind":"model_delta","occurred_at":"2026-11-30T00:00:00Z","data":{"text_delta":"retained\0history"}}).to_string()]).unwrap();
    }
    let original = originals(&h.inner.store.reader().unwrap());
    drop(h);
    let receipt = Harness::migrate_sqlite_to_postgres(&path, &executor, &config).unwrap();
    assert_eq!(
        Harness::migrate_sqlite_to_postgres(&path, &executor, &config).unwrap(),
        receipt
    );
    let h = open(&path, &executor, &config);
    assert_eq!(originals(&h.inner.store.reader().unwrap()), original);
    let history = h.read_events("owner", 99, 300).unwrap();
    assert_eq!(history.len(), 201);
    assert_eq!(history.last().unwrap().seq, 300);
    assert!(history.iter().all(|event| event.data["text_delta"] == "retained\0history"));
    {
        let db = h.inner.store.reader().unwrap();
        for table in ["events", "tool_calls", "run_messages", "command_receipts", "job_results", "model_operations", "job_delivery_commands"] {
            assert_eq!(db.query_row(sql(&format!("SELECT COUNT(*) FROM {table} WHERE index_data IS NULL")), [], |row| row.get::<_, u64>(0)).unwrap(), 0, "{table}");
        }
    }
    assert_eq!(
        h.deliver_job(&result.delivery_id, delivery.clone())
            .unwrap(),
        delivered
    );
    assert_eq!(h.control_jobs(control.clone()).unwrap(), page);
    assert_eq!(
        persistence::prepare(&h, "source-operation", &request).unwrap(),
        Some(response.clone())
    );
    assert_eq!(
        h.job_inbox_scoped(&scope, "session", None, 0, 10)
            .unwrap()
            .items,
        [kept.clone()]
    );
    assert_eq!(
        h.job_inbox_for_user(Some("reader"), Some("session"), 0, 10)
            .unwrap()
            .items,
        [kept.clone()]
    );
    assert_eq!(
        h.jobs(&scope, "session", None, true, None, 10)
            .unwrap()
            .items
            .len(),
        2
    );
    assert_eq!(
        h.account_usage_summary("reader")
            .unwrap()
            .known_total_tokens,
        3
    );
    assert_eq!(
        h.account_usage_for_display("reader")
            .unwrap()
            .0
            .known_total_tokens,
        3
    );
    assert_eq!(h.account_model_requests_active("reader").unwrap(), 0);
    let db = Connection::open("unused", &config.domain("harness")).unwrap();
    let index_ids = || {
        db.query(sql("SELECT relname,oid::bigint FROM pg_class WHERE relnamespace=current_schema()::regnamespace AND relname IN ('events_by_kind','events_by_attempt','tools_by_name','tools_statistics','purge_session_commands') ORDER BY relname"), [])
        .unwrap().into_iter().map(|row| (row.get::<_, String>(0).unwrap(), row.get::<_, u64>(1).unwrap())).collect::<Vec<_>>()
    };
    let indexes = index_ids();
    assert_eq!(indexes.len(), 5);
    drop(h);
    for table in ["job_results", "model_operations", "job_delivery_commands"] {
        db.execute_batch(sql(&format!("ALTER TABLE {table} DROP COLUMN index_data")))
            .unwrap();
    }
    db.execute_batch(sql(
        "UPDATE harness_meta SET value='6' WHERE key='schema_version'",
    ))
    .unwrap();
    Harness::prepare_postgres_content_index(&config, &|_| Ok(())).unwrap();
    let h = open(&path, &executor, &config);
    assert_eq!(index_ids(), indexes);
    assert_eq!(originals(&db), original);
    assert_eq!(
        db.query_row(
            sql("SELECT value FROM harness_meta WHERE key='schema_version'"),
            [],
            |row| row.get::<_, String>(0)
        )
        .unwrap(),
        "7"
    );
    assert_eq!(db.query_row(sql("SELECT index_data::jsonb#>>'{scope,user_id}' FROM model_operations WHERE operation_key='partial-operation'"), [], |row| row.get::<_, String>(0)).unwrap(), "legacy");
    let mut pg_request = request.clone();
    pg_request.command_id = "pg-embedding".into();
    embedding(&h, &pg_request, "pg-operation");
    assert_eq!(
        h.account_usage_summary("reader")
            .unwrap()
            .known_total_tokens,
        6
    );
    let fresh = job(&h, &executor, "owner", "pg-job");
    let pg_delivery = JobDeliveryRequest {
        command_id: "pg-delivery".into(),
        target_run_id: "owner".into(),
    };
    let fresh_delivered = h
        .deliver_job(&fresh.delivery_id, pg_delivery.clone())
        .unwrap();
    assert_eq!(
        h.deliver_job(&fresh.delivery_id, pg_delivery).unwrap(),
        fresh_delivered
    );
    let pg_control = JobControlRequest {
        command_id: "pg-control".into(),
        ..control.clone()
    };
    let pg_page = h.control_jobs(pg_control.clone()).unwrap();
    assert_eq!(h.control_jobs(pg_control.clone()).unwrap(), pg_page);
    h.finish_completed("owner").unwrap();
    let purged = h
        .purge_runs("purge-owner", &scope, &["owner".into()], None)
        .unwrap();
    assert_eq!(purged.status, RunPurgeStatus::Completed);
    assert_eq!(
        h.purge_runs("purge-owner", &scope, &["owner".into()], None)
            .unwrap(),
        purged
    );
    assert_eq!(h.job_result(&kept.delivery_id).unwrap(), kept);
    assert!(matches!(
        h.job_result(&result.delivery_id),
        Err(HarnessError::NotFound(_))
    ));
    for request in [control, pg_control] {
        let retained = h.control_jobs(request).unwrap();
        assert_eq!(retained.items.len(), 1);
        assert_eq!(retained.items[0].delivery.as_ref(), Some(&kept));
    }
    assert_eq!(db.query_row(sql("SELECT COUNT(*) FROM job_delivery_commands WHERE command_id IN ('source-delivery','pg-delivery')"), [], |row| row.get::<_, u64>(0)).unwrap(), 0);
    let index: String = db
        .query_row(
            sql("SELECT index_data FROM job_delivery_commands WHERE command_id='pg-control'"),
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&index).unwrap()["page_origin_run_ids"],
        json!(["keep"])
    );
    assert_eq!(
        persistence::prepare(&h, "source-operation", &request).unwrap(),
        Some(response)
    );
}
