//! Check declarations without rewriting references or fetching network/files.
use crate::{McpError, Result};
use referencing::{Draft, Registry, ResourceRef, Uri};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, OnceLock},
};

type Checked = std::result::Result<(), String>;
static CHECKS: OnceLock<Mutex<HashMap<[u8; 32], Checked>>> = OnceLock::new();

struct MissingResources(Arc<Mutex<HashSet<String>>>);
impl referencing::Retrieve for MissingResources {
    fn retrieve(
        &self,
        uri: &Uri<String>,
    ) -> std::result::Result<Value, Box<dyn std::error::Error + Send + Sync>> {
        // Indexing includes unused definitions. Record missing resources now;
        // reject them only if reached below. This callback never performs I/O.
        self.0
            .lock()
            .expect("local schema index lock")
            .insert(uri.as_str().into());
        Ok(Value::Bool(false))
    }
}

fn check(schema: &Value) -> Checked {
    let resource = ResourceRef::from_contents(schema);
    // MCP supplies an embedded document, not a retrieval URI. Let the library
    // assign its anonymous hierarchical base; resolve the root $id exactly once,
    // so relative root/nested identifiers keep their normal URI relationships.
    let base = "";
    let missing = Arc::new(Mutex::new(HashSet::new()));
    let registry = Registry::new()
        .retriever(MissingResources(missing.clone()))
        .add(base, resource)
        .map_err(|error| error.to_string())?
        .prepare()
        .map_err(|error| error.to_string())?;
    let missing = missing.lock().expect("local schema index lock");
    let resolver = registry
        .resolver(referencing::uri::from_str(base).map_err(|error| error.to_string())?)
        .in_subresource(resource)
        .map_err(|error| error.to_string())?;
    let mut pending = vec![(schema, resolver, resource.draft())];
    let mut seen = HashSet::new();
    while let Some((value, resolver, inherited)) = pending.pop() {
        let base = resolver.base_uri();
        if missing.contains(base.as_str()) {
            return Err(format!(
                "referenced resource {base} is absent from the declaration"
            ));
        }
        let owner = resolver.lookup("").map_err(|error| error.to_string())?;
        let draft = inherited.detect(owner.contents()).detect(value);
        if draft == Draft::Unknown {
            return Err("unsupported JSON Schema dialect in a referenced resource".into());
        }
        if !value.is_object() && !value.is_boolean() {
            return Err("reference target must be a JSON Schema object or boolean".into());
        }
        // A reference graph is checked once without expanding recursive data
        // definitions into an ever-growing model declaration.
        if !seen.insert((base.to_string(), value as *const Value as usize, draft)) {
            continue;
        }
        for keyword in ["$ref", "$dynamicRef", "$recursiveRef"] {
            if !draft.is_known_keyword(keyword) {
                continue;
            }
            if let Some(reference) = value.get(keyword) {
                let reference = reference
                    .as_str()
                    .ok_or_else(|| format!("{keyword} must be a URI reference string"))?;
                let target = if keyword == "$recursiveRef" && reference == "#" {
                    resolver.lookup_recursive_ref()
                } else {
                    resolver.lookup(reference)
                }
                .map_err(|error| error.to_string())?;
                pending.push(target.into_inner());
            }
        }
        // Drafts before 2019-09 ignore siblings of $ref. Definition containers
        // are indexed by the library, but are only consumed when referenced.
        if matches!(draft, Draft::Draft4 | Draft::Draft6 | Draft::Draft7)
            && value.get("$ref").is_some()
        {
            continue;
        }
        for child in draft.subresources_of(value) {
            let definition = ["$defs", "definitions"].iter().any(|key| {
                value
                    .get(key)
                    .and_then(Value::as_object)
                    .is_some_and(|definitions| {
                        definitions.values().any(|entry| std::ptr::eq(entry, child))
                    })
            });
            if !definition {
                let child = draft.detect(child).create_resource_ref(child);
                let nested = resolver
                    .in_subresource(child)
                    .map_err(|error| error.to_string())?;
                pending.push((child.contents(), nested, child.draft()));
            }
        }
    }
    Ok(())
}

