use super::*;
use crate::model::tool_schema::chat_parameters;

fn reference_schema() -> Value {
    // The Knowledge declaration accepts either a versioned material or a
    // native observation; both alternatives already require an object.
    json!({"type":"object","anyOf":[
        {"type":"object","properties":{
            "origin":{"type":"string"},"object_id":{"type":"string"},"version_id":{"type":"string"}},
            "required":["origin","object_id","version_id"],"additionalProperties":false},
        {"type":"object","properties":{"kind":{"type":"string","enum":[
            "native_observation","session_spirit_memory","long_memory_raw"]}},
            "required":["kind"],"additionalProperties":true}
    ],"description":"Copy the complete returned reference."})
}

fn knowledge_schema() -> Value {
    json!({"type":"object","properties":{
        "action":{"type":"string"},"ref":reference_schema(),
        "sources":{"type":"array","items":{"oneOf":[{"type":"string"},{"type":"object"}]}}
    },"required":["action"]})
}

#[test]
fn chat_tool_schema_projects_existing_reference_union_without_changing_the_run() {
    let schema = knowledge_schema();
    let mut expected = schema.clone();
    expected["properties"]["ref"]
        .as_object_mut()
        .unwrap()
        .remove("type");
    expected["properties"]["sources"]["items"] =
        json!({"anyOf":[{"type":"string"},{"type":"object"}]});
    for provider in [
        "openai_compatible",
        "openai-compatible",
        "openai",
        "azure_openai",
        "cohere",
    ] {
        let mut spec = spec(provider, "http://127.0.0.1:1/compatible-mode/v1".into());
        spec.tools = vec![ToolSpec {
            name: "knowledge".into(),
            description: "Read a material".into(),
            input_schema: schema.clone(),
        }];
        let original = spec.clone();
        let body = ModelClient::request_body(&spec, &spec.messages).unwrap();
        assert_eq!(
            body["tools"][0]["function"]["parameters"], expected,
            "{provider}"
        );
        assert_eq!(
            serde_json::to_value(&spec).unwrap(),
            serde_json::to_value(&original).unwrap()
        );
    }
    for (provider, pointer) in [
        ("anthropic", "/tools/0/input_schema"),
        ("openai_responses", "/tools/0/parameters"),
        ("ollama", "/tools/0/function/parameters"),
    ] {
        let mut spec = spec(provider, "http://127.0.0.1:1".into());
        spec.tools[0].input_schema = schema.clone();
        let body = ModelClient::request_body(&spec, &spec.messages).unwrap();
        assert_eq!(body.pointer(pointer), Some(&schema), "{provider}");
    }
}

#[test]
fn chat_tool_schema_keeps_type_intersections_and_nullable_alternatives() {
    for keyword in ["anyOf", "oneOf"] {
        for (parent, branches, redundant, disjoint) in [
            (
                json!("object"),
                json!([{"type":"object"},{"type":"object"}]),
                true,
                false,
            ),
            (
                json!(["object", "null"]),
                json!([{"type":"object"},{"type":"null"}]),
                true,
                true,
            ),
            (
                json!("number"),
                json!([{"type":"integer","minimum":1},{"type":"number","maximum":0}]),
                true,
                false,
            ),
            (
                json!("object"),
                json!([{"type":"object"},{"type":"null"}]),
                false,
                true,
            ),
            (json!("integer"), json!([{"type":"number"}]), false, true),
            (json!("object"), json!([{"required":["key"]}]), false, false),
            (
                json!("object"),
                json!([true,{"type":"object"}]),
                false,
                false,
            ),
            (
                json!("object"),
                json!([{"type":["object","null"]}]),
                false,
                true,
            ),
            (json!("object"), json!([]), false, false),
        ] {
            let schema = json!({"type":parent,keyword:branches,"description":"Retained union"});
            let parameters = json!({"type":"object","properties":{"value":schema}});
            let result = chat_parameters(&parameters)["properties"]["value"].clone();
            assert_eq!(result.get("type").is_none(), redundant, "{schema}");
            let mut expected = schema.clone();
            if redundant {
                expected.as_object_mut().unwrap().remove("type");
            }
            if keyword == "oneOf" && disjoint {
                expected.as_object_mut().unwrap().remove("oneOf");
                expected["anyOf"] = branches;
            }
            assert_eq!(result, expected);
        }
    }
}

