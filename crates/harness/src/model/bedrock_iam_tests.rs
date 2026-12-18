//! Run the SDK default chain in child processes with an empty environment and
//! explicit temporary files. Neither the developer's AWS files nor metadata
//! services are consulted. The peer independently recomputes every signature.
use super::*;
use std::{
    io::{BufRead, BufReader},
    path::Path,
    process::{Child, Command, Stdio},
};

#[test]
fn iam_is_explicit_and_rejects_conflicting_bearer_configuration() {
    let mut model = spec("bedrock_converse", "https://runtime.example".into()).model;
    model.provider_options.insert("auth".into(), json!("iam"));
    model
        .provider_options
        .insert("region".into(), json!("us-west-2"));
    ModelClient::check_configuration(&model).unwrap();
    for key in ["aws_profile", "region", "aws_credentials_timeout_ms"] {
        let mut invalid = model.clone();
        invalid.provider_options.insert(key.into(), json!(false));
        assert!(ModelClient::check_configuration(&invalid).is_err());
    }
    for key in ["token_command", "api_key_header"] {
        let mut invalid = model.clone();
        invalid
            .provider_options
            .insert(key.into(), json!("ignored"));
        assert!(ModelClient::check_configuration(&invalid).is_err());
    }
    model.credential_ref = Some("connection:fixture".into());
    assert!(ModelClient::check_configuration(&model).is_err());
    model.credential_ref = None;
    model.provider = "vertex_gemini".into();
    assert!(ModelClient::check_configuration(&model).is_err());
}

struct Peer {
    child: Child,
    info: Value,
}
impl Peer {
    fn start(root: &Path, region: &str, short: bool, delay: bool, rejected: bool) -> Self {
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/bedrock_iam.py");
        let mut command = Command::new("python3");
        command
            .arg("-u")
            .arg(script)
            .arg("--state")
            .arg(root)
            .arg("--region")
            .arg(region);
        if short {
            command.arg("--short-first");
        }
        if delay {
            command.args(["--delay", "0.2"]);
        }
        if rejected {
            command.arg("--reject-first");
        }
        let mut child = command
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        Self {
            child,
            info: serde_json::from_str(&line).expect("fixture did not start"),
        }
    }
}
impl Drop for Peer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[tokio::test]
async fn iam_default_chain_signs_streams_profiles_roles_and_refreshes_before_expiry() {
    for mode in [
        "env", "profile", "role", "refresh", "rejected", "missing", "timeout",
    ] {
        let root = tempfile::tempdir().unwrap();
        let region = if mode == "env" {
            "eu-central-1"
        } else {
            "us-west-2"
        };
        let peer = Peer::start(
            root.path(),
            region,
            mode == "refresh",
            mode == "timeout",
            mode == "rejected",
        );
        let config = root.path().join("config");
        let credentials = root.path().join("credentials");
        std::fs::write(&config,"[profile fixture]\nregion = us-west-2\n[profile role]\nregion = us-west-2\nrole_arn = arn:aws:iam::111111111111:role/fixture\nsource_profile = fixture\nrole_session_name = fixture\n").unwrap();
        std::fs::write(&credentials,if mode=="missing"{""}else{"[fixture]\naws_access_key_id = fixture-profile\naws_secret_access_key = fixture-secret\naws_session_token = fixture-profile-session\n"}).unwrap();
        let mut command = tokio::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "model::tests::bedrock_iam_tests::iam_fixture_child",
                "--nocapture",
            ])
            .env_clear()
            .env("AWS_CONFIG_FILE", &config)
            .env("AWS_SHARED_CREDENTIALS_FILE", &credentials)
            .env("AWS_EC2_METADATA_DISABLED", "true")
            .env("AWS_MAX_ATTEMPTS", "1")
            .env("AWS_ENDPOINT_URL_STS", peer.info["sts"].as_str().unwrap())
            .env("AROS_IAM_FIXTURE_ROOT", root.path())
            .env("AROS_IAM_FIXTURE_BASE", peer.info["base"].as_str().unwrap())
            .env("AROS_IAM_FIXTURE_MODE", mode)
            .kill_on_drop(true);
        if mode == "env" {
            command
                .env("AWS_ACCESS_KEY_ID", "fixture-env")
                .env("AWS_SECRET_ACCESS_KEY", "fixture-secret")
                .env("AWS_SESSION_TOKEN", "fixture-env-session")
                .env("AWS_REGION", "eu-central-1");
        }
        // No real key, HOME override, inherited credential process, proxy or
        // container-credential endpoint can escape into this child.
        let output = tokio::time::timeout(Duration::from_secs(25), command.output())
            .await
            .unwrap()
            .unwrap();
        assert!(
            output.status.success(),
            "{mode}: {}\n{}\nfixture: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
            std::fs::read_to_string(root.path().join("state.json")).unwrap()
        );
        let state: Value =
            serde_json::from_slice(&std::fs::read(root.path().join("state.json")).unwrap())
                .unwrap();
        assert_eq!(state["errors"], json!([]), "{mode}: {state}");
        let expected = if matches!(mode, "missing" | "timeout") {
            0
        } else {
            2
        };
        assert_eq!(
            state["calls"].as_array().unwrap().len(),
            expected,
            "{mode}: {state}"
        );
        if mode == "role" {
            assert_eq!(state["roles"], 1);
            assert_eq!(state["calls"][1]["access"], "fixture-role-1");
        }
        if matches!(mode, "refresh" | "rejected") {
            assert_eq!(state["roles"], 2);
            assert_eq!(state["calls"][1]["access"], "fixture-role-2");
        }
        if mode == "env" {
            assert_eq!(state["calls"][0]["access"], "fixture-env");
        }
        if mode == "profile" {
            assert_eq!(state["calls"][0]["access"], "fixture-profile");
        }
    }
}

