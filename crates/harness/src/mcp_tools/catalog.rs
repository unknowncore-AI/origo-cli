//! Model-facing views of the MCP owner's saved catalog. No second registry.
use aros_mcp::McpDiscovery;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::{HarnessError, Result};

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Kind {
    Tool,
    Resource,
    ResourceTemplate,
    Prompt,
}

impl Kind {
    fn key(self) -> &'static str {
        match self {
            Self::Tool | Self::Prompt => "name",
            Self::Resource => "uri",
            Self::ResourceTemplate => "uriTemplate",
        }
    }
    fn method(self) -> &'static str {
        match self {
            Self::Tool => "tools/call",
            Self::Resource | Self::ResourceTemplate => "resources/read",
            Self::Prompt => "prompts/get",
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Request {
    Discover {
        server: String,
        kind: Option<Kind>,
        query: Option<String>,
        cursor: Option<String>,
        limit: Option<usize>,
        #[serde(default)]
        refresh: bool,
    },
    Describe {
        server: String,
        kind: Kind,
        key: String,
        // Older frozen Runs may still supply an observation they already read.
        catalog_revision: Option<String>,
        #[serde(default)]
        refresh: bool,
    },
}

impl Request {
    pub(super) fn parse(value: Value) -> Result<Self> {
        let request: Self = serde_json::from_value(value)
            .map_err(|error| invalid(format!("invalid MCP catalog arguments: {error}")))?;
        if request.server().is_empty() {
            return Err(invalid("server must not be empty"));
        }
        if let Self::Discover {
            limit: Some(limit), ..
        } = request
        {
            if !(1..=100).contains(&limit) {
                return Err(invalid(
                    "MCP catalog limit must be between 1 and 100; continue with next_cursor",
                ));
            }
        }
        Ok(request)
    }

    pub(super) fn server(&self) -> &str {
        match self {
            Self::Discover { server, .. } | Self::Describe { server, .. } => server,
        }
    }

    pub(super) fn refresh(&self) -> bool {
        match self {
            Self::Discover { refresh, .. } | Self::Describe { refresh, .. } => *refresh,
        }
    }

    pub(super) fn project(self, discovery: McpDiscovery) -> Result<Value> {
        let entries = discovery
            .tools
            .iter()
            .map(|item| (Kind::Tool, item))
            .chain(
                discovery
                    .resources
                    .iter()
                    .map(|item| (Kind::Resource, item)),
            )
            .chain(
                discovery
                    .resource_templates
                    .iter()
                    .map(|item| (Kind::ResourceTemplate, item)),
            )
            .chain(discovery.prompts.iter().map(|item| (Kind::Prompt, item)));
        match self {
            Self::Describe {
                kind,
                key,
                catalog_revision,
                ..
            } => {
                if let Some(expected) = catalog_revision {
                    if expected != revision(&discovery)? {
                        return Err(invalid(
                            "MCP catalog changed; discover again before selecting a descriptor",
                        ));
                    }
                }
                let mut found = entries.filter(|(entry_kind, item)| {
                    *entry_kind == kind
                        && item.get(kind.key()).and_then(Value::as_str) == Some(key.as_str())
                });
                let (_, descriptor) = found.next().ok_or_else(||
                    invalid("MCP descriptor is absent; discover the server's catalog (refresh if needed)"))?;
                if found.next().is_some() {
                    return Err(invalid("MCP catalog has an ambiguous descriptor key"));
                }
                if kind == Kind::Tool {
                    for field in ["inputSchema", "outputSchema"] {
                        if let Some(schema) = descriptor.get(field) {
                            aros_mcp::check_schema_references(schema).map_err(|error| {
                                invalid(format!("MCP tool {key} {field}: {error}"))
                            })?;
                        }
                    }
                }
                Ok(json!({"server_id":discovery.server_id,
                    "kind":kind,"key":key,"method":kind.method(),"descriptor":descriptor}))
            }
            Self::Discover {
                server,
                kind,
                query,
                cursor,
                limit,
                ..
            } => {
                let revision = revision(&discovery)?;
                let (kind, query, offset) = if let Some(cursor) = cursor {
                    let cursor: Cursor = URL_SAFE_NO_PAD
                        .decode(cursor)
                        .ok()
                        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
                        .ok_or_else(|| invalid("invalid MCP catalog cursor"))?;
                    if cursor.server != server || cursor.revision != revision {
                        return Err(invalid("MCP catalog cursor belongs to another server or an older catalog; discover again"));
                    }
                    if kind.is_some_and(|kind| Some(kind) != cursor.kind)
                        || query.as_ref().is_some_and(|query| query != &cursor.query)
                    {
                        return Err(invalid("MCP catalog cursor retains its original kind and query; omit cursor for a new search"));
                    }
                    (cursor.kind, cursor.query, cursor.offset)
                } else {
                    (kind, query.unwrap_or_default(), 0)
                };
                let words: Vec<_> = query.split_whitespace().map(str::to_lowercase).collect();
                let matches: Vec<_> = entries
                    .filter(|(entry_kind, item)| {
                        if kind.is_some_and(|kind| kind != *entry_kind) {
                            return false;
                        }
                        let searchable = ["name", "title", "description", "uri", "uriTemplate"]
                            .iter()
                            .filter_map(|key| item.get(key).and_then(Value::as_str))
                            .collect::<Vec<_>>()
                            .join(" ")
                            .to_lowercase();
                        words.iter().all(|word| searchable.contains(word))
                    })
                    .collect();
                if offset > matches.len() {
                    return Err(invalid("MCP catalog cursor is past the last match"));
                }
                let end = offset
                    .saturating_add(limit.unwrap_or(20))
                    .min(matches.len());
                let items: Vec<_> = matches[offset..end]
                    .iter()
                    .map(|(kind, item)| compact(*kind, item))
                    .collect();
                let next = if end < matches.len() {
                    Some(URL_SAFE_NO_PAD.encode(serde_json::to_vec(&Cursor {
                        server,
                        revision: revision.clone(),
                        kind,
                        query: query.clone(),
                        offset: end,
                    })?))
                } else {
                    None
                };
                Ok(json!({"server_id":discovery.server_id,
                    "kind":kind,"query":query,"items":items,"matched_count":matches.len(),
                    "counts":{"tools":discovery.tools.len(),"resources":discovery.resources.len(),
                        "resource_templates":discovery.resource_templates.len(),"prompts":discovery.prompts.len()},
                    "next_cursor":next}))
            }
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Cursor {
    server: String,
    revision: String,
    kind: Option<Kind>,
    query: String,
    offset: usize,
}

fn compact(kind: Kind, item: &Value) -> Value {
    let mut value = json!({"kind":kind,"key":item.get(kind.key()),"method":kind.method()});
    for key in ["name", "title", "mimeType"] {
        if let Some(field) = item.get(key) {
            value[key] = field.clone();
        }
    }
    if let Some(description) = item.get("description").and_then(Value::as_str) {
        let preview: String = description.chars().take(320).collect();
        value["description_complete"] = json!(preview.len() == description.len());
        value["description_preview"] = json!(preview);
    }
    value
}

fn invalid(message: impl Into<String>) -> HarnessError {
    HarnessError::InvalidRequest(message.into())
}

pub(super) fn revision(value: &impl Serialize) -> Result<String> {
    struct HashWriter(Sha256);
    impl std::io::Write for HashWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.update(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut writer = HashWriter(Sha256::new());
    serde_json::to_writer(&mut writer, value)?;
    Ok(format!("{:x}", writer.0.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog() -> McpDiscovery {
        serde_json::from_value(json!({
            "server_id":"fixture", "protocol_version":"fixture", "server_info":{}, "capabilities":{},
            "tools":[{"name":"echo","inputSchema":{"type":"object"}}],
            "resources":[{"uri":"fixture://paper","name":"paper","description":"原始资料"}],
            "resource_templates":[{"uriTemplate":"fixture://{part}","name":"part"}],
            "prompts":[{"name":"investigate","arguments":[{"name":"topic","required":true}]}],
            "registered_tools":[]
        })).unwrap()
    }

    fn project(request: Value, discovery: McpDiscovery) -> Value {
        Request::parse(request).unwrap().project(discovery).unwrap()
    }

    #[test]
    fn all_descriptor_kinds_remain_readable_across_pages() {
        let discovery = catalog();
        let first = project(
            json!({"action":"discover","server":"fixture","limit":2}),
            discovery.clone(),
        );
        assert_eq!(first["matched_count"], 4);
        assert_eq!(first["items"][0]["kind"], "tool");
        assert_eq!(first["items"][1]["key"], "fixture://paper");
        let last = project(
            json!({"action":"discover","server":"fixture","cursor":first["next_cursor"]}),
            discovery.clone(),
        );
        assert_eq!(last["items"].as_array().unwrap().len(), 2);
        assert!(last["next_cursor"].is_null());
        for item in first["items"]
            .as_array()
            .unwrap()
            .iter()
            .chain(last["items"].as_array().unwrap())
        {
            let selected = project(
                json!({"action":"describe","server":"fixture","kind":item["kind"],
                "key":item["key"]}),
                discovery.clone(),
            );
            assert!(selected["descriptor"].is_object());
            assert_eq!(selected["method"], item["method"]);
        }
        let selected = project(
            json!({"action":"describe","server":"fixture","kind":"prompt","key":"investigate"}),
            discovery,
        );
        assert_eq!(selected["descriptor"]["arguments"][0]["name"], "topic");
    }

    #[test]
    fn search_preserves_queries_and_rejects_changed_observations() {
        let discovery = catalog();
        let first = project(
            json!({"action":"discover","server":"fixture","limit":1}),
            discovery.clone(),
        );
        let mut changed = discovery.clone();
        changed.tools[0]["inputSchema"]["properties"] = json!({"new":{"type":"string"}});
        for request in [
            json!({"action":"discover","server":"fixture","cursor":first["next_cursor"]}),
            json!({"action":"describe","server":"fixture","kind":"tool","key":"echo","catalog_revision":revision(&discovery).unwrap()}),
        ] {
            assert!(
                Request::parse(request)
                    .unwrap()
                    .project(changed.clone())
                    .is_err(),
                "a descriptor edit invalidates the old observation"
            );
        }
        assert!(Request::parse(json!({"action":"discover","server":"fixture","cursor":first["next_cursor"],"query":"different"}))
            .unwrap().project(discovery.clone()).is_err());
        let found = project(
            json!({"action":"discover","server":"fixture","kind":"resource","query":"资料 PAPER"}),
            discovery,
        );
        assert_eq!(found["matched_count"], 1);
        assert_eq!(found["items"][0]["key"], "fixture://paper");
    }

    #[test]
    fn malformed_or_ambiguous_selection_is_not_silently_substituted() {
        let discovery = catalog();
        assert!(Request::parse(json!({"action":"discover","server":"fixture","limit":0})).is_err());
        assert!(
            Request::parse(json!({"action":"discover","server":"fixture","cursor":"bad"}))
                .unwrap()
                .project(discovery.clone())
                .is_err()
        );
        assert!(
            Request::parse(
                json!({"action":"describe","server":"fixture","kind":"resource","key":"paper"})
            )
            .unwrap()
            .project(discovery.clone())
            .is_err(),
            "resource selection requires its URI, not a potentially duplicated name"
        );
        let mut ambiguous = discovery;
        ambiguous.resources.push(ambiguous.resources[0].clone());
        assert!(Request::parse(json!({"action":"describe","server":"fixture","kind":"resource","key":"fixture://paper"}))
            .unwrap().project(ambiguous).is_err());
    }

    #[test]
    fn describe_checks_selected_references_without_breaking_catalog_pagination() {
        let mut discovery = catalog();
        let recursive = json!({"type":"object", "properties":{"child":{"$ref":"#"}},
            "examples":[{"$ref":"https://example.invalid/ordinary-data"}]});
        discovery.tools[0]["inputSchema"] = recursive.clone();
        discovery
            .tools
            .push(json!({"name":"broken","inputSchema":{"type":"object",
            "properties":{"value":{"$ref":"#/$defs/missing"}}}}));
        let page = project(
            json!({"action":"discover","server":"fixture","kind":"tool"}),
            discovery.clone(),
        );
        assert_eq!(page["matched_count"], 2);
        assert!(!page.to_string().contains("inputSchema"));
        let selected = project(
            json!({"action":"describe","server":"fixture","kind":"tool","key":"echo"}),
            discovery.clone(),
        );
        assert_eq!(selected["descriptor"]["inputSchema"], recursive);
        let error = Request::parse(
            json!({"action":"describe","server":"fixture","kind":"tool","key":"broken"}),
        )
        .unwrap()
        .project(discovery.clone())
        .unwrap_err()
        .to_string();
        assert!(error.contains("broken inputSchema"), "{error}");
        assert!(error.contains("missing"), "{error}");
        discovery.tools[1]["inputSchema"] = json!({"type":"object"});
        let corrected = project(
            json!({"action":"describe","server":"fixture","kind":"tool","key":"broken"}),
            discovery,
        );
        assert_eq!(
            corrected["descriptor"]["inputSchema"],
            json!({"type":"object"})
        );
        for result in [page, selected, corrected] {
            assert!(result.get("catalog_revision").is_none());
            assert!(result.get("usage").is_none());
        }
    }
}