#[test]
fn chat_tool_schema_projects_disjoint_unions_idempotently_without_rewriting_data() {
    // The current Spirit wait_for declaration, including its constraints.
    let step = json!({"oneOf":[
        {"type":"string","minLength":1},{"type":"integer","minimum":1}]});
    let schema = json!({"type":"object","properties":{
        "step_id":step,"nullable":{"oneOf":[
            {"type":["string","null"]},{"type":"integer"},{"type":"object"}]}},
        "description":"Choose a saved Step or positive ordinal.",
        "default":step,"examples":[step],"const":step,"x-custom-data":step});
    let original = schema.clone();
    let mut expected = schema.clone();
    expected["properties"]["step_id"] = json!({"anyOf":step["oneOf"]});
    expected["properties"]["nullable"] = json!({"anyOf":schema["properties"]["nullable"]["oneOf"]});
    let projected = chat_parameters(&schema);
    assert_eq!(projected, expected);
    assert_eq!(chat_parameters(&projected), projected);
    assert_eq!(schema, original);
}

#[test]
fn chat_tool_schema_keeps_overlapping_unknown_reference_and_existing_anyof_unions() {
    for union in [
        json!({"oneOf":[{"type":"number"},{"type":"integer"}]}),
        json!({"oneOf":[{"type":["null","string"]},{"type":["string","object"]}]}),
        json!({"oneOf":[{"type":"unknown"},{"type":"string"}]}),
        json!({"oneOf":[{}, {"type":"string"}]}),
        json!({"oneOf":[true, {"type":"string"}]}),
        json!({"oneOf":[{"enum":["value"]},{"type":"object"}]}),
        json!({"oneOf":[]}),
        json!({"oneOf":[{"type":"string"},{"type":"object"}],"anyOf":[{"enum":["value"]}]}),
    ] {
        let schema = json!({"type":"object","properties":{"value":union}});
        assert_eq!(chat_parameters(&schema), schema);
    }
    for reference in ["$ref", "$dynamicRef", "$recursiveRef"] {
        let schema = json!({"type":"object","properties":{"value":{"oneOf":[
            {reference:"#/$defs/value","type":"string"},{"type":"object"}]}},
            "$defs":{"value":{"type":"object"}}});
        assert_eq!(chat_parameters(&schema), schema);
    }
}

#[test]
fn chat_tool_schema_visits_schema_positions_without_rewriting_data_or_references() {
    let union = reference_schema();
    assert_eq!(
        chat_parameters(&union),
        union,
        "Function root type is retained"
    );
    let schema = json!({"type":"object",
        "$defs":{"node":{"type":"object","properties":{"next":{"$ref":"#/$defs/node"},"value":union}}},
        "properties":{
            "anyOf":union,
            "sequence":{"type":"array","items":union},
            "tuple":{"type":"array","items":[union]},
            "new_tuple":{"type":"array","prefixItems":[union]},
            "mapping":{"type":"object","additionalProperties":union}},
        "dependentSchemas":{"choice":union},
        "default":union,"examples":[union],"const":union,
        "x-custom-data":union});
    let projected = chat_parameters(&schema);
    for path in [
        "/$defs/node/properties/value",
        "/properties/anyOf",
        "/properties/sequence/items",
        "/properties/tuple/items/0",
        "/properties/new_tuple/prefixItems/0",
        "/properties/mapping/additionalProperties",
        "/dependentSchemas/choice",
    ] {
        assert!(
            projected.pointer(path).unwrap().get("type").is_none(),
            "{path}"
        );
        assert_eq!(projected.pointer(path).unwrap()["anyOf"], union["anyOf"]);
    }
    for key in ["default", "examples", "const", "x-custom-data", "required"] {
        assert_eq!(projected.get(key), schema.get(key), "{key}");
    }
    assert_eq!(
        projected.pointer("/$defs/node/properties/next"),
        schema.pointer("/$defs/node/properties/next")
    );
    for reference in ["$ref", "$dynamicRef", "$recursiveRef"] {
        let schema = json!({"$schema":"http://json-schema.org/draft-07/schema#",
            "type":"object","anyOf":[{reference:"#/definitions/value","type":"object"}],
            "definitions":{"value":{"type":"string"}}});
        let parameters = json!({"type":"object","properties":{"value":schema}});
        assert_eq!(chat_parameters(&parameters), parameters);
    }
}

