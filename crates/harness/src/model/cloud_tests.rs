//! Protocol fixtures exercise cloud routes through the same real transport and
//! Harness tool loop as the existing five wire-protocol families.
use super::super::{catalog_endpoint, cloud_credentials, endpoint, reported_usage, Provider};
use super::*;

#[test]
fn cloud_endpoints_select_deployment_project_and_explicit_api_version() {
    let mut azure = spec("azure_openai", "https://resource.openai.azure.com".into()).model;
    azure.model = "my-deployment".into();
    assert_eq!(
        endpoint(&azure, Provider::OpenAi, true).unwrap().as_str(),
        "https://resource.openai.azure.com/openai/v1/chat/completions"
    );
    azure
        .provider_options
        .insert("api_version".into(), json!("preview"));
    assert_eq!(
        endpoint(&azure, Provider::OpenAi, false).unwrap().query(),
        Some("api-version=preview")
    );
    azure.provider = "azure_responses".into();
    azure.base_url =
        "https://resource.services.ai.azure.com/api/projects/research/openai/v1/responses".into();
    assert_eq!(
        endpoint(&azure, Provider::Responses, true).unwrap().path(),
        "/api/projects/research/openai/v1/responses"
    );
    assert_eq!(
        catalog_endpoint(&azure, Provider::Responses)
            .unwrap()
            .path(),
        "/api/projects/research/openai/v1/models"
    );
    azure.provider = "azure_openai".into();
    azure.base_url = "https://resource.openai.azure.com/openai/deployments/old/chat/completions?api-version=configured-version".into();
    azure.provider_options.clear();
    let url = endpoint(&azure, Provider::OpenAi, false).unwrap();
    assert_eq!(
        url.path(),
        "/openai/deployments/my-deployment/chat/completions"
    );
    assert_eq!(url.query(), Some("api-version=configured-version"));
    azure.base_url = "https://resource.openai.azure.com".into();
    azure
        .provider_options
        .insert("azure_api".into(), json!("deployment"));
    assert!(ModelClient::check_configuration(&azure)
        .unwrap_err()
        .to_string()
        .contains("explicit api_version"));

    let mut vertex = spec(
        "vertex_gemini",
        "https://us-central1-aiplatform.googleapis.com".into(),
    )
    .model;
    vertex.model = "models/configured-model".into();
    vertex.provider_options = [
        ("project".into(), json!("research-project")),
        ("location".into(), json!("us-central1")),
    ]
    .into();
    assert_eq!(endpoint(&vertex, Provider::Gemini, true).unwrap().as_str(),
        "https://us-central1-aiplatform.googleapis.com/v1/projects/research-project/locations/us-central1/publishers/google/models/configured-model:streamGenerateContent?alt=sse");
    vertex.base_url = "https://aiplatform.googleapis.com/v1beta1/projects/research-project/locations/global/publishers/google/models/old:streamGenerateContent?alt=sse".into();
    vertex.provider_options.clear();
    assert_eq!(endpoint(&vertex, Provider::Gemini, false).unwrap().path(),
        "/v1beta1/projects/research-project/locations/global/publishers/google/models/configured-model:generateContent");
    assert_eq!(
        endpoint(&vertex, Provider::Gemini, false).unwrap().query(),
        None
    );
    vertex
        .provider_options
        .insert("location".into(), json!("us-central1"));
    assert!(ModelClient::check_configuration(&vertex)
        .unwrap_err()
        .to_string()
        .contains("location conflicts"));
    vertex.provider_options.clear();
    vertex.base_url = "https://aiplatform.googleapis.com/projects/p/locations/global".into();
    assert!(ModelClient::check_configuration(&vertex).is_err());
}

