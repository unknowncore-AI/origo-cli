//! A bounded model view of the existing server registry, including frozen Runs.
use aros_mcp::McpServerConfig;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::{HarnessError, Result};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Request {
    query: Option<String>,
    cursor: Option<String>,
    limit: Option<usize>,
    include_disabled: Option<bool>,
}

impl Request {
    pub(super) fn parse(arguments: Value) -> Result<Self> {
        let mut arguments = arguments
            .as_object()
            .cloned()
            .ok_or_else(|| invalid("MCP servers arguments must be an object"))?;
        arguments.remove("action");
        // Original Run schemas declare params but no pagination fields. Keep
        // the same selection reachable without changing their frozen tools.
        if let Some(params) = arguments.remove("params") {
            for (key, value) in params
                .as_object()
                .ok_or_else(|| invalid("MCP servers params must be an object"))?
            {
                if arguments.insert(key.clone(), value.clone()).is_some() {
                    return Err(invalid(format!(
                        "MCP servers option {key} was supplied twice"
                    )));
                }
            }
        }
        let request: Self = serde_json::from_value(Value::Object(arguments))
            .map_err(|error| invalid(format!("invalid MCP servers arguments: {error}")))?;
        if request
            .limit
            .is_some_and(|limit| !(1..=100).contains(&limit))
        {
            return Err(invalid(
                "MCP servers limit must be between 1 and 100; continue with next_cursor",
            ));
        }
        Ok(request)
    }

