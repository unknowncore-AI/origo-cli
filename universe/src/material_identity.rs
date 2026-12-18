//! A neutral understanding of one retained original version, selected at the
//! reader's cut. Relations and immutable overview versions remain its authority.
use crate::{category::json, ObjectRef};
use serde_json::{json, Map, Value};
use std::{borrow::Cow, collections::BTreeMap};

// Knowledge v1 recorded identity(None): SHA-256 of canonical JSON `null`.
const NEUTRAL_CONTEXT_KEY: &str =
    "74234e98afe7498fb5daf1f36ac2d78acc339464f950703b8c019892f982b90b";

fn neutral<'a>(
    kind: &str,
    metadata: &'a BTreeMap<String, Value>,
) -> Option<&'a Map<String, Value>> {
    let context_is_neutral = match metadata.get("request_context") {
        Some(context) => context.is_null(),
        None => metadata.get("context_key").and_then(Value::as_str) == Some(NEUTRAL_CONTEXT_KEY),
    };
    if kind != "material_overview" || !context_is_neutral {
        return None;
    }
    metadata.get("material_identity")?.as_object()
}

pub(crate) fn project(metadata: &BTreeMap<String, Value>, overview: &ObjectRef) -> Option<Value> {
    let identity = neutral("material_overview", metadata)?;
    let mut result = json!({"overview_ref":overview});
    for field in ["title", "material_type"] {
        if let Some(value) = identity.get(field).and_then(Value::as_str) {
            if !value.trim().is_empty() {
                result[field] = json!(value);
            }
        }
    }
    if let Some(tags) = identity.get("tags").and_then(Value::as_array) {
        if tags.iter().all(Value::is_string) {
            result["tags"] = json!(tags);
        }
    }
    Some(result)
}

/// Identity fields must remain searchable even when the retained overview body
/// is longer than the bounded body index. Original title/body bytes stay intact.
pub(crate) fn indexed_title<'a>(
    title: &'a str,
    kind: &str,
    metadata: &BTreeMap<String, Value>,
) -> Cow<'a, str> {
    let mut extra = neutral(kind, metadata)
        .and_then(|identity| identity.get("title"))
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty() && *value != title)
        .into_iter().collect::<Vec<_>>();
    if matches!(kind, "note" | "topic") {
        if let Some(aliases) = metadata.get("document_profile").and_then(|profile| profile.get("aliases")).and_then(Value::as_array) {
            extra.extend(aliases.iter().filter_map(Value::as_str).filter(|alias| !alias.trim().is_empty() && *alias != title));
        }
    }
    if extra.is_empty() { Cow::Borrowed(title) }
    else { Cow::Owned(format!("{title}\n{}", extra.join("\n"))) }
}

pub(crate) fn indexed_body<'a>(
    body: &'a str,
    kind: &str,
    metadata: &BTreeMap<String, Value>,
) -> Cow<'a, str> {
    if matches!(kind, "note" | "topic") {
        fn text(output: &mut String, value: &str) {
            if !value.is_empty() {
                if !output.is_empty() { output.push('\n'); }
                output.push_str(value);
            }
        }
        fn scalar(output: &mut String, value: &Value) {
            match value {
                Value::String(value) => text(output, value),
                Value::Null | Value::Bool(_) | Value::Number(_) => text(output, &value.to_string()),
                _ => {}
            }
        }
        fn conditions(output: &mut String, value: &Value) {
            match value {
                Value::Object(fields) => {
                    // Exact refs are graph identities, including a ref nested
                    // inside a condition. Their opaque IDs are never prose.
                    if fields.len() == 3 && ["origin", "object_id", "version_id"].iter()
                        .all(|key| fields.get(*key).is_some_and(Value::is_string)) { return; }
                    for (name, value) in fields {
                        text(output, name);
                        conditions(output, value);
                    }
                }
                Value::Array(values) => for value in values { conditions(output, value); },
                value => scalar(output, value),
            }
        }
        if let Some(profile) = metadata.get("document_profile") {
            let mut scientific = String::new();
            if let Some(summary) = profile.get("summary").and_then(Value::as_str) {
                text(&mut scientific, summary);
            }
            if let Some(properties) = profile.get("properties").and_then(Value::as_array) {
                for property in properties {
                    for field in ["name", "unit"] {
                        if let Some(value) = property.get(field).and_then(Value::as_str) {
                            text(&mut scientific, value);
                        }
                    }
                    if let Some(value) = property.get("value") { scalar(&mut scientific, value); }
                    if let Some(value) = property.get("conditions") { conditions(&mut scientific, value); }
                    // Property sources retain their exact refs in metadata and
                    // relations; they do not enter this lexical projection.
                }
            }
            if !scientific.is_empty() { return Cow::Owned(format!("{body}\n{scientific}")); }
        }
    }
    let Some(identity) = neutral(kind, metadata) else {
        return Cow::Borrowed(body);
    };
    let mut terms = Vec::new();
    if let Some(kind) = identity.get("material_type").and_then(Value::as_str) {
        terms.push(kind);
    }
    if let Some(tags) = identity.get("tags").and_then(Value::as_array) {
        terms.extend(tags.iter().filter_map(Value::as_str));
    }
    if terms.is_empty() {
        Cow::Borrowed(body)
    } else {
        Cow::Owned(format!("{}\n{body}", terms.join("\n")))
    }
}

pub(crate) fn has_identity(pg: bool, version: &str) -> String {
    if pg {
        format!("jsonb_typeof({version}.metadata::jsonb->'material_identity')='object'")
    } else {
        format!("json_type({version}.metadata,'$.material_identity')='object'")
    }
}