#[tokio::test]
async fn azure_and_vertex_stream_into_real_tool_execution_and_native_continuation() {
    use crate::{builtin_tools, Harness};
    use aros_execution::LocalExecutor;
    use aros_protocol::{DomainRef, RunEventKind, RunStatus, Scope};

    for provider in ["azure_openai", "vertex_gemini"] {
        let args = json!({"path":"研究.txt", "content":"written once"});
        let (first, last) = if provider == "azure_openai" {
            (
                Plan::sse(vec![
                    chat(
                        json!({"choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"index":0,"id":"native-call","type":"function","function":{"name":"write_file","arguments":args.to_string()}}]},"finish_reason":"tool_calls"}]}),
                    ),
                    chat(
                        json!({"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":7,"total_tokens":17,"prompt_tokens_details":{"cached_tokens":2}}}),
                    ),
                    "data: [DONE]\n\n".into(),
                ]),
                final_chat(),
            )
        } else {
            (
                Plan::sse(vec![chat(
                    json!({"candidates":[{"index":0,"content":{"role":"model","parts":[{"functionCall":{"id":"native-call","name":"write_file","args":args},"thoughtSignature":"opaque-signature"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":10,"cachedContentTokenCount":2,"candidatesTokenCount":3,"thoughtsTokenCount":4,"totalTokenCount":17}}),
                )]),
                json!({"candidates":[{"index":0,"content":{"role":"model","parts":[{"text":"done"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":2,"candidatesTokenCount":1,"totalTokenCount":3}}),
            )
        };
        let (base, requests, task) = server(vec![first, Plan::json(last)]).await;
        let temp = tempfile::tempdir().unwrap();
        let executor = Arc::new(
            LocalExecutor::open(temp.path().join("workspace"), temp.path().join("execution"))
                .unwrap(),
        );
        let database = temp.path().join("harness.sqlite");
        let harness = Harness::open(&database, executor.clone()).unwrap();
        let mut spec = spec(provider, base);
        spec.run_id = format!("{provider}-tools");
        spec.scope = Scope {
            user_id: "owner".into(),
            workspace_id: "workspace".into(),
            ..Default::default()
        };
        spec.domain = DomainRef {
            id: "research".into(),
            ..Default::default()
        };
        spec.workspace_root = executor.workspace().root().to_string_lossy().into();
        spec.tools = builtin_tools();
        let key_env = format!("AROS_CLOUD_TEST_KEY_{}", uuid::Uuid::new_v4().simple());
        std::env::set_var(&key_env, "fixture-secret");
        spec.model.api_key_env = Some(key_env.clone());
        if provider == "vertex_gemini" {
            spec.model.provider_options = [
                ("project".into(), json!("research-project")),
                ("location".into(), json!("global")),
                ("quota_project".into(), json!("billing-project")),
            ]
            .into();
        }
        let run_id = spec.run_id.clone();
        harness.submit_run(spec).unwrap();
        let done = tokio::time::timeout(Duration::from_secs(10), harness.drive(&run_id))
            .await
            .unwrap()
            .unwrap();
        std::env::remove_var(key_env);
        assert_eq!(
            done.status,
            RunStatus::Completed,
            "{provider}: {:?}",
            done.waiting_reason
        );
        assert_eq!(done.turn_count, 2);
        assert_eq!(
            std::fs::read_to_string(executor.workspace().root().join("研究.txt")).unwrap(),
            "written once"
        );
        let events = harness.read_events(&run_id, 0, 1000).unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|e| e.kind == RunEventKind::ToolCompleted)
                .count(),
            1
        );
        let deltas: Vec<_> = events
            .iter()
            .filter(|e| e.kind == RunEventKind::ModelDelta)
            .map(|e| e.data.clone())
            .collect();
        assert!(!deltas.is_empty());
        let first_deltas: Vec<_> = deltas
            .iter()
            .filter(|e| {
                e["data"]["usage"]["total_tokens"] == 17
                    || e["data"]["usageMetadata"]["totalTokenCount"] == 17
            })
            .cloned()
            .collect();
        let usage = reported_usage::reported_usage(provider, &first_deltas).unwrap();
        assert_eq!(usage.total_tokens, Some(17));
        assert_eq!(usage.input_tokens, Some(10));
        assert_eq!(usage.output_tokens, Some(7));
        let connection = rusqlite::Connection::open(&database).unwrap();
        let attempts: u64 = connection
            .query_row("SELECT COUNT(*) FROM model_attempts", [], |row| row.get(0))
            .unwrap();
        assert_eq!(attempts, 2);
        let persisted: String = connection
            .query_row(
                "SELECT request FROM model_attempts ORDER BY rowid LIMIT 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!persisted.contains("fixture-secret"));
        task.await.unwrap();
        let requests = requests.lock().unwrap();
        if provider == "azure_openai" {
            assert!(requests[0]
                .head
                .starts_with("POST /openai/v1/chat/completions "));
            assert!(requests[0].head.contains("api-key: fixture-secret"));
            assert_eq!(requests[0].body["stream_options"]["include_usage"], true);
            assert_eq!(
                requests[1].body["messages"][3]["tool_call_id"],
                "native-call"
            );
        } else {
            assert!(requests[0].head.starts_with("POST /v1/projects/research-project/locations/global/publishers/google/models/configured-model:streamGenerateContent?alt=sse "));
            assert!(requests[0]
                .head
                .contains("authorization: Bearer fixture-secret"));
            assert!(requests[0]
                .head
                .contains("x-goog-user-project: billing-project"));
            assert!(!requests[0].head.contains("x-goog-api-key"));
            assert!(requests[0].body.get("stream").is_none());
            assert_eq!(
                requests[1].body["contents"][1]["parts"][0]["thoughtSignature"],
                "opaque-signature"
            );
            assert_eq!(
                requests[1].body["contents"][2]["parts"][0]["functionResponse"]["id"],
                "native-call"
            );
        }
        assert!(requests
            .iter()
            .all(|r| !r.body.to_string().contains("fixture-secret")));
    }
}

#[tokio::test]
async fn foundry_responses_preserves_native_tool_items_and_reference_auth() {
    let output = json!([
        {"type":"reasoning","id":"reasoning-1","summary":[],"encrypted_content":"opaque"},
        {"type":"function_call","id":"item-1","call_id":"native-call","name":"write_file","arguments":"{\"path\":\"x.txt\"}"}
    ]);
    let raw = json!({"id":"response-1","status":"completed","output":output,"usage":{"input_tokens":9,"output_tokens":5,"total_tokens":14}});
    let first = Plan::sse(vec![event(
        "response.completed",
        json!({"type":"response.completed","response":raw}),
    )]);
    let last = json!({"id":"response-2","status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"done"}]}],"usage":{"input_tokens":1,"output_tokens":1,"total_tokens":2}});
    let (base, requests, task) = server(vec![first, Plan::json(last)]).await;
    let mut spec = spec("azure_responses", format!("{base}/api/projects/research"));
    spec.model.credential_ref = Some("connection:cloud-fixture".into());
    spec.model
        .provider_options
        .insert("auth".into(), json!("bearer"));
    let client = ModelClient::new()
        .unwrap()
        .with_credential_resolver(Arc::new(|reference, _| {
            assert_eq!(reference, "connection:cloud-fixture");
            Ok("reference-token".into())
        }));
    let deltas = Arc::new(Mutex::new(Vec::new()));
    let saved = deltas.clone();
    let reply = client
        .complete_stream(
            &spec.model,
            &ModelClient::request_body(&spec, &spec.messages).unwrap(),
            Arc::new(move |event| saved.lock().unwrap().push(event)),
        )
        .await
        .unwrap();
    assert_eq!(reply.usage.total_tokens, Some(14));
    assert_eq!(
        reported_usage::reported_usage("azure_responses", &*deltas.lock().unwrap()).unwrap(),
        reply.usage
    );
    let mut history = spec.messages.clone();
    let call_id = reply.message.tool_calls[0].tool_call_id.clone();
    history.push(reply.message);
    history.push(result(&call_id, "ok"));
    client
        .complete(
            &spec.model,
            &ModelClient::request_body(&spec, &history).unwrap(),
        )
        .await
        .unwrap();
    task.await.unwrap();
    let requests = requests.lock().unwrap();
    assert!(requests.iter().all(|r| r
        .head
        .starts_with("POST /api/projects/research/openai/v1/responses ")
        && r.head.contains("authorization: Bearer reference-token")));
    let input = requests[1].body["input"].as_array().unwrap();
    assert_eq!(&input[2..4], output.as_array().unwrap());
    assert_eq!(input[4]["type"], "function_call_output");
    assert_eq!(input[4]["call_id"], "native-call");
}

#[cfg(unix)]
#[tokio::test]
async fn assigned_connection_policy_preserves_helper_auth_without_host_credentials() {
    let directory = tempfile::tempdir().unwrap();
    let synthetic_environment = format!("ORIGO_UNASSIGNED_{}", uuid::Uuid::new_v4().simple());
    std::env::set_var(&synthetic_environment, "host-only-synthetic-token");
    let (base, requests, task) = server(vec![Plan::json(final_chat())]).await;
    let mut spec = spec("azure_openai", base);
    spec.model.provider_options.insert("auth".into(), json!("bearer"));
    spec.model.provider_options.insert("token_command".into(), json!([
        "python3", "-c", "import os,sys; assert sys.argv[1] not in os.environ; print('assigned-helper-token')", synthetic_environment
    ]));
    let launches = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = launches.clone();
    let expected = directory.path().to_owned();
    let prepare: aros_mcp::ProcessPreparer = Arc::new(move |argv, cwd, env| {
        assert_eq!(cwd, expected);
        count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let mut command = std::process::Command::new(&argv[0]);
        command.args(&argv[1..]).current_dir(cwd).env_clear().envs(env);
        Ok(aros_execution::PreparedStdio::direct(command))
    });
    let policy = aros_mcp::ConnectionPolicy {
        ambient_credentials: false,
        http: Some(aros_mcp::HttpEgressPolicy {
            private_networks: vec!["127.0.0.1/32".parse().unwrap()],
            ..Default::default()
        }),
        ..Default::default()
    };
    let client = ModelClient::with_connection_policy(policy, prepare, directory.path().to_owned()).unwrap();
    let body = ModelClient::request_body(&spec, &spec.messages).unwrap();
    client.check_assigned_configuration(&spec.model).unwrap();
    assert_eq!(launches.load(std::sync::atomic::Ordering::SeqCst), 0);
    client.complete(&spec.model, &body).await.unwrap();
    task.await.unwrap();
    assert_eq!(launches.load(std::sync::atomic::Ordering::SeqCst), 1);
    let sent = requests.lock().unwrap();
    assert!(sent[0].head.contains("authorization: Bearer assigned-helper-token"));
    assert!(!sent[0].body.to_string().contains("assigned-helper-token"));
    drop(sent);

    spec.model.provider_options.remove("token_command");
    spec.model.api_key_env = Some(synthetic_environment.clone());
    assert!(client.check_assigned_configuration(&spec.model).unwrap_err().to_string().contains("not assigned"));
    let error = client.complete(&spec.model, &body).await.unwrap_err().to_string();
    assert!(error.contains("not assigned"));
    assert!(!error.contains("host-only-synthetic-token"));
    spec.model.api_key_env = None;
    spec.model.provider = "bedrock_converse".into();
    spec.model.provider_options.insert("auth".into(), json!("iam"));
    let error = client.send_http(&spec.model, Provider::Bedrock, client.client.post(&spec.model.base_url)).await.err().unwrap().to_string();
    assert!(error.contains("AWS credential chain"));
    assert_eq!(launches.load(std::sync::atomic::Ordering::SeqCst), 1);
    std::env::remove_var(synthetic_environment);
}

#[cfg(unix)]
#[tokio::test]
async fn oauth_command_refreshes_per_dispatch_and_keeps_output_out_of_errors_and_bodies() {
    let temp = tempfile::tempdir().unwrap();
    let counter = temp.path().join("counter");
    let (base, requests, task) =
        server(vec![Plan::json(final_chat()), Plan::json(final_chat())]).await;
    let mut spec = spec("azure_openai", base);
    spec.model
        .provider_options
        .insert("auth".into(), json!("bearer"));
    spec.model.provider_options.insert("token_command".into(),json!(["python3","-c","import pathlib,sys; p=pathlib.Path(sys.argv[1]); n=int(p.read_text())+1 if p.exists() else 1; p.write_text(str(n)); print('fixture-token-'+str(n))",counter.to_string_lossy()]));
    ModelClient::check_configuration(&spec.model).unwrap();
    assert!(
        !counter.exists(),
        "configuration validation must not run auth commands"
    );
    let body = ModelClient::request_body(&spec, &spec.messages).unwrap();
    assert!(!body.to_string().contains("token_command"));
    let client = ModelClient::new().unwrap();
    for _ in 0..2 {
        client.complete(&spec.model, &body).await.unwrap();
    }
    task.await.unwrap();
    let requests = requests.lock().unwrap();
    assert!(requests[0]
        .head
        .contains("authorization: Bearer fixture-token-1"));
    assert!(requests[1]
        .head
        .contains("authorization: Bearer fixture-token-2"));
    assert!(requests
        .iter()
        .all(|r| !r.body.to_string().contains("fixture-token")));
    drop(requests);

    spec.model.provider_options.insert("token_command".into(),json!(["python3","-c","import sys; print('secret-output'); print('secret-error',file=sys.stderr); sys.exit(1)"]));
    let error = cloud_credentials::fetch(&spec.model)
        .await
        .unwrap_err()
        .to_string();
    assert!(error.contains("command failed"));
    assert!(!error.contains("secret"));
    spec.model.provider_options.insert(
        "token_command".into(),
        json!(["python3", "-c", "print('x'*17000)"]),
    );
    assert!(cloud_credentials::fetch(&spec.model)
        .await
        .unwrap_err()
        .to_string()
        .contains("16KiB"));
    spec.model.provider_options.insert(
        "token_command".into(),
        json!(["python3", "-c", "import time; time.sleep(3)"]),
    );
    spec.model
        .provider_options
        .insert("token_command_timeout_ms".into(), json!(30));
    assert!(tokio::time::timeout(
        Duration::from_secs(1),
        cloud_credentials::fetch(&spec.model)
    )
    .await
    .unwrap()
    .unwrap_err()
    .to_string()
    .contains("timed out"));
    spec.model.api_key_env = Some("UNUSED_ENV".into());
    assert!(ModelClient::check_configuration(&spec.model)
        .unwrap_err()
        .to_string()
        .contains("only one"));
}