    pub(super) fn project(
        self,
        mut servers: Vec<McpServerConfig>,
        cursor_declared: bool,
        history_declared: bool,
    ) -> Result<Value> {
        let cursor = self
            .cursor
            .map(|cursor| {
                URL_SAFE_NO_PAD
                    .decode(cursor)
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<Cursor>(&bytes).ok())
                    .ok_or_else(|| invalid("invalid MCP servers cursor"))
            })
            .transpose()?;
        let (query, include_disabled, last_server_id) = if let Some(cursor) = &cursor {
            if self
                .query
                .as_ref()
                .is_some_and(|query| query != &cursor.query)
                || self
                    .include_disabled
                    .is_some_and(|include| include != cursor.include_disabled)
            {
                return Err(invalid("MCP servers cursor retains its original query and include_disabled; omit cursor for a new search"));
            }
            (
                cursor.query.clone(),
                cursor.include_disabled,
                Some(cursor.last_server_id.as_str()),
            )
        } else {
            (
                self.query.unwrap_or_default(),
                self.include_disabled.unwrap_or(false),
                None,
            )
        };
        let words: Vec<_> = query.split_whitespace().map(str::to_lowercase).collect();
        let has_disabled = servers.iter().any(|server| !server.enabled);
        servers.sort_unstable_by(|a, b| a.server_id.cmp(&b.server_id));
        let matches = servers.iter().filter(|server| {
            if !include_disabled && !server.enabled {
                return false;
            }
            let searchable = format!(
                "{} {}",
                server.server_id,
                server.label.as_deref().unwrap_or("")
            )
            .to_lowercase();
            words.iter().all(|word| searchable.contains(word))
        });
        let matched_count = matches.clone().count();
        let limit = self.limit.unwrap_or(20);
        let mut page: Vec<_> = matches
            .filter(|server| last_server_id.is_none_or(|last| server.server_id.as_str() > last))
            .take(limit + 1)
            .collect();
        let next = if page.len() > limit {
            page.pop();
            Some(URL_SAFE_NO_PAD.encode(serde_json::to_vec(&Cursor {
                query: query.clone(),
                include_disabled,
                last_server_id: page.last().unwrap().server_id.clone(),
            })?))
        } else {
            None
        };
        let items: Vec<_> = page
            .into_iter()
            .map(|server| {
                let mut value = json!({"server_id":server.server_id});
                if let Some(label) = &server.label {
                    value["label"] = json!(label);
                }
                if include_disabled {
                    value["enabled"] = json!(server.enabled);
                }
                value
            })
            .collect();
        let mut value = json!({"servers":items,"matched_count":matched_count});
        if cursor_declared {
            value["next_cursor"] = json!(next);
        } else {
            value["next_call"] = next
                .map(|cursor| json!({"action":"servers","params":{"cursor":cursor}}))
                .unwrap_or(Value::Null);
        }
        if !query.is_empty() {
            value["query"] = json!(query);
        }
        if include_disabled {
            value["include_disabled"] = json!(true);
        } else if has_disabled && !history_declared {
            value["include_disabled_call"] =
                json!({"action":"servers","params":{"include_disabled":true}});
            if !query.is_empty() {
                value["include_disabled_call"]["params"]["query"] = json!(query);
            }
        }
        Ok(value)
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Cursor {
    query: String,
    include_disabled: bool,
    last_server_id: String,
}

fn invalid(message: impl Into<String>) -> HarnessError {
    HarnessError::InvalidRequest(message.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{tools::ToolProgress, Harness};
    use aros_execution::LocalExecutor;
    use aros_protocol::{ContentBlock, ToolCall, ToolSpec};
    use std::{collections::BTreeSet, sync::Arc};

    fn configs() -> Vec<McpServerConfig> {
        (0..46)
            .map(|index| McpServerConfig {
                server_id: format!("server-{index:02}"),
                label: Some(format!("研究 Analysis {index}")),
                enabled: index < 43,
                command: Some("fixture-mcp-command".into()),
                ..Default::default()
            })
            .collect()
    }

    async fn call(harness: &Harness, arguments: Value, spec: &ToolSpec) -> Value {
        let call = ToolCall {
            name: "mcp".into(),
            tool_call_id: "list-servers".into(),
            arguments,
            ..Default::default()
        };
        let ToolProgress::Finished(result) = harness
            .execute_mcp_tool("unused", &call, std::slice::from_ref(spec))
            .await
            .unwrap()
        else {
            panic!("listing must finish without a remote invocation")
        };
        let ContentBlock::Text { text } = &result.content[0] else {
            panic!("expected JSON result")
        };
        serde_json::from_str(text).unwrap()
    }

    #[tokio::test]
    async fn active_server_pages_and_explicit_history_preserve_the_registry() {
        let root = tempfile::tempdir().unwrap();
        let executor = Arc::new(
            LocalExecutor::open(root.path().join("workspace"), root.path().join("execution"))
                .unwrap(),
        );
        let harness = Harness::open(root.path().join("harness.sqlite"), executor).unwrap();
        for config in configs() {
            harness.save_mcp_server(config).unwrap();
        }
        let original = harness.mcp_servers().unwrap();
        let spec = super::super::spec();
        let mut page = call(&harness, json!({"action":"servers"}), &spec).await;
        assert_eq!(page["servers"].as_array().unwrap().len(), 20);
        assert_eq!(page["matched_count"], 43);
        let mut ids = BTreeSet::new();
        loop {
            for server in page["servers"].as_array().unwrap() {
                assert_eq!(
                    server.as_object().unwrap().len(),
                    2,
                    "only invocation ID and label enter ordinary discovery"
                );
                assert!(ids.insert(server["server_id"].as_str().unwrap().to_owned()));
            }
            let Some(cursor) = page["next_cursor"].as_str() else {
                break;
            };
            page = call(&harness, json!({"action":"servers","cursor":cursor}), &spec).await;
        }
        assert_eq!(ids.len(), 43);
        assert!(ids.contains("server-42") && !ids.contains("server-43"));
        let query = json!({"action":"servers","query":"研究 ANALYSIS 44"});
        assert_eq!(
            call(&harness, query.clone(), &spec).await["matched_count"],
            0
        );
        let mut query = query;
        query["include_disabled"] = json!(true);
        let history = call(&harness, query, &spec).await;
        assert_eq!(history["matched_count"], 1);
        assert_eq!(history["servers"][0]["server_id"], "server-44");
        assert_eq!(history["servers"][0]["enabled"], false);
        assert_eq!(
            harness.mcp_servers().unwrap(),
            original,
            "discovery never disables or removes a record"
        );
        assert!(harness.mcp_receipts(None, 10).unwrap().is_empty());
    }

    #[tokio::test]
    async fn frozen_schemas_can_follow_pages_and_reach_disabled_servers() {
        let root = tempfile::tempdir().unwrap();
        let executor = Arc::new(
            LocalExecutor::open(root.path().join("workspace"), root.path().join("execution"))
                .unwrap(),
        );
        let harness = Harness::open(root.path().join("harness.sqlite"), executor).unwrap();
        for config in configs() {
            harness.save_mcp_server(config).unwrap();
        }
        let spec = ToolSpec {
            name: "mcp".into(),
            description: "Original MCP catalog".into(),
            input_schema: json!({"type":"object","properties":{
                "action":{"type":"string","enum":["servers","discover","request","receipt","poll","cancel"]},
                "server":{"type":"string"},"method":{"type":"string"},"params":{"type":"object"},
                "invocation_id":{"type":"string"}},"required":["action"],"additionalProperties":false}),
        };
        let original = spec.clone();
        let first = call(&harness, json!({"action":"servers"}), &spec).await;
        assert!(
            first.get("next_cursor").is_none(),
            "a frozen schema must receive a callable continuation"
        );
        let mut page = first.clone();
        let mut ids = BTreeSet::new();
        loop {
            for server in page["servers"].as_array().unwrap() {
                assert!(ids.insert(server["server_id"].as_str().unwrap().to_owned()));
            }
            let next = &page["next_call"];
            if next.is_null() {
                break;
            }
            assert!(next
                .as_object()
                .unwrap()
                .keys()
                .all(|key| spec.input_schema["properties"].get(key).is_some()));
            page = call(&harness, next.clone(), &spec).await;
        }
        assert_eq!(ids.len(), 43);
        let mut page = call(&harness, first["include_disabled_call"].clone(), &spec).await;
        let mut historical = 0;
        loop {
            historical += page["servers"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|server| server["enabled"] == false)
                .count();
            if page["next_call"].is_null() {
                break;
            }
            page = call(&harness, page["next_call"].clone(), &spec).await;
        }
        assert_eq!(historical, 3);
        assert_eq!(spec, original);

        // The intermediate compact schema has cursor, but no history option.
        let mut intermediate = super::super::spec();
        intermediate.input_schema["properties"]
            .as_object_mut()
            .unwrap()
            .remove("include_disabled");
        let page = call(&harness, json!({"action":"servers"}), &intermediate).await;
        assert!(page["next_cursor"].is_string());
        assert_eq!(
            call(
                &harness,
                page["include_disabled_call"].clone(),
                &intermediate
            )
            .await["matched_count"],
            46
        );
    }

    #[test]
    fn server_cursors_keep_filters_and_follow_registry_changes() {
        let configs = configs();
        let project = |arguments, configs| {
            Request::parse(arguments)
                .unwrap()
                .project(configs, true, true)
        };
        let page = project(
            json!({"action":"servers","query":"analysis","limit":3}),
            configs.clone(),
        )
        .unwrap();
        let cursor = &page["next_cursor"];
        for arguments in [
            json!({"action":"servers","cursor":cursor,"query":"other"}),
            json!({"action":"servers","cursor":cursor,"include_disabled":true}),
            json!({"action":"servers","cursor":"invalid"}),
        ] {
            assert!(project(arguments, configs.clone()).is_err());
        }
        let mut changed = configs;
        changed[1].enabled = false;
        changed[4].enabled = false;
        changed[45].label = Some("edited historical entry".into());
        // Both an earlier entry and the cursor's last entry may disappear.
        changed.retain(|server| {
            !matches!(
                server.server_id.as_str(),
                "server-00" | "server-02" | "server-05"
            )
        });
        for id in ["server-01-new", "server-03-new"] {
            changed.push(McpServerConfig {
                server_id: id.into(),
                label: Some("analysis added".into()),
                ..Default::default()
            });
        }
        let mut remaining = BTreeSet::new();
        let mut next_cursor = cursor.clone();
        loop {
            let next = project(
                json!({"action":"servers","cursor":next_cursor,"limit":4}),
                changed.clone(),
            )
            .unwrap();
            assert_eq!(next["query"], "analysis");
            for server in next["servers"].as_array().unwrap() {
                let id = server["server_id"].as_str().unwrap();
                assert!(
                    id > "server-02",
                    "continuation must not revisit earlier IDs"
                );
                assert!(
                    remaining.insert(id.to_owned()),
                    "no duplicate after a registry edit"
                );
            }
            next_cursor = next["next_cursor"].clone();
            if next_cursor.is_null() {
                break;
            }
        }
        let expected: BTreeSet<_> = changed
            .iter()
            .filter(|server| server.enabled && server.server_id.as_str() > "server-02")
            .map(|server| server.server_id.clone())
            .collect();
        assert_eq!(remaining, expected);
        assert!(remaining.contains("server-03-new"));
        assert!(!remaining.contains("server-04") && !remaining.contains("server-05"));
        let empty = project(json!({"action":"servers","cursor":cursor}), Vec::new()).unwrap();
        assert!(empty["servers"].as_array().unwrap().is_empty());
        assert!(empty["next_cursor"].is_null());
        assert!(Request::parse(json!({"action":"servers","limit":0})).is_err());
        assert!(Request::parse(json!({"action":"servers","include_disabled":"true"})).is_err());
        assert!(
            Request::parse(json!({"action":"servers","limit":1,"params":{"limit":2}})).is_err()
        );
    }
}
