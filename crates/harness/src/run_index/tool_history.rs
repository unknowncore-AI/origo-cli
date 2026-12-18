//! Read saved tool calls without hydrating Run context or tool I/O.
use super::*;
use aros_storage::{params, Connection, OptionalExtension, Row};

fn text_field(postgres: bool, field: &str) -> String {
    let (kind, value) = if postgres {
        let path = field.replace('.', ",").replace("[0]", ",0");
        (format!("jsonb_typeof(t.index_data::jsonb#>'{{{path}}}')='string'"),
         format!("t.index_data::jsonb#>>'{{{path}}}'"))
    } else {
        (format!("json_type(t.call,'$.{field}')='text'"), format!("json_extract(t.call,'$.{field}')"))
    };
    format!("CASE WHEN {kind} THEN SUBSTR({value},1,240) END")
}

fn projection(postgres: bool, sequence: &str) -> String {
    let name = if postgres { "t.index_data::jsonb->>'name_json'" } else { "json_extract(t.call,'$.name')" };
    let title = if postgres { "t.index_data::jsonb->>'title_json'".into() } else {
        let fields = ["query", "queries[0]", "question", "request", "title", "path", "url", "sources[0]", "sources[0].url", "sources[0].path"]
            .iter().map(|key| text_field(false, &format!("arguments.{key}"))).collect::<Vec<_>>().join(",");
        format!("COALESCE({fields})")
    };
    let error = if postgres { "(t.index_data::jsonb->>'is_error')::boolean" }
        else { "json_extract(t.result,'$.is_error')" };
    format!("{sequence},t.run_id,t.turn_id,t.tool_call_id,{name},{},{title},t.status,{error}",
        text_field(postgres, "arguments.action"))
}

fn entries(rows: Vec<Row>, postgres: bool) -> Result<Vec<RunToolHistoryEntry>> {
    let decode = |value: String| -> Result<String> {
        if postgres { Ok(serde_json::from_str(&value)?) } else { Ok(value) }
    };
    rows.into_iter().map(|row| Ok(RunToolHistoryEntry {
        sequence: row.get(0)?, run_id: row.get(1)?, turn_id: row.get(2)?, tool_call_id: row.get(3)?,
        name: decode(row.get(4)?)?, action: row.get(5)?,
        title: row.get::<_, Option<String>>(6)?.map(&decode).transpose()?,
        status: row.get(7)?, is_error: row.get(8)?,
    })).collect()
}

pub(super) fn page_tools(db: &Connection, run_id: &str, events: &[RunEvent]) -> Result<Vec<RunToolHistoryEntry>> {
    let ids = events.iter().filter_map(|event| match event.kind {
        RunEventKind::ToolCompleted => event.data.get("result")?.get("tool_call_id"),
        RunEventKind::MessageAdded => event.data.get("message")?.get("tool_call_id"),
        _ => None,
    }).filter_map(serde_json::Value::as_str).collect::<std::collections::BTreeSet<_>>();
    if ids.is_empty() { return Ok(Vec::new()); }
    let count = ids.len();
    let query = |postgres| {
        let parameter = |index| if postgres { format!("${index}") } else { format!("?{index}") };
        let keys = (2..=count+1).map(parameter).collect::<Vec<_>>().join(",");
        let sequence = if postgres { "t.row_order" } else { "t.rowid" };
        format!("SELECT {} FROM tool_calls t WHERE t.run_id={} AND t.tool_call_id IN ({keys}) ORDER BY {sequence}",
            projection(postgres, sequence), parameter(1))
    };
    let mut parameters = vec![Cell::Text(run_id.into())];
    parameters.extend(ids.into_iter().map(|id| Cell::Text(id.into())));
    entries(db.query(Sql::new("history tool identities", &query(false), &query(true)), parameters)?, db.is_postgres())
}

