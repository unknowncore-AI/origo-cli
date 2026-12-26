use super::*;
use aros_execution::LocalExecutor;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tempfile::TempDir;

fn scope() -> Scope {
    Scope {
        user_id: "user".into(),
        workspace_id: "space".into(),
        ..Default::default()
    }
}
fn spec(root: &std::path::Path, id: &str, session: &str) -> RunSpec {
    RunSpec {
        run_id: id.into(),
        scope: scope(),
        domain: DomainRef {
            kind: DomainKind::ResearchTask,
            id: id.into(),
            session_id: Some(session.into()),
            ..Default::default()
        },
        workspace_root: root.to_string_lossy().into(),
        working_directory: ".".into(),
        ..Default::default()
    }
}
fn fixture() -> (TempDir, Arc<LocalExecutor>, Harness) {
    let tmp = tempfile::tempdir().unwrap();
    let workspace = tmp.path().join("research");
    std::fs::create_dir(&workspace).unwrap();
    let executor = Arc::new(LocalExecutor::open(workspace, tmp.path().join("execution")).unwrap());
    let harness = Harness::open(tmp.path().join("harness.sqlite"), executor.clone()).unwrap();
    (tmp, executor, harness)
}

#[test]
fn purge_removes_context_attempts_and_keeps_shared_spent_budget_after_reopen() {
    let (tmp, executor, h) = fixture();
    h.write_budget_group(
        "shared",
        BudgetGroupWrite {
            command_id: "budget".into(),
            scope: scope(),
            max_total_tokens: Some(100),
            ..Default::default()
        },
    )
    .unwrap();
    let mut deleted = spec(executor.workspace().root(), "delete", "one");
    deleted.budget_group_id = Some("shared".into());
    h.submit_run(deleted.clone()).unwrap();
    h.submit_run(spec(executor.workspace().root(), "keep", "two"))
        .unwrap();
    {
        let db = h.inner.store.connection.lock().unwrap();
        db.execute(Sql::new("test turn","INSERT INTO turns(turn_id,run_id,ordinal,status,request,response,usage) VALUES('t','delete',0,'completed','private request','private result','{}')",""),[]).unwrap();
        db.execute(Sql::new("test attempt",r#"INSERT INTO model_attempts(attempt_id,turn_id,status,started_at,request,response) VALUES('a','t','completed','now','private input','{"usage":{"prompt_tokens_details":{"cached_tokens":4}}}')"#,""),[]).unwrap();
        db.execute(Sql::new("test usage","INSERT INTO attempt_usage(attempt_id,run_id,input_tokens,output_tokens,total_tokens,usage_source) VALUES('a','delete',7,3,10,'response')",""),[]).unwrap();
        let model = ModelConfig {
            provider: "openai_compatible".into(),
            pricing: Some(ModelPricing {
                currency: "USD".into(),
                version: "fixture".into(),
                source: "test".into(),
                input_per_million: 2.0,
                output_per_million: 8.0,
                cached_input_per_million: Some(0.2),
                ..Default::default()
            }),
            ..Default::default()
        };
        db.execute(
            Sql::new(
                "test frozen price",
                "INSERT INTO attempt_models(attempt_id,config) VALUES('a',?1)",
                "",
            ),
            [serde_json::to_string(&model).unwrap()],
        )
        .unwrap();
        costs::record(&db, "a").unwrap();
        let unknown_cost = AttemptCost {
            attempt_id: "unknown".into(),
            ..Default::default()
        };
        db.execute(Sql::new("test unknown usage",r#"INSERT INTO imported_attempt_usage(attempt_id,run_id,source_id,source_attempt_id,status,input_tokens,output_tokens,total_tokens,payload,projection) VALUES('unknown','delete','import','old','failed',2,NULL,NULL,'{"source":"private import"}',?1)"#,""),[serde_json::to_string(&unknown_cost).unwrap()]).unwrap();
    }
    let before = h.budget_group("shared").unwrap().usage;
    let cost_before = {
        let db = h.inner.store.reader().unwrap();
        costs::summary(&db, crate::usage_scope::UsageScope::Group, "shared").unwrap()
    };
    assert!(cost_before.currencies[0].known_estimate > 0.0);
    assert_eq!(before.known_total_tokens, 12);
    assert_eq!(before.total_tokens, None);
    assert_eq!(before.known_cache_read_tokens, Some(4));
    assert_eq!(before.cache_read_unknown_attempt_count, Some(1));
    assert_eq!(before.known_cache_write_tokens, None);
    assert_eq!(before.cache_write_unknown_attempt_count, Some(2));
    let result = h
        .purge_runs("purge", &scope(), &["delete".into()], None)
        .unwrap();
    assert_eq!(result.status, RunPurgeStatus::Completed);
    assert!(h.get_run("delete").is_err());
    assert!(h.get_run("keep").is_ok());
    assert_eq!(h.budget_group("shared").unwrap().usage, before);
    assert_eq!(
        costs::summary(&h.inner.store.reader().unwrap(), crate::usage_scope::UsageScope::Group, "shared").unwrap(),
        cost_before
    );
    assert_eq!(
        h.purge_runs("purge", &scope(), &["delete".into()], None)
            .unwrap(),
        result
    );
    assert!(h.submit_run(deleted.clone()).is_err());
    {
        let db = h.inner.store.reader().unwrap();
        for table in [
            "run_contexts",
            "run_messages",
            "events",
            "turns",
            "model_attempts",
            "attempt_usage",
            "attempt_costs",
            "imported_attempt_usage",
        ] {
            let sql = if table == "model_attempts" {
                format!("SELECT COUNT(*) FROM {table}")
            } else {
                format!("SELECT COUNT(*) FROM {table} WHERE run_id='delete'")
            };
            let count: i64 = db
                .query_row(Sql::new("empty deleted domain rows", &sql, ""), [], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(count, 0, "{table}");
        }
        let leftovers:i64=db.query_row(Sql::new("old command content","SELECT COUNT(*) FROM command_receipts WHERE instr(snapshot,'private')>0 OR instr(request,'private')>0",""),[],|r|r.get(0)).unwrap();
        assert_eq!(leftovers, 0);
    }
    drop(h);
    let h = Harness::open(tmp.path().join("harness.sqlite"), executor).unwrap();
    assert_eq!(h.budget_group("shared").unwrap().usage, before);
    assert_eq!(
        costs::summary(&h.inner.store.reader().unwrap(), crate::usage_scope::UsageScope::Group, "shared").unwrap(),
        cost_before
    );
    assert_eq!(
        h.purge_runs("purge", &scope(), &["delete".into()], None)
            .unwrap(),
        result
    );
    assert!(h.submit_run(deleted).is_err());
}

#[test]
fn preview_is_read_only_session_union_is_exact_and_purge_blocks_late_creates() {
    let (_tmp, executor, h) = fixture();
    for (id, session) in [("main", "one"), ("child", "one"), ("other", "two")] {
        h.submit_run(spec(executor.workspace().root(), id, session))
            .unwrap();
    }
    let mut alien = spec(executor.workspace().root(), "alien", "one");
    alien.scope.project_id = Some("different".into());
    h.submit_run(alien).unwrap();
    let before = h.get_run("main").unwrap();
    let view = h
        .preview_run_purge(&scope(), &["missing".into()], Some("one"))
        .unwrap();
    assert_eq!(view.run_ids, vec!["child", "main", "missing"]);
    assert_eq!(view.missing_run_ids, vec!["missing"]);
    assert_eq!(h.get_run("main").unwrap(), before);
    assert!(h
        .purge_runs("wrong", &scope(), &["main".into(), "alien".into()], None)
        .is_err());
    assert_eq!(h.get_run("main").unwrap(), before);
    let result = h
        .purge_runs("session-purge", &scope(), &[], Some("one"))
        .unwrap();
    assert_eq!(result.status, RunPurgeStatus::Completed);
    assert!(h.get_run("child").is_err());
    assert!(h.get_run("alien").is_ok());
    assert!(h.get_run("other").is_ok());
    assert!(h
        .submit_run(spec(executor.workspace().root(), "late", "one"))
        .is_err());
    assert!(h
        .purge_runs("session-purge", &scope(), &["other".into()], Some("one"))
        .is_err());
}

#[cfg(unix)]
#[test]
fn live_execution_is_cancelled_before_its_private_records_are_removed() {
    let (tmp, executor, h) = fixture();
    h.submit_run(spec(executor.workspace().root(), "run", "one"))
        .unwrap();
    let request = ExecutionRequest {
        execution_id: "process".into(),
        run_id: Some("run".into()),
        command: vec![
            "/bin/sh".into(),
            "-c".into(),
            "printf owned; sleep 30".into(),
        ],
        cwd: ".".into(),
        ..Default::default()
    };
    h.prepare_owned_execution(request, None)
        .unwrap()
        .launch()
        .unwrap();
    let preview = h
        .preview_run_purge(&scope(), &["run".into()], None)
        .unwrap();
    assert_eq!(preview.pending_executions, vec!["process"]);
    let first = h
        .purge_runs("kill-and-clean", &scope(), &["run".into()], None)
        .unwrap();
    if first.status == RunPurgeStatus::Pending {
        assert!(h.get_run("run").is_ok());
    }
    let started = Instant::now();
    loop {
        let result = h
            .purge_runs("kill-and-clean", &scope(), &["run".into()], None)
            .unwrap();
        if result.status == RunPurgeStatus::Completed {
            break;
        }
        assert!(started.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!tmp.path().join("execution/executions/process").exists());
    assert!(executor
        .all_owned_execution_ids(&["run".into()])
        .unwrap()
        .is_empty());
    assert!(h.get_run("run").is_err());
}

#[cfg(unix)]
#[test]
fn unknown_native_outcome_is_retained_instead_of_claiming_purge_complete() {
    let (tmp, executor, h) = fixture();
    h.submit_run(spec(executor.workspace().root(), "unknown-run", "one"))
        .unwrap();
    let request = ExecutionRequest {
        execution_id: "lost".into(),
        run_id: Some("unknown-run".into()),
        command: vec!["/bin/sh".into(), "-c".into(), "touch duplicate".into()],
        cwd: ".".into(),
        ..Default::default()
    };
    let dir = tmp.path().join("execution/executions/lost");
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(
        dir.join("request.json"),
        serde_json::to_vec(&request).unwrap(),
    )
    .unwrap();
    std::fs::write(
        dir.join("receipt.json"),
        serde_json::to_vec(&ExecutionReceipt {
            execution_id: "lost".into(),
            run_id: Some("unknown-run".into()),
            status: ExecutionStatus::Unknown,
            ..Default::default()
        })
        .unwrap(),
    )
    .unwrap();
    let db =
        rusqlite::Connection::open(tmp.path().join("execution/execution-index.sqlite3")).unwrap();
    db.execute(
        "INSERT INTO execution_order(id,run_id) VALUES('lost','unknown-run')",
        [],
    )
    .unwrap();
    drop(db);
    let result = h.purge_runs("uncertain-delete", &scope(), &["unknown-run".into()], None);
    assert!(matches!(result, Err(HarnessError::Execution(_))));
    assert!(dir.join("request.json").exists());
    assert!(h.get_run("unknown-run").is_ok());
    assert!(!executor.workspace().root().join("duplicate").exists());
}

#[cfg(unix)]
#[path = "../../../storage/tests/support/postgres.rs"]
mod postgres;

#[cfg(unix)]
#[test]
fn postgres_purge_and_offline_transfer_preserve_retired_usage() {
    if std::env::var_os("AROS_TEST_PG_BIN").is_none() {
        return;
    }
    use aros_storage::{BackendConfig, PostgresConfig, StoreConfig, TlsMode};
    let pg = postgres::Pg::launch();
    std::env::set_var(
        "AROS_NATIVE_PURGE_PG",
        format!(
            "host=localhost port={} user=aros_fixture dbname=postgres",
            pg.port
        ),
    );
    let config = StoreConfig {
        namespace: "purge_test".into(),
        backend: BackendConfig::Postgres(PostgresConfig {
            connection_ref: "AROS_NATIVE_PURGE_PG".into(),
            tls_mode: TlsMode::VerifyFull,
            tls_ca_file: Some(pg.directory.path().join("server.crt")),
            connect_timeout_ms: 2000,
            operation_timeout_ms: 3000,
        }),
    };
    let (tmp, executor, h) = fixture();
    h.write_budget_group(
        "shared",
        BudgetGroupWrite {
            command_id: "group".into(),
            scope: scope(),
            max_total_tokens: Some(10),
            ..Default::default()
        },
    )
    .unwrap();
    let mut run = spec(executor.workspace().root(), "original", "session");
    run.budget_group_id = Some("shared".into());
    h.submit_run(run).unwrap();
    {
        let db = h.inner.store.connection.lock().unwrap();
        let cost = AttemptCost { attempt_id: "a".into(), ..Default::default() };
        db.execute(
            Sql::new(
                "fixture imported consumption",
                "INSERT INTO imported_attempt_usage(attempt_id,run_id,source_id,source_attempt_id,status,input_tokens,output_tokens,total_tokens,payload,projection) VALUES('a','original','source','a','completed',7,3,10,'{}',?1)",
                "",
            ),
            [serde_json::to_string(&cost).unwrap()],
        ).unwrap();
    }
    let before = h.budget_group("shared").unwrap().usage;
    h.purge_runs("first", &scope(), &[], Some("session"))
        .unwrap();
    drop(h);
    Harness::migrate_sqlite_to_postgres(tmp.path().join("harness.sqlite"), &executor, &config)
        .unwrap();
    let h = Harness::open_with_storage(
        tmp.path().join("harness.sqlite"),
        executor.clone(),
        crate::HarnessOptions::default(),
        config,
    )
    .unwrap();
    assert_eq!(h.budget_group("shared").unwrap().usage, before);
    let mut child = spec(executor.workspace().root(), "pg-child", "next");
    child.budget_group_id = Some("shared".into());
    h.submit_run(child).unwrap();
    assert_eq!(
        h.preview_run_purge(&scope(), &[], Some("next"))
            .unwrap()
            .run_ids,
        vec!["pg-child"]
    );
    assert_eq!(
        h.purge_runs("pg-delete", &scope(), &[], Some("next"))
            .unwrap()
            .status,
        RunPurgeStatus::Completed
    );
    assert!(h.get_run("pg-child").is_err());
    assert_eq!(h.budget_group("shared").unwrap().usage, before);
}

#[test]
fn purge_removes_private_job_bodies_but_replays_prior_controls_without_new_targets() {
    let (_tmp, executor, h) = fixture();
    for id in ["delete", "keep"] {
        h.submit_run(spec(executor.workspace().root(), id, "one"))
            .unwrap();
    }
    let control = JobControlRequest {
        scope: scope(),
        session_id: "one".into(),
        action: JobControlAction::Pause,
        command_id: "prior-control".into(),
        ..Default::default()
    };
    let page = JobPage {
        items: ["delete", "keep"]
            .into_iter()
            .map(|run| JobState {
                execution_id: format!("job-{run}"),
                origin_run_id: run.into(),
                delivery: Some(JobResult {
                    origin_run_id: run.into(),
                    stdout: OutputChunk {
                        data: format!("private-{run}").into_bytes(),
                        ..Default::default()
                    },
                    ..Default::default()
                }),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    };
    {
        let db = h.inner.store.connection.lock().unwrap();
        db.execute(store::queries::INSERT_JOB_COMMAND,params!["prior-control",json!({"op":"control_jobs","request":control,"sequence":1,"execution_ids":["job-delete","job-keep"]}).to_string(),serde_json::to_string(&page).unwrap(),
            store::content_index::job_command(&serde_json::to_value(&page).unwrap())]).unwrap();
    }
    h.purge_runs("delete-one", &scope(), &["delete".into()], None)
        .unwrap();
    let replay = h.control_jobs(control).unwrap();
    assert_eq!(replay.items.len(), 1);
    assert_eq!(replay.items[0].origin_run_id, "keep");
    let db = h.inner.store.reader().unwrap();
    let (request, response): (String, String) = db
        .query_row(store::queries::JOB_COMMAND, ["prior-control"], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert!(!response.contains("job-delete"));
    assert_eq!(
        replay.items[0].delivery.as_ref().unwrap().stdout.data,
        b"private-keep"
    );
    assert_eq!(
        serde_json::from_str::<Value>(&request).unwrap()["execution_ids"],
        json!(["job-keep"])
    );
}
