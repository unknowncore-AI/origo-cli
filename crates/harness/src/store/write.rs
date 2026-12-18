#[cfg(test)]
mod tests {
    use crate::{model::ModelReply, Harness};
    use aros_execution::LocalExecutor;
    use aros_protocol::*;
    use serde_json::json;
    use std::sync::Arc;

    #[test]
    fn replayed_reply_keeps_interruption_and_stable_turn_progress() {
        for limited in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let executor = Arc::new(
                LocalExecutor::open(temp.path().join("workspace"), temp.path().join("execution"))
                    .unwrap(),
            );
            let database = temp.path().join("harness.sqlite");
            let harness = Harness::open(&database, executor.clone()).unwrap();
            harness
                .submit_run(RunSpec {
                    run_id: "receipt".into(),
                    scope: Scope {
                        user_id: "fixture".into(),
                        workspace_id: "fixture".into(),
                        ..Default::default()
                    },
                    model: ModelConfig {
                        model: "not-called".into(),
                        base_url: "http://127.0.0.1:9".into(),
                        ..Default::default()
                    },
                    messages: vec![Message::text("goal", MessageRole::User, "Research")],
                    workspace_root: executor.workspace().root().to_string_lossy().into(),
                    ..Default::default()
                })
                .unwrap();
            harness
                .inner
                .store
                .mutate_state("receipt", |_, state| {
                    state.status = RunStatus::Running;
                    Ok(())
                })
                .unwrap();
            let before = harness.get_run("receipt").unwrap();
            let (turn, attempt) = harness
                .begin_attempt(
                    "receipt",
                    before.revision,
                    None,
                    &json!({}),
                    &before.spec.model,
                )
                .unwrap()
                .unwrap();
            harness
                .interrupt_model_attempt(
                    "receipt",
                    &attempt,
                    ControlRequest {
                        command_id: "late-interrupt".into(),
                        expected_revision: None,
                    },
                )
                .unwrap();
            let reply = |message_id: &str| {
                let mut message =
                    Message::text(message_id, MessageRole::Assistant, "Authored research");
                if !limited {
                    message.tool_calls.push(ToolCall {
                        tool_call_id: format!("{message_id}-tool"),
                        name: "write_file".into(),
                        arguments: json!({"path":"result.txt","content":"once"}),
                        ..Default::default()
                    });
                }
                ModelReply {
                    raw: json!({"fixture":"accepted"}),
                    message,
                    usage: Usage {
                        input_tokens: Some(2),
                        output_tokens: Some(1),
                        total_tokens: Some(3),
                    },
                    finish_reason: if limited {
                        "output_limit"
                    } else {
                        "tool_calls"
                    }
                    .into(),
                }
            };
            let poisoned = harness.clone();
            assert!(std::thread::spawn(move || {
                let _held = poisoned.inner.store.run_notifications.lock().unwrap();
                panic!("fixture notification failure");
            }).join().is_err());
            assert_eq!(
                harness
                    .commit_reply("receipt", &turn, &attempt, &reply("first-parse"))
                    .unwrap(),
                limited
            );
            harness.inner.store.run_notifications.clear_poison();
            let saved = harness.get_run("receipt").unwrap();
            assert_eq!(saved.status, RunStatus::Paused);
            assert_eq!(
                saved.error.as_ref().unwrap().details["attempt_status"],
                "completed"
            );
            assert_eq!(
                harness
                    .commit_reply("receipt", &turn, &attempt, &reply("reparsed"))
                    .unwrap(),
                limited
            );
            let replayed = harness.get_run("receipt").unwrap();
            assert_eq!(replayed, saved);
            let db = rusqlite::Connection::open(database).unwrap();
            let calls: u64 = db
                .query_row("SELECT COUNT(*) FROM tool_calls", [], |row| row.get(0))
                .unwrap();
            assert_eq!(calls, if limited { 0 } else { 1 });
            let usage: (u64, u64) = db
                .query_row(
                    "SELECT COUNT(*),SUM(total_tokens) FROM attempt_usage",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            assert_eq!(usage, (1, 3));
        }
    }
}