fn listing(postgres: bool, named: bool, exclude_observers: bool, count: u32) -> String {
    // The store upgrades old snapshots and keeps messages/results in separate
    // tables. This join reads only Run metadata; named pages seek tools_by_name.
    let parameter = |index| if postgres { format!("${index}") } else { format!("?{index}") };
    let field = |path: &str| if postgres {
        format!("r.snapshot::jsonb#>>'{{spec,{}}}'", path.replace('.', ","))
    } else { format!("json_extract(r.snapshot,'$.spec.{path}')") };
    let name = if postgres { "t.index_data::jsonb->>'name_json'" } else { "json_extract(t.call,'$.name')" };
    let sequence = if postgres { "t.row_order" } else { "t.rowid" };
    let filter = if named { format!(" AND {name}={}", parameter(5)) } else { String::new() };
    let observers = if exclude_observers {
        format!(" AND COALESCE({},'standalone')<>'observer'", field("domain.kind"))
    } else { String::new() };
    let candidates = format!("SELECT {sequence} AS sequence,t.tool_call_id FROM tool_calls t JOIN runs r ON r.run_id=t.run_id \
        WHERE {}={} AND {}={} AND {}={} AND {sequence}<{}{filter}{observers} ORDER BY {sequence} DESC LIMIT {count}",
        field("scope.user_id"), parameter(1), field("scope.workspace_id"), parameter(2),
        field("domain.session_id"), parameter(3), parameter(4));
    format!("SELECT {} \
        FROM ({candidates}) page JOIN tool_calls t ON t.tool_call_id=page.tool_call_id ORDER BY page.sequence DESC",
        projection(postgres, "page.sequence"))
}

fn statistics(postgres: bool, named: bool, exclude_observers: bool) -> String {
    let parameter = |index| if postgres { format!("${index}") } else { format!("?{index}") };
    let field = |path: &str| if postgres {
        format!("r.snapshot::jsonb#>>'{{spec,{}}}'", path.replace('.', ","))
    } else { format!("json_extract(r.snapshot,'$.spec.{path}')") };
    let name = if postgres { "t.index_data::jsonb->>'name_json'" } else { "json_extract(t.call,'$.name')" };
    let filter = if named { format!(" AND {name}={}", parameter(4)) } else { String::new() };
    let observers = if exclude_observers {
        format!(" AND COALESCE({},'standalone')<>'observer'", field("domain.kind"))
    } else { String::new() };
    let scoped = format!("SELECT r.run_id FROM runs r WHERE {}={} AND {}={} AND {}={}{observers}",
        field("scope.user_id"), parameter(1), field("scope.workspace_id"), parameter(2),
        field("domain.session_id"), parameter(3));
    let tools = if postgres { "tool_calls t" } else { "tool_calls t INDEXED BY tools_statistics" };
    let error = if postgres { "(t.index_data::jsonb->>'is_error')::boolean=true" }
        else { "json_extract(t.result,'$.is_error')=1" };
    // Keep the error expression in an index predicate, not an aggregate over
    // result bodies. Both counts use only the compact statistics index.
    let counts = |extra: &str| format!("SELECT t.run_id,t.status,COUNT(*) AS count \
        FROM scoped s JOIN {tools} ON t.run_id=s.run_id WHERE 1=1{filter}{extra} GROUP BY t.run_id,t.status");
    format!("WITH scoped AS ({scoped}), totals AS ({}), errors AS ({}) \
        SELECT totals.run_id,totals.status,totals.count,COALESCE(errors.count,0) \
        FROM totals LEFT JOIN errors ON errors.run_id=totals.run_id AND errors.status=totals.status",
        counts(""), counts(&format!(" AND {error}")))
}