#[tokio::test]
async fn chat_tool_schema_retries_saved_requests_without_rewriting_their_history() {
    use crate::{Harness, HarnessError};
    use aros_execution::LocalExecutor;
    use aros_protocol::RunStatus;

    let (url, requests, server_task) =
        server(vec![Plan::json(final_chat()), Plan::json(final_chat())]).await;
    for (index, streaming) in [false, true].into_iter().enumerate() {
        let root = tempfile::tempdir().unwrap();
        let executor = Arc::new(
            LocalExecutor::open(root.path().join("workspace"), root.path().join("execution"))
                .unwrap(),
        );
        let database = root.path().join("harness.sqlite");
        let harness = Harness::open(&database, executor.clone()).unwrap();
        let mut spec = spec("openai_compatible", url.clone());
        spec.run_id = "legacy-schema".into();
        spec.scope = aros_protocol::Scope {
            user_id: "owner".into(),
            workspace_id: "workspace".into(),
            ..Default::default()
        };
        spec.workspace_root = executor.workspace().root().to_string_lossy().into();
        spec.model
            .provider_options
            .insert("streaming".into(), json!(streaming));
        spec.tools[0].input_schema = knowledge_schema();
        harness.submit_run(spec.clone()).unwrap();
        assert!(!harness.should_stop(&spec.run_id).unwrap());

        // Seed a pre-upgrade failed attempt using its original wire body,
        // before schema normalization existed. No model request is repeated.
        let mut legacy = ModelClient::request_body(&spec, &spec.messages).unwrap();
        legacy["tools"][0]["function"]["parameters"] = spec.tools[0].input_schema.clone();
        legacy["stream"] = json!(streaming);
        if streaming {
            legacy["stream_options"] = json!({"include_usage":true});
        }
        let state = harness.get_run(&spec.run_id).unwrap();
        let (turn, attempt) = harness
            .begin_attempt(&spec.run_id, state.revision, None, &legacy, &spec.model)
            .unwrap()
            .unwrap();
        let error = HarnessError::InvalidRequest("legacy union schema rejected".into());
        harness
            .record_attempt_error(&spec.run_id, &turn, &attempt, &error, "failed")
            .unwrap();
        let state = harness.get_run(&spec.run_id).unwrap();
        harness
            .wait_error_if_current(
                &spec.run_id,
                state.revision,
                "invalid_request",
                error.info(),
            )
            .unwrap();
        let frozen = harness.get_run(&spec.run_id).unwrap();
        drop(harness);

        let db = rusqlite::Connection::open(&database).unwrap();
        let old_turn: String = db
            .query_row(
                "SELECT request FROM turns WHERE turn_id=?1",
                [&turn],
                |row| row.get(0),
            )
            .unwrap();
        let old_attempt: String = db
            .query_row(
                "SELECT request FROM model_attempts WHERE attempt_id=?1",
                [&attempt],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(old_turn, old_attempt);
        let resumed = Harness::open(&database, executor).unwrap();
        assert_eq!(
            resumed.pending_turn(&spec.run_id).unwrap().unwrap().1,
            legacy
        );
        resumed.resume(&spec.run_id).unwrap();
        let completed = tokio::time::timeout(Duration::from_secs(5), resumed.drive(&spec.run_id))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(completed.status, RunStatus::Completed);
        assert_eq!(completed.turn_count, 1);
        assert_eq!(
            serde_json::to_value(&completed.spec).unwrap(),
            serde_json::to_value(&frozen.spec).unwrap()
        );
        assert_eq!(
            &completed.messages[..frozen.messages.len()],
            &frozen.messages
        );
        assert_eq!(
            db.query_row(
                "SELECT request FROM turns WHERE turn_id=?1",
                [&turn],
                |row| row.get::<_, String>(0)
            )
            .unwrap(),
            "{}"
        );
        assert_eq!(
            resumed
                .read_model_attempt(&spec.run_id, &attempt)
                .unwrap()
                .request,
            legacy
        );
        assert_eq!(
            db.query_row(
                "SELECT request FROM model_attempts WHERE attempt_id=?1",
                [&attempt],
                |row| row.get::<_, String>(0)
            )
            .unwrap(),
            old_attempt
        );
        let (attempts, turns): (u64, u64) = db
            .query_row(
                "SELECT count(*),count(DISTINCT turn_id) FROM model_attempts",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!((attempts, turns), (2, 1));
        let sent: String = db
            .query_row(
                "SELECT request FROM model_attempts WHERE attempt_id<>?1",
                [&attempt],
                |row| row.get(0),
            )
            .unwrap();
        let expected = ModelClient::prepare_transport_body(&spec.model, legacy.clone()).unwrap();
        assert_eq!(
            ModelClient::prepare_transport_body(&spec.model, expected.clone()).unwrap(),
            expected
        );
        assert_eq!(serde_json::from_str::<Value>(&sent).unwrap(), expected);
        assert_eq!(requests.lock().unwrap()[index].body, expected);
        assert!(
            expected["tools"][0]["function"]["parameters"]["properties"]["ref"]
                .get("type")
                .is_none()
        );
        assert_eq!(
            expected["tools"][0]["function"]["parameters"]["properties"]["sources"]["items"],
            json!({"anyOf":[{"type":"string"},{"type":"object"}]})
        );
        assert_eq!(
            legacy["tools"][0]["function"]["parameters"],
            spec.tools[0].input_schema
        );
    }
    server_task.await.unwrap();
    assert_eq!(requests.lock().unwrap().len(), 2);
}
