use std::sync::Arc;

use aros_execution::LocalExecutor;
use aros_harness::Harness;
use aros_protocol::*;

#[test]
fn resuming_after_restart_keeps_an_observers_own_pause() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let path = temp.path().join("runs.sqlite");
    let executor =
        Arc::new(LocalExecutor::open(&workspace, temp.path().join("execution")).unwrap());
    let open = || Harness::open(&path, executor.clone()).unwrap();
    let scope = Scope {
        user_id: "user".into(),
        workspace_id: "workspace".into(),
        ..Default::default()
    };
    let control = |id: &str, action| RunDomainControlRequest {
        command_id: id.into(),
        scope: scope.clone(),
        session_id: "study".into(),
        action,
        expected_revision: None,
    };
    let run = |id: &str, kind, follow| RunSpec {
        run_id: id.into(),
        scope: scope.clone(),
        domain: DomainRef {
            kind,
            id: id.into(),
            session_id: Some("study".into()),
            follow_session_control: follow,
            ..Default::default()
        },
        model: ModelConfig {
            base_url: "http://127.0.0.1:9/v1".into(),
            model: "unused".into(),
            ..Default::default()
        },
        messages: vec![Message::text("goal", MessageRole::User, "Track results.")],
        workspace_root: workspace.to_string_lossy().into(),
        ..Default::default()
    };

    let harness = open();
    for id in ["prior", "automatic"] {
        harness
            .submit_run(run(id, DomainKind::Observer, Some(true)))
            .unwrap();
    }
    let prior = harness.pause("prior").unwrap();
    harness
        .control_domain(control("pause", RunDomainAction::Pause))
        .unwrap();
    drop(harness);

    let harness = open();
    let observed = harness.run_control_state("automatic").unwrap();
    assert_eq!(observed.status, RunStatus::Paused);
    assert_eq!(observed.waiting_reason.as_deref(), Some("domain_pause"));
    let manual = harness
        .submit_run(run("manual", DomainKind::Observer, None))
        .unwrap();
    assert_eq!(manual.status, RunStatus::Ready);
    let research = harness
        .submit_run(run("task", DomainKind::ResearchTask, Some(false)))
        .unwrap();
    assert_eq!(research.status, RunStatus::Paused);

    harness
        .control_domain(control("resume", RunDomainAction::Resume))
        .unwrap();
    for id in ["automatic", "task"] {
        assert_eq!(
            harness.run_control_state(id).unwrap().status,
            RunStatus::Ready
        );
    }
    assert_eq!(harness.get_run("prior").unwrap(), prior);
    assert_eq!(harness.get_run("manual").unwrap(), manual);
}
