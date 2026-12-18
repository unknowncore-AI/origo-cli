use crate::Result;
use aros_protocol::{Message, RunEvent, ToolCall, ToolResult};
use aros_storage::{params, Connection, Sql};
use serde_json::{json, Value};

pub(crate) mod preparation;

fn text(value: &Value) -> Option<&str> {
    value.as_str().filter(|value| !value.contains('\0'))
}

fn message_value(value: &Value) -> Value {
    let mut extensions = json!({});
    if let Some(partial) = value.pointer("/provider_extensions/_aros_output_continuation") {
        extensions["_aros_output_continuation"] = json!({"progressed":partial["progressed"].as_bool()});
    }
    if let Some(observation) = value.pointer("/provider_extensions/aros/observation").and_then(text) {
        extensions["aros"] = json!({"observation":observation});
    }
    json!({
        "message_id":text(&value["message_id"]),
        "role":text(&value["role"]),
        "tool_call_id":text(&value["tool_call_id"]),
        "tool_call_count":value["tool_calls"].as_array().map_or(0, Vec::len),
        "provider_extensions":extensions
    })
}

pub(crate) fn message(value: &Message) -> Result<String> {
    let mut index = message_value(&json!({
        "message_id":value.message_id,
        "role":value.role,
        "tool_call_id":value.tool_call_id,
        "provider_extensions":{
            "aros":{"observation":value.provider_extensions.get("aros").and_then(|value| value.get("observation"))}
        }
    }));
    index["tool_call_count"] = json!(value.tool_calls.len());
    if let Some(partial) = value.provider_extensions.get("_aros_output_continuation") {
        index["provider_extensions"]["_aros_output_continuation"] = json!({"progressed":partial["progressed"].as_bool()});
    }
    Ok(index.to_string())
}

pub(crate) fn event(value: &RunEvent) -> Result<String> {
    let data = &value.data;
    let usage = ["/data/usage", "/data/usageMetadata", "/data/message/usage", "/data/delta/usage",
        "/data/response/usage", "/data/metadata/usage"].into_iter()
        .find_map(|path| data.pointer(path).filter(|value| !value.is_null()));
    let mut indexed = json!({
        "kind":value.kind,
        "occurred_at":value.occurred_at,
        "data":{
            "status":text(&data["status"]),
            "turn_id":text(&data["turn_id"]),
            "attempt_id":text(&data["attempt_id"]),
            "initial_context_refresh":data["initial_context_refresh"].as_bool(),
            "message":message_value(&data["message"])
        },
        "usage_json":usage.map(Value::to_string)
    });
    if data.get("import_source").is_some() {
        indexed["data"]["import_source"] = json!({});
    }
    Ok(indexed.to_string())
}

pub(crate) fn tool(call: &ToolCall, result: Option<&ToolResult>) -> Result<String> {
    tool_fields(&call.name, &call.arguments, result.map(|value| value.is_error),
        result.map(|value| serde_json::to_string(&value.assets)).transpose()?)
}

fn tool_fields(name: &str, arguments: &Value, is_error: Option<bool>, assets_json: Option<String>) -> Result<String> {
    let title = ["/query", "/queries/0", "/question", "/request", "/title", "/path", "/url",
        "/sources/0", "/sources/0/url", "/sources/0/path"].into_iter()
        .find_map(|path| arguments.pointer(path).and_then(Value::as_str))
        .map(|value| value.chars().take(240).collect::<String>());
    Ok(json!({
        "name":(!name.contains('\0')).then_some(name),
        "name_json":serde_json::to_string(name)?,
        "arguments":{"action":text(&arguments["action"])},
        "title_json":title.map(|value| serde_json::to_string(&value)).transpose()?,
        "is_error":is_error,
        "assets_json":assets_json
    }).to_string())
}

pub(crate) fn command(value: &Value) -> String {
    json!({"op":text(&value["op"]), "request":{
        "session_id":text(&value["request"]["session_id"]),
        "scope":{"user_id":text(&value["request"]["scope"]["user_id"]),
            "workspace_id":text(&value["request"]["scope"]["workspace_id"])}
    }}).to_string()
}

pub(crate) fn job_result(value: &Value) -> String {
    json!({
        "origin_run_id":text(&value["origin_run_id"]),
        "delivered_to_run_id":text(&value["delivered_to_run_id"]),
        "message_id":text(&value["message_id"]),
        "scope":{"user_id":text(&value["scope"]["user_id"])},
        "domain":{"session_id":text(&value["domain"]["session_id"])}
    }).to_string()
}

pub(crate) fn model_operation(value: &Value) -> String {
    json!({"scope":{"user_id":text(&value["scope"]["user_id"])}}).to_string()
}

