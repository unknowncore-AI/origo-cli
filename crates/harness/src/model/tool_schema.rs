//! Lossless JSON Schema presentation for Chat-compatible tool declarations.
use serde_json::Value;

pub(super) fn chat_parameters(schema: &Value) -> Value {
    let mut projected = schema.clone();
    normalize_chat_parameters(&mut projected);
    projected
}

pub(super) fn normalize_chat_parameters(schema: &mut Value) {
    normalize_union_types(schema, true);
}

fn normalize_union_types(schema: &mut Value, parameter_root: bool) {
    let Some(object) = schema.as_object_mut() else {
        return;
    };
    // Function parameters retain their required root object declaration.
    if let Some(parent) = object
        .get("type")
        .and_then(types)
        .filter(|_| !parameter_root)
    {
        // Some Chat gateways reject type beside anyOf/oneOf. Remove it only
        // when every alternative already enforces that type: no constraints
        // are moved, weakened or inferred by resolving references.
        let redundant = ["anyOf", "oneOf"].iter().any(|keyword| {
            object
                .get(*keyword)
                .and_then(Value::as_array)
                .is_some_and(|branches| {
                    !branches.is_empty()
                        && branches.iter().all(|branch| {
                            // Older dialects ignore type alongside $ref. Keeping such
                            // declarations also preserves arbitrary reference targets.
                            !["$ref", "$dynamicRef", "$recursiveRef"]
                                .iter()
                                .any(|key| branch.get(*key).is_some())
                                && branch
                                    .get("type")
                                    .and_then(types)
                                    .is_some_and(|child| child & !parent == 0)
                        })
                })
        });
        if redundant {
            object.remove("type");
        }
    }
    // MFJS supports anyOf but not oneOf. They accept exactly the same values
    // when the alternatives' explicit type domains are pairwise disjoint.
    // Keep overlapping/unknown/reference domains and any existing anyOf intact.
    let disjoint = !object.contains_key("anyOf")
        && object
            .get("oneOf")
            .and_then(Value::as_array)
            .is_some_and(|branches| {
                !branches.is_empty()
                    && branches
                        .iter()
                        .try_fold(0, |seen, branch| {
                            if ["$ref", "$dynamicRef", "$recursiveRef"]
                                .iter()
                                .any(|key| branch.get(*key).is_some())
                            {
                                return None;
                            }
                            let child = branch.get("type").and_then(types)?;
                            (seen & child == 0).then_some(seen | child)
                        })
                        .is_some()
            });
    if disjoint {
        let branches = object.remove("oneOf").unwrap();
        object.insert("anyOf".into(), branches);
    }
    // Visit schemas, not annotation payloads such as default/examples/const,
    // nor property names that happen to match schema keywords.
    for keyword in [
        "properties",
        "patternProperties",
        "$defs",
        "definitions",
        "dependentSchemas",
        "dependencies",
    ] {
        if let Some(entries) = object.get_mut(keyword).and_then(Value::as_object_mut) {
            for child in entries.values_mut() {
                normalize_union_types(child, false);
            }
        }
    }
    for keyword in ["allOf", "anyOf", "oneOf", "prefixItems"] {
        if let Some(entries) = object.get_mut(keyword).and_then(Value::as_array_mut) {
            for child in entries {
                normalize_union_types(child, false);
            }
        }
    }
    for keyword in [
        "items",
        "additionalItems",
        "additionalProperties",
        "unevaluatedItems",
        "unevaluatedProperties",
        "contains",
        "propertyNames",
        "not",
        "if",
        "then",
        "else",
    ] {
        if let Some(child) = object.get_mut(keyword) {
            if let Some(items) = child.as_array_mut() {
                // Tuple-form items in older drafts.
                for item in items {
                    normalize_union_types(item, false);
                }
            } else {
                normalize_union_types(child, false);
            }
        }
    }
}

fn types(value: &Value) -> Option<u8> {
    match value {
        Value::String(kind) => match kind.as_str() {
            "null" => Some(1),
            "boolean" => Some(2),
            "object" => Some(4),
            "array" => Some(8),
            "integer" => Some(16),
            "number" => Some(16 | 32), // JSON Schema numbers include integers.
            "string" => Some(64),
            _ => None,
        },
        Value::Array(kinds) if !kinds.is_empty() => kinds.iter().try_fold(0, |mask, kind| {
            kind.as_str()
                .and_then(|_| types(kind))
                .map(|kind| mask | kind)
        }),
        _ => None,
    }
}