#[tokio::test]
async fn iam_fixture_child() {
    let Ok(mode) = std::env::var("AROS_IAM_FIXTURE_MODE") else {
        return;
    };
    let root = std::path::PathBuf::from(std::env::var_os("AROS_IAM_FIXTURE_ROOT").unwrap());
    let mut spec = spec(
        "bedrock_converse",
        std::env::var("AROS_IAM_FIXTURE_BASE").unwrap(),
    );
    spec.model.model = "arn:aws:bedrock:us-west-2:111111111111:inference-profile/fixture".into();
    spec.model
        .provider_options
        .insert("auth".into(), json!("iam"));
    if mode != "env" {
        spec.model.provider_options.insert(
            "aws_profile".into(),
            json!(
                if matches!(mode.as_str(), "role" | "refresh" | "timeout" | "rejected") {
                    "role"
                } else {
                    "fixture"
                }
            ),
        );
    }
    if mode == "timeout" {
        spec.model
            .provider_options
            .insert("aws_credentials_timeout_ms".into(), json!(80));
    }
    if mode == "missing" {
        spec.model
            .provider_options
            .insert("region".into(), json!("us-west-2"));
    }
    if matches!(mode.as_str(), "missing" | "timeout") {
        let error = ModelClient::new()
            .unwrap()
            .complete(
                &spec.model,
                &ModelClient::request_body(&spec, &spec.messages).unwrap(),
            )
            .await
            .err()
            .unwrap();
        let text = error.to_string();
        assert!(!text.contains("fixture-secret"));
        assert!(
            text.contains(if mode == "timeout" {
                "timed out"
            } else {
                "could not be resolved"
            }),
            "{text}"
        );
        return;
    }
    if mode == "rejected" {
        let client = ModelClient::new().unwrap();
        let body = ModelClient::request_body(&spec, &spec.messages).unwrap();
        assert!(client
            .complete_stream(&spec.model, &body, Arc::new(|_| {}))
            .await
            .is_err());
        let reply = client
            .complete_stream(&spec.model, &body, Arc::new(|_| {}))
            .await
            .unwrap();
        assert_eq!(reply.message.tool_calls.len(), 1);
        assert_eq!(
            ModelClient::usage("bedrock_converse", &reply.raw).total_tokens,
            Some(5)
        );
        return;
    }
    let executor = Arc::new(
        aros_execution::LocalExecutor::open(root.join("workspace"), root.join("execution"))
            .unwrap(),
    );
    let database = root.join("harness.sqlite");
    let harness = crate::Harness::open(&database, executor.clone()).unwrap();
    spec.run_id = "iam".into();
    spec.scope = aros_protocol::Scope {
        user_id: "fixture".into(),
        workspace_id: "workspace".into(),
        ..Default::default()
    };
    spec.workspace_root = executor.workspace().root().to_string_lossy().into();
    spec.tools = crate::builtin_tools();
    harness.submit_run(spec).unwrap();
    let done = harness.drive("iam").await.unwrap();
    assert_eq!(
        done.status,
        aros_protocol::RunStatus::Completed,
        "{:?}",
        done.error
    );
    assert_eq!(done.turn_count, 2);
    assert_eq!(
        std::fs::read_to_string(executor.workspace().root().join("iam-result.txt")).unwrap(),
        "IAM tool completed"
    );
    let events = harness.read_events("iam", 0, 1000).unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|event| event.kind == aros_protocol::RunEventKind::ToolCompleted)
            .count(),
        1
    );
    let connection = rusqlite::Connection::open(database).unwrap();
    let mut query = connection
        .prepare("SELECT a.request,u.total_tokens FROM model_attempts a JOIN attempt_usage u ON u.attempt_id=a.attempt_id ORDER BY a.rowid")
        .unwrap();
    let attempts = query
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, u64>(1)?))
        })
        .unwrap()
        .collect::<std::result::Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(attempts.len(), 2);
    for (request, usage) in attempts {
        assert!(
            !request.contains("fixture-secret")
                && !request.contains("fixture-role-secret")
                && !request.contains("session-token")
                && !request.contains("AWS4-HMAC")
        );
        assert_eq!(usage, 5);
    }
    harness.shutdown().await.unwrap();
}