pub(crate) fn job_command(value: &Value) -> String {
    let origins = ["items", "active_executions"].into_iter()
        .filter_map(|field| value[field].as_array()).flatten()
        .filter_map(|item| text(&item["origin_run_id"]))
        .collect::<std::collections::BTreeSet<_>>();
    json!({"origin_run_id":text(&value["origin_run_id"]),"page_origin_run_ids":origins}).to_string()
}

pub(crate) fn add_columns(db: &Connection) -> Result<()> {
    for table in ["events", "tool_calls", "run_messages", "command_receipts", "job_results", "model_operations", "job_delivery_commands"] {
        let present: bool = db.query_row(Sql::new("content index column",
            &format!("SELECT EXISTS(SELECT 1 FROM pragma_table_info('{table}') WHERE name='index_data')"),
            &format!("SELECT EXISTS(SELECT 1 FROM information_schema.columns WHERE table_schema=current_schema() AND table_name='{table}' AND column_name='index_data')")),
            [], |row| row.get(0))?;
        if !present {
            let sql = format!("ALTER TABLE {table} ADD COLUMN index_data TEXT");
            db.execute_batch(Sql::new("add content index", &sql, &sql))?;
        }
    }
    Ok(())
}

pub(crate) fn upgrade(db: &Connection, imported: bool) -> Result<()> {
    if db.is_postgres() {
        if imported {
            backfill(db)?;
            preparation::create_indexes(db)?;
        } else {
            preparation::finish(db)?;
        }
    }
    db.execute_batch(Sql::new("content index schema version",
        "UPDATE harness_meta SET value='7' WHERE key='schema_version'",
        "UPDATE harness_meta SET value='7' WHERE key='schema_version'"))?;
    Ok(())
}

fn backfill(db: &Connection) -> Result<()> {
    for (table, key, ordinal, body, result) in [
        ("events", "run_id", "seq", "event", "NULL"),
        ("tool_calls", "tool_call_id", "0", "call", "result"),
        ("run_messages", "run_id", "ordinal", "body", "NULL"),
        ("command_receipts", "command_id", "0", "request", "NULL"),
        ("job_results", "delivery_id", "0", "payload", "NULL"),
        ("model_operations", "operation_key", "0", "request", "NULL"),
        ("job_delivery_commands", "command_id", "0", "response", "NULL"),
    ] {
        let mut after = String::new();
        let mut position = -1_i64;
        let query = |a: &str, b: &str| {
            let cursor = if ordinal == "0" { format!("{key}>{a}") } else { format!("({key},{ordinal})>({a},{b})") };
            format!("SELECT {key},{ordinal},{body},{result} FROM {table} WHERE index_data IS NULL AND {cursor} ORDER BY {key},2 LIMIT 64")
        };
        let sqlite = query("?1", "?2");
        let postgres = query("$1", "$2");
        let select = Sql::new("content index backfill", &sqlite, &postgres);
        loop {
            let rows = if ordinal == "0" {
                db.query(select, [&after])?
            } else {
                db.query(select, params![after, position])?
            };
            if rows.is_empty() { break; }
            for row in rows {
                after = row.get(0)?;
                position = row.get(1)?;
                let raw: String = row.get(2)?;
                let result: Option<String> = row.get(3)?;
                let index = project(table, &raw, result.as_deref())?;
                db.execute(Sql::new("save content index",
                    &format!("UPDATE {table} SET index_data=?3 WHERE {key}=?1 AND {ordinal}=?2"),
                    &format!("UPDATE {table} SET index_data=$3 WHERE {key}=$1 AND {ordinal}=$2")), params![after, position, index])?;
            }
        }
    }
    Ok(())
}

fn project(table: &str, raw: &str, result: Option<&str>) -> Result<String> {
    Ok(match table {
        "events" => event(&serde_json::from_str(raw)?)?,
        "run_messages" => message(&serde_json::from_str(raw)?)?,
        "command_receipts" => command(&serde_json::from_str(raw)?),
        "job_results" => job_result(&serde_json::from_str(raw)?),
        "model_operations" => model_operation(&serde_json::from_str(raw)?),
        "job_delivery_commands" => job_command(&serde_json::from_str(raw)?),
        "tool_calls" => {
            let result: Option<Value> = result.map(serde_json::from_str).transpose()?;
            let call: Value = serde_json::from_str(raw)?;
            let name = call["name"].as_str().ok_or_else(|| crate::HarnessError::Configuration("Saved tool call has no name".into()))?;
            tool_fields(name, &call["arguments"], result.as_ref().and_then(|value| value["is_error"].as_bool()),
                result.as_ref().and_then(|value| value.get("assets")).map(Value::to_string))?
        }
        _ => return Err(crate::HarnessError::Configuration("unknown content index table".into())),
    })
}