impl Harness {
    pub fn tool_statistics(&self, query: &RunToolStatisticsQuery) -> Result<RunToolStatistics> {
        if [&query.user_id, &query.workspace_id, &query.session_id].iter().any(|s| s.trim().is_empty())
            || query.name.as_ref().is_some_and(|s| s.trim().is_empty()) {
            return Err(HarnessError::InvalidRequest("Tool statistics require a research scope and a nonempty tool name".into()));
        }
        let mut parameters = vec![Cell::Text(query.user_id.clone()), Cell::Text(query.workspace_id.clone()),
            Cell::Text(query.session_id.clone())];
        let sqlite = statistics(false, query.name.is_some(), query.exclude_observers);
        let postgres = statistics(true, query.name.is_some(), query.exclude_observers);
        let connection = self.inner.store.reader()?;
        if let Some(name) = &query.name {
            parameters.push(Cell::Text(if connection.is_postgres() { serde_json::to_string(name)? } else { name.clone() }));
        }
        let rows = connection.query(Sql::new("saved tool statistics", &sqlite, &postgres), parameters)?;
        let mut runs = std::collections::BTreeMap::<String, ToolCallStatistics>::new();
        for row in rows {
            let value = runs.entry(row.get(0)?).or_default();
            let count: u64 = row.get(2)?;
            value.total += count;
            // An error result is still a returned/completed call, not a new status.
            value.errors += row.get::<_, u64>(3)?;
            value.statuses.insert(row.get(1)?, count);
        }
        Ok(RunToolStatistics { runs })
    }

    pub fn tool_history(&self, query: &RunToolHistoryQuery) -> Result<RunToolHistoryPage> {
        let limit = query.limit.unwrap_or(20);
        if !(1..=100).contains(&limit) || query.before == Some(0)
            || [&query.user_id, &query.workspace_id, &query.session_id].iter().any(|s| s.trim().is_empty())
            || query.name.as_ref().is_some_and(|s| s.trim().is_empty()) {
            return Err(HarnessError::InvalidRequest("Tool history requires a research scope, limit 1..100 and a positive cursor".into()));
        }
        let mut parameters = vec![Cell::Text(query.user_id.clone()), Cell::Text(query.workspace_id.clone()),
            Cell::Text(query.session_id.clone()), Cell::Integer(query.before.unwrap_or(i64::MAX as u64).min(i64::MAX as u64) as i64)];
        let sqlite = listing(false, query.name.is_some(), query.exclude_observers, limit + 1);
        let postgres = listing(true, query.name.is_some(), query.exclude_observers, limit + 1);
        let connection = self.inner.store.reader()?;
        if let Some(name) = &query.name {
            parameters.push(Cell::Text(if connection.is_postgres() { serde_json::to_string(name)? } else { name.clone() }));
        }
        let mut rows = connection.query(Sql::new("saved tool history page", &sqlite, &postgres), parameters)?;
        let more = rows.len() > limit as usize;
        rows.truncate(limit as usize);
        let items = entries(rows, connection.is_postgres())?;
        let next_before = if more { items.last().map(|item| item.sequence) } else { None };
        Ok(RunToolHistoryPage { items, next_before })
    }

    pub fn read_tool_call(&self, run_id: &str, tool_call_id: &str) -> Result<RunToolRecord> {
        let connection = self.inner.store.reader()?;
        let row = connection.query_row(Sql::new("saved tool call and result",
            "SELECT t.turn_id,t.status,t.call,t.result,json_extract(r.snapshot,'$.spec.working_directory') \
                FROM tool_calls t JOIN runs r ON r.run_id=t.run_id WHERE t.run_id=?1 AND t.tool_call_id=?2",
            "SELECT t.turn_id,t.status,t.call,t.result,r.snapshot::jsonb#>>'{spec,working_directory}' \
                FROM tool_calls t JOIN runs r ON r.run_id=t.run_id WHERE t.run_id=$1 AND t.tool_call_id=$2"),
            params![run_id, tool_call_id], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?,
                row.get::<_, String>(2)?, row.get::<_, Option<String>>(3)?, row.get::<_, Option<String>>(4)?)))
            .optional()?.ok_or_else(|| HarnessError::NotFound(tool_call_id.into()))?;
        Ok(RunToolRecord { run_id: run_id.into(), turn_id: row.0, status: row.1,
            call: serde_json::from_str(&row.2)?, result: row.3.map(|s| serde_json::from_str(&s)).transpose()?,
            working_directory: row.4.unwrap_or_else(|| ".".into()) })
    }
}