/// Check reachable references in the declared dialect (2020-12 by default).
/// This is reference binding, not validation of tool arguments or constraints.
/// The disposable cache contains only checks of identical bytes;
/// the MCP discovery store remains authoritative for tool versions and owners.
/// No remote or local-file retriever is enabled, even for an absolute `$id`.
pub fn check_schema_references(schema: &Value) -> Result<()> {
    let key = Sha256::digest(serde_json::to_vec(schema)?).into();
    let cache = CHECKS.get_or_init(Mutex::default);
    if let Ok(checks) = cache.lock() {
        if let Some(result) = checks.get(&key) {
            return result.clone().map_err(schema_error);
        }
    }
    let result = check(schema);
    if let Ok(mut checks) = cache.lock() {
        // Observations are cheap to discard and never pin an old declaration.
        if checks.len() >= 256 {
            checks.clear();
        }
        checks.insert(key, result.clone());
    }
    result.map_err(schema_error)
}

fn schema_error(message: String) -> McpError {
    McpError::Protocol(format!("unusable JSON Schema declaration: {message}; referenced schemas must be present in the declaration (network and file retrieval are disabled)"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn schemas_keep_dialect_scopes_anchors_and_recursive_graphs() {
        for schema in [
            json!({"$schema":"http://json-schema.org/draft-07/schema#","type":"object",
                "definitions":{"text":{"type":"string"}},"properties":{"value":{"$ref":"#/definitions/text"}}}),
            json!({"type":"object","$defs":{"a/b c":{"type":"string"}},
                "properties":{"value":{"$ref":"#/$defs/a~1b%20c"}}}),
            json!({"type":"object","$dynamicAnchor":"node","properties":{"child":{"$dynamicRef":"#node"}}}),
            json!({"type":"object","properties":{"node":{"$ref":"#/$defs/a"}},"$defs":{
                "a":{"type":"object","properties":{"child":{"$ref":"#/$defs/b"}}},
                "b":{"type":"object","properties":{"child":{"$ref":"#/$defs/a"}}}}}),
        ] {
            check_schema_references(&schema).unwrap();
        }
    }

    #[test]
    fn annotation_data_and_unreachable_definitions_do_not_fetch_resources() {
        for reference in [
            "https://example.invalid/unused",
            "https://example.invalid/unused#missing",
            "https://example.invalid/unused#/$defs/missing",
            "#missing",
            "#/$defs/missing",
        ] {
            let schema = json!({"type":"object", "examples":[{"$ref":"https://example.invalid/data"}],
                "default":{"$ref":"file:///not-a-schema"},
                "$defs":{"unused":{"$ref":reference}}});
            check_schema_references(&schema).unwrap();
        }
    }

    #[test]
    fn relative_resource_identifiers_work_without_a_retrieval_uri() {
        for id in [None, Some("schema.json"), Some("nested/schema.json")] {
            let mut schema = json!({"type":"object",
                "$defs":{"child":{"$id":"child.json","$anchor":"item","type":"object",
                    "properties":{"next":{"$ref":"#item"}}}},
                "properties":{"child":{"$ref":"child.json#item"}}});
            if let Some(id) = id {
                schema["$id"] = json!(id);
            }
            check_schema_references(&schema).unwrap();
        }
    }

    #[test]
    fn reference_siblings_follow_the_declared_draft() {
        let mut schema = json!({"$schema":"http://json-schema.org/draft-07/schema#",
            "$ref":"#/definitions/value", "definitions":{"value":{"type":"object"}},
            "properties":{"ignored":{"$ref":"#missing"}}});
        check_schema_references(&schema).unwrap();
        schema["$schema"] = json!("https://json-schema.org/draft/2020-12/schema");
        assert!(check_schema_references(&schema).is_err());
    }

    #[test]
    fn missing_references_and_unknown_dialects_are_explicit_errors() {
        for reference in [
            "#/$defs/missing",
            "#missing",
            "https://example.invalid/schema",
            "file:///not-a-schema",
        ] {
            let schema = json!({"type":"object","properties":{"value":{"$ref":reference}}});
            let error = check_schema_references(&schema).unwrap_err().to_string();
            assert!(error.contains("declaration"), "{error}");
        }
        assert!(check_schema_references(
            &json!({"$schema":"https://example.invalid/unknown-dialect","type":"object"})
        )
        .is_err());
    }
}
