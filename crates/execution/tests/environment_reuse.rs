#![cfg(unix)]
#[path = "support/python_environment.rs"]
mod fixture;
use aros_execution::{EnvironmentConfigExt, ExecutorOptions, LocalExecutor};
use aros_protocol::{ExecutionRequest, ExecutionStatus, OutputStream};
use fixture::probes;
use std::{
    fs,
    time::{Duration, Instant},
};

fn execute(
    executor: &LocalExecutor,
    reference: &aros_protocol::ExecutionEnvironmentRef,
    id: &str,
) -> aros_protocol::ExecutionReceipt {
    execute_command(executor, reference, id, vec!["/bin/true".into()])
}

fn execute_command(
    executor: &LocalExecutor,
    reference: &aros_protocol::ExecutionEnvironmentRef,
    id: &str,
    command: Vec<String>,
) -> aros_protocol::ExecutionReceipt {
    executor
        .start_background(ExecutionRequest {
            execution_id: id.into(),
            command,
            environment_ref: Some(reference.clone()),
            ..Default::default()
        })
        .unwrap();
    executor.wait(id, Duration::from_secs(15)).unwrap()
}

#[test]
fn detached_supervisors_reuse_validation_and_explicit_verification_refreshes_it() {
    let temp = tempfile::tempdir().unwrap();
    let f = fixture::PythonFixture::create(temp.path(), "local");
    let counter = fixture::count_probes(&f.python, temp.path());
    let state = temp.path().join("state");
    let work = temp.path().join("work");
    let options = ExecutorOptions {
        background_supervisor: Some(env!("CARGO_BIN_EXE_aros-execution-supervisor").into()),
        environments: vec![f.definition.clone()],
        ..Default::default()
    };
    let reference = f.definition.reference().unwrap();
    let executor = LocalExecutor::open_with_options(&work, &state, options.clone()).unwrap();
    executor
        .start_background(ExecutionRequest {
            execution_id: "concurrent-cold".into(),
            command: vec!["/bin/true".into()],
            environment_ref: Some(reference.clone()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(
        execute(&executor, &reference, "cold").status,
        ExecutionStatus::Completed
    );
    assert_eq!(
        executor
            .wait("concurrent-cold", Duration::from_secs(15))
            .unwrap()
            .status,
        ExecutionStatus::Completed
    );
    assert_eq!(probes(&counter), 1);
    f.check_probe_home(executor.workspace().root());
    drop(executor);
    let executor = LocalExecutor::open_with_options(&work, &state, options).unwrap();
    assert_eq!(
        execute(&executor, &reference, "warm-reopened").status,
        ExecutionStatus::Completed
    );
    assert_eq!(
        probes(&counter),
        1,
        "a separate supervisor must reuse the installation"
    );
    assert!(executor.execution_environments().unwrap()[0].available);
    assert_eq!(
        probes(&counter),
        1,
        "ordinary discovery must reuse validation"
    );
    assert!(executor.enable_environment(&reference).unwrap().available);
    assert_eq!(
        probes(&counter),
        2,
        "enabling a version must run complete verification"
    );
    assert_eq!(
        execute(&executor, &reference, "after-verify").status,
        ExecutionStatus::Completed
    );
    assert_eq!(probes(&counter), 2);
    // The derived observation can be discarded or corrupted without changing
    // registry identity, availability, or any existing execution receipt.
    let cache = state
        .join("environment-validation")
        .join(format!("{}.json", reference.manifest_sha256));
    fs::write(&cache, b"incomplete cache").unwrap();
    assert_eq!(
        execute(&executor, &reference, "after-cache-loss").status,
        ExecutionStatus::Completed
    );
    assert_eq!(probes(&counter), 3);
    assert_eq!(
        executor
            .receipt("cold")
            .unwrap()
            .unwrap()
            .environment
            .unwrap()
            .reference,
        reference
    );
}

#[test]
fn changed_material_identity_cfg_and_symlink_invalidate_warm_python() {
    let temp = tempfile::tempdir().unwrap();
    let f = fixture::PythonFixture::create(temp.path(), "local");
    let counter = fixture::count_probes(&f.python, temp.path());
    let executor = LocalExecutor::open_with_options(
        temp.path().join("work"),
        temp.path().join("state"),
        ExecutorOptions {
            background_supervisor: Some(env!("CARGO_BIN_EXE_aros-execution-supervisor").into()),
            environments: vec![f.definition.clone()],
            ..Default::default()
        },
    )
    .unwrap();
    let reference = f.definition.reference().unwrap();
    assert!(executor.execution_environments().unwrap()[0].available);
    assert_eq!(probes(&counter), 1);
    assert_eq!(
        execute(&executor, &reference, "original").status,
        ExecutionStatus::Completed
    );
    assert_eq!(probes(&counter), 1);

    // A new interpreter target with identical bytes still needs a new probe.
    let original = fs::canonicalize(&f.python).unwrap();
    let copied_runtime = temp.path().join("copied-runtime");
    fs::create_dir_all(copied_runtime.join("bin")).unwrap();
    let libraries = original.parent().unwrap().parent().unwrap().join("lib");
    if libraries.is_dir() {
        std::os::unix::fs::symlink(libraries, copied_runtime.join("lib")).unwrap();
    }
    let copy = copied_runtime.join("bin/python");
    fs::copy(&f.python, &copy).unwrap();
    fs::remove_file(&f.python).unwrap();
    std::os::unix::fs::symlink(&copy, &f.python).unwrap();
    let retargeted = execute(&executor, &reference, "new-target");
    assert_eq!(
        retargeted.status,
        ExecutionStatus::Completed,
        "{retargeted:?}"
    );
    assert_eq!(probes(&counter), 2);

    assert!(executor.execution_environments().unwrap()[0].available);
    let marker = executor.workspace().root().join("requested-command");
    let run_with_prefix = |id: &str| {
        execute_command(
            &executor,
            &reference,
            id,
            vec!["touch".into(), "requested-command".into()],
        )
    };
    let cfg = f.extension.join("pyvenv.cfg");
    let original_cfg = fs::read(&cfg).unwrap();
    fs::remove_file(&cfg).unwrap();
    let lost = run_with_prefix("lost-prefix");
    assert_eq!(lost.status, ExecutionStatus::Failed, "{lost:?}");
    assert!(!marker.exists());
    let stderr = executor
        .read_output("lost-prefix", OutputStream::Stderr, 0, 4096)
        .unwrap();
    assert!(String::from_utf8_lossy(&stderr.data).contains("declared environment"));
    fs::write(&cfg, original_cfg).unwrap();
    assert_eq!(
        run_with_prefix("restored-prefix").status,
        ExecutionStatus::Completed
    );
    assert!(marker.is_file());
    assert!(executor.execution_environments().unwrap()[0].available);
    let after_restore = probes(&counter);

    // Same size and restored mtime must not conceal a changed dependency lock.
    let metadata = fs::metadata(&f.lock).unwrap();
    let mut changed = fs::read(&f.lock).unwrap();
    changed[0] = b'!';
    fs::write(&f.lock, changed).unwrap();
    fs::File::options()
        .write(true)
        .open(&f.lock)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(metadata.modified().unwrap()))
        .unwrap();
    let stale = execute(&executor, &reference, "changed-lock");
    assert_eq!(stale.status, ExecutionStatus::Failed, "{stale:?}");
    assert!(stale.started_at.is_none());
    assert!(stale.error.unwrap().contains("digest changed"));
    assert_eq!(
        probes(&counter),
        after_restore,
        "invalid lock fails before the probe and requested command"
    );
}

#[test]
fn listing_does_not_reuse_unconfined_activation_as_workspace_verification() {
    let temp = tempfile::tempdir().unwrap();
    let work = temp.path().join("work");
    fs::create_dir(&work).unwrap();
    let f = fixture::PythonFixture::create(&work, "local");
    let executor = LocalExecutor::open_with_options(
        &work,
        temp.path().join("state"),
        ExecutorOptions {
            background_supervisor: Some(env!("CARGO_BIN_EXE_aros-execution-supervisor").into()),
            ..Default::default()
        },
    )
    .unwrap();
    let reference = executor
        .register_environment(f.definition)
        .unwrap()
        .reference;
    let relocated = temp.path().join("relocated-extension");
    fs::rename(&f.extension, &relocated).unwrap();
    std::os::unix::fs::symlink(&relocated, &f.extension).unwrap();
    // An admitted execution validates its saved materials without granting a
    // new public registration. That weaker observation cannot authorize listing.
    assert_eq!(
        execute(&executor, &reference, "relocated-execution").status,
        ExecutionStatus::Completed
    );
    let listed = executor.execution_environments().unwrap();
    assert!(!listed[0].available);
    assert!(listed[0]
        .detail
        .as_deref()
        .unwrap()
        .contains("remain in the user workspace"));
}

#[test]
#[ignore = "small actual detached-launch timing sample; run explicitly"]
fn repeated_environment_activation_measurement() {
    let temp = tempfile::tempdir().unwrap();
    let f = fixture::PythonFixture::create(temp.path(), "local");
    let counter = fixture::count_probes(&f.python, temp.path());
    let executor = LocalExecutor::open_with_options(
        temp.path().join("work"),
        temp.path().join("state"),
        ExecutorOptions {
            background_supervisor: Some(env!("CARGO_BIN_EXE_aros-execution-supervisor").into()),
            environments: vec![f.definition.clone()],
            ..Default::default()
        },
    )
    .unwrap();
    let reference = f.definition.reference().unwrap();
    let mut elapsed = Vec::new();
    for index in 0..8 {
        let start = Instant::now();
        let receipt = execute(&executor, &reference, &format!("measured-{index}"));
        elapsed.push(start.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(receipt.status, ExecutionStatus::Completed, "{receipt:?}");
    }
    eprintln!("ACTIVATION_SAMPLE root={} probes={} interpreter_bytes={} lock_bytes={} detached_ms={elapsed:?}", temp.path().display(), probes(&counter), fs::metadata(&f.python).unwrap().len(), fs::metadata(&f.lock).unwrap().len());
}