/// Only an explicitly neutral, scope-compatible overview can enrich an original.
/// A user-wide original is never labelled by an arbitrary project's private view.
pub(crate) fn join(
    pg: bool,
    owner: &str,
    version: &str,
    alias: &str,
    scope: usize,
    through: usize,
) -> String {
    format!(
        "LEFT JOIN versions {alias} ON {alias}.seq={}",
        selection(pg, owner, version, scope, through, None)
    )
}

fn selection(
    pg: bool,
    owner: &str,
    version: &str,
    scope: usize,
    through: usize,
    representation: Option<&str>,
) -> String {
    let parameter = |at| {
        format!(
            "{}{at}{}",
            if pg { "$" } else { "?" },
            if pg { "::text" } else { "" }
        )
    };
    let reader = |field| json(&parameter(scope), &[field], pg);
    let field = |column: &str, name| json(column, &[name], pg);
    let same = if pg { "IS NOT DISTINCT FROM" } else { "IS" };
    let context = if pg {
        "iv.metadata::jsonb->'request_context'"
    } else {
        "json_type(iv.metadata,'$.request_context')"
    };
    let neutral = format!(
        "({context}={} OR ({context} IS NULL AND {}='{NEUTRAL_CONTEXT_KEY}'))",
        if pg { "'null'::jsonb" } else { "'null'" },
        json("iv.metadata", &["context_key"], pg)
    );
    let exact = format!(
        "{}={}",
        reader("exact_scope"),
        if pg { "'true'" } else { "1" }
    );
    let own_project = field("io.scope", "project_id");
    let reader_project = reader("project_id");
    let original_project = field(&format!("{owner}.scope"), "project_id");
    let scope_match = format!("{}={} AND {}={} AND (CASE WHEN {exact}
        THEN {own_project} {same} {reader_project}
        ELSE ({own_project} IS NULL OR {own_project}=COALESCE({reader_project},{original_project})) END)",
        field("io.scope", "user_id"), reader("user_id"),
        field("io.scope", "workspace_id"), reader("workspace_id"));
    let material = |name| json("iv.metadata", &["material_ref", name], pg);
    let parsed = representation
        .map(|version| {
            ["origin", "object_id", "version_id"]
                .iter()
                .map(|field| {
                    format!(
                        "{}={version}.{field}",
                        json("iv.metadata", &["representation_ref", field], pg)
                    )
                })
                .collect::<Vec<_>>()
                .join(" AND ")
        })
        .unwrap_or_else(|| "1=1".into());
    let cut = format!("{}{through}", if pg { "$" } else { "?" });
    format!(
        "(SELECT iv.seq
        FROM relations ir JOIN versions iv ON iv.origin=ir.origin AND iv.version_id=ir.version_id
        JOIN objects io ON io.origin=iv.origin AND io.object_id=iv.object_id
        WHERE ir.target_origin={version}.origin AND ir.target_object={version}.object_id
          AND ir.target_version={version}.version_id AND ir.predicate='derived_from'
          AND io.kind='material_overview' AND {neutral}
          AND {}={version}.origin AND {}={version}.object_id AND {}={version}.version_id
          AND {scope_match} AND {} AND {parsed} AND iv.seq<={cut}
          AND iv.revision=(SELECT MAX(iw.revision) FROM versions iw
              WHERE iw.origin=iv.origin AND iw.object_id=iv.object_id AND iw.seq<={cut})
        ORDER BY CASE WHEN {own_project} IS NULL THEN 0 ELSE 1 END DESC,iv.seq DESC LIMIT 1)",
        material("origin"),
        material("object_id"),
        material("version_id"),
        crate::category::is_original(owner)
    )
}

/// Parsed records pin both the original and the representation version. The
/// original's newer overview for another parser revision cannot annotate them.
pub(crate) fn parsed_join(pg: bool, alias: &str, scope: usize, through: usize) -> String {
    let fields = ["origin", "object_id", "version_id"];
    let parent = fields
        .iter()
        .map(|field| {
            let part = json("v.metadata", &["representation_ref", field], pg);
            format!("prv.{field}=CASE WHEN o.kind='representation' THEN v.{field} ELSE {part} END")
        })
        .collect::<Vec<_>>()
        .join(" AND ");
    let source = fields
        .iter()
        .map(|field| {
            format!(
                "pmv.{field}={}",
                json("prv.sources", &["0", "ref", field], pg)
            )
        })
        .collect::<Vec<_>>()
        .join(" AND ");
    let part = fields
        .iter()
        .map(|field| {
            format!(
                "pmv.{field}={}",
                json("v.metadata", &["material_ref", field], pg)
            )
        })
        .collect::<Vec<_>>()
        .join(" AND ");
    let count = if pg {
        "jsonb_array_length(prv.sources::jsonb)"
    } else {
        "json_array_length(prv.sources)"
    };
    let parent_visible = crate::category::visible(pg, "pro", scope);
    let original_visible = crate::category::visible(pg, "pmo", scope);
    let selected = selection(pg, "pmo", "pmv", scope, through, Some("prv"));
    let cut = format!("{}{through}", if pg { "$" } else { "?" });
    format!(
        "LEFT JOIN versions {alias} ON {alias}.seq=(SELECT {selected}
        FROM versions prv JOIN objects pro ON pro.origin=prv.origin AND pro.object_id=prv.object_id
        JOIN versions pmv ON {source}
        JOIN objects pmo ON pmo.origin=pmv.origin AND pmo.object_id=pmv.object_id
        WHERE o.kind IN ('representation','representation_part') AND {parent}
          AND pro.kind='representation' AND {count}=1
          AND (o.kind='representation' OR ({part}))
          AND {parent_visible} AND {original_visible} AND prv.seq<={cut} AND pmv.seq<={cut})"
    )
}
