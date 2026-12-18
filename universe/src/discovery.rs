//! One searchable research object per result, with its best exact content match.
//! The catalog cut fixes both source versions and ordering across pages.
use crate::*;
mod term_ranking;

#[cfg(all(test, feature = "test-scope-cost"))]
mod scope_cost;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiscoverRequest {
    pub scope: Scope,
    #[serde(default)]
    pub exact_scope: bool,
    pub query: String,
    /// Natural-language terms. Absent for the exact FTS/keyword contract.
    #[serde(default)]
    pub terms: Option<Vec<String>>,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default)]
    pub library_filter: Option<KnowledgeLibraryFilter>,
    #[serde(default)]
    pub include_history: bool,
    #[serde(default)]
    pub cursor: Option<String>,
    #[serde(default = "page_limit")]
    pub limit: usize,
}

fn discovery_sql(query: Option<&search::PostgresQuery>, filtered_category: bool) -> String {
    let pg = query.is_some();
    let search_scope = queries::search_scope(pg, 1);
    let matches = if let Some(query) = query {
        query.eligible_scores()
    } else {
        format!("matches AS MATERIALIZED (SELECT rowid,(length(highlight(search,0,char(1),char(2)))-length(title))/2.0 AS th,(length(highlight(search,1,char(1),char(2)))-length(body))/2.0 AS bh,length(body) AS size FROM search WHERE rowid<=?4 AND search MATCH ?5 AND {search_scope}), scores AS (SELECT rowid,CAST((4.0*th/(1.0+th)+bh/(1.0+bh+size/800.0))*1000000 AS INTEGER) AS score FROM matches)")
    };
    selection_sql(pg, matches, filtered_category)
}

fn selection_sql(pg: bool, matches: String, filtered_category: bool) -> String {
    let param = |n: usize| format!("{}{n}", if pg { "$" } else { "?" });
    let text = |n| format!("{}{}", param(n), if pg { "::text" } else { "" });
    let score = if pg { "GREATEST(COALESCE(vs.score,-1),COALESCE(ids.score,-1))" }
                else { "MAX(COALESCE(vs.score,-1),COALESCE(ids.score,-1))" };
    let visible = category::visible(pg, "o", 1);
    let kind = text(2);
    let category_param = text(7);
    let identity = material_identity::join(pg, "o", "v", "mi", 1, 4);
    let has_identity = material_identity::has_identity(pg, "mi");
    let originals = category::is_original("o");
    let group = ["origin", "object_id", "version_id"].map(|field|
        format!("COALESCE(CASE WHEN o.kind='representation_part' THEN {} END,v.{field}) AS group_{field}",
            category::json("v.metadata", &["material_ref", field], pg))).join(",");
    let after = param(3);
    let through = param(4);
    let limit = param(6);
    let history = if pg { "NOT $8::boolean" } else { "?8=0" };
    let current = category::source_at(pg, 4, 1, history);
    let member = collections::visible_member(pg, "v", 1, 4, history);
    let archive = collections::archive_source_at(pg, "o", "v", 1, 4, history);
    let category_filter = if filtered_category {
        let category = category::selection(pg, 4).replace(
            &format!("CASE WHEN {kind} IN ('representation_part','representation') AND o.kind={kind}"),
            "CASE WHEN o.kind IN ('representation_part','representation')");
        let collection_category = collections::category_match(pg, 1, 4, 7, history, true);
        format!("{category_param} IS NULL OR ({category}) LIKE {category_param} OR {collection_category}")
    } else {
        format!("{category_param} IS NULL")
    };
    let library_filter = library::selection(pg, "o", "v", 1, 10);
    let previous_score = format!("{}{}", param(9), if pg { "::bigint" } else { "" });
    format!("WITH eligible AS MATERIALIZED (
        SELECT v.seq,v.origin,v.object_id,v.version_id,{group},
          CASE WHEN {has_identity} THEN mi.seq END AS identity_seq
        FROM versions v JOIN objects o ON o.origin=v.origin AND o.object_id=v.object_id {identity}
        WHERE {visible} AND {library_filter} AND ({originals} OR o.kind IN ('representation_part','collection_member'))
          AND ({kind} IS NULL OR o.kind={kind})
          AND (o.kind!='representation_part' OR ({current})) AND (o.kind!='collection_member' OR {member}) AND {archive}
          AND ({category_filter})
          AND v.seq<={through}
          AND (o.kind='collection_member' OR v.revision=(SELECT MAX(w.revision) FROM versions w WHERE w.origin=o.origin AND w.object_id=o.object_id AND w.seq<={through}))),
        {matches}, candidates AS (
        SELECT v.seq,v.origin,v.object_id,v.version_id,{score} AS score,
          CASE WHEN COALESCE(ids.score,-1)>COALESCE(vs.score,-1) THEN v.identity_seq ELSE v.seq END AS match_seq,
          ROW_NUMBER() OVER(PARTITION BY v.group_origin,v.group_object_id,v.group_version_id ORDER BY {score} DESC,v.seq) AS position
        FROM eligible v LEFT JOIN scores vs ON vs.rowid=v.seq LEFT JOIN scores ids ON ids.rowid=v.identity_seq
        WHERE vs.rowid IS NOT NULL OR ids.rowid IS NOT NULL)
        SELECT seq,origin,object_id,version_id,score,match_seq FROM candidates WHERE position=1
          AND ({previous_score} IS NULL OR score<{previous_score} OR (score={previous_score} AND seq>{after}))
        ORDER BY score DESC,seq LIMIT {limit}")
}

impl Store {
    /// Validate semantic/relationship candidates at one catalog cut. Invisible,
    /// obsolete or filtered references are omitted, never read into a result.
    pub fn select(&self, references: &[ObjectRef], scope: ReadScope<'_>, through: Option<u64>,
                  include_history: bool, kind: Option<&str>, selected: Option<&str>) -> Result<Value> {
        self.select_filtered(references, scope, through, include_history, kind, selected, None)
    }

    pub fn select_filtered(&self, references: &[ObjectRef], scope: ReadScope<'_>, through: Option<u64>,
                  include_history: bool, kind: Option<&str>, selected: Option<&str>,
                  library_filter: Option<&KnowledgeLibraryFilter>) -> Result<Value> {
        self.check_storage()?;
        let library_filter = library::filter_json(library_filter)?;
        if references.is_empty() { return Ok(json!({"items":[]})); }
        check_limit(references.len())?;
        let through = match through {
            Some(value) => value,
            None => self.connection.query_row(Q::Watermark.sql(), [], |r| r.get(0))?,
        };
        let category = category::selector(selected)?;
        let raw = Q::Records.category_sql(true, false);
        let sql = |pg, text: &str| {
            let p = if pg { "$" } else { "?" };
            let cast = if pg { "::text" } else { "" };
            let history = if pg { "$4::boolean" } else { "?4=1" };
            let current = category::source_at(pg, 3, 2, history);
            let member = collections::visible_member(pg, "v", 2, 3, history);
            let archive = collections::archive_source_at(pg, "o", "v", 2, 3, history);
            let library_filter = library::selection(pg, "o", "v", 2, 7);
            // The catalog's output category field already resolves ordinary
            // material metadata. Parsed hits are filtered by their original.
            let category_filter = if category.is_none() {
                // An absent filter needs no classification predicate. Keep the
                // parameter typed for PostgreSQL; records still project category.
                format!("{p}6{cast} IS NULL")
            } else {
                let classify = category::expression(pg, "o", "v", "mi");
                let collection_category = collections::category_match(pg, 2, 3, 6, history, true);
                format!("{p}6{cast} IS NULL OR ({classify}) LIKE {p}6{cast} OR {collection_category}")
            };
            let filter = format!(" AND v.seq<={p}3 AND ({history} OR o.kind='collection_member' OR v.revision=(SELECT MAX(w.revision) FROM versions w
                WHERE w.origin=o.origin AND w.object_id=o.object_id AND w.seq<={p}3))
                AND {library_filter} AND (o.kind!='representation_part' OR ({current})) AND (o.kind!='collection_member' OR {member}) AND {archive}
                AND (({p}5{cast} IS NULL AND o.kind!='library_collection') OR o.kind={p}5{cast})
                AND ({category_filter}) ");
            let position = if pg { "requested.ordinal-1" } else { "requested.key" };
            text.replace(" AS library FROM ",
                    &format!(" AS library,{position} AS requested_position FROM "))
                .replace(" ORDER BY requested.", &format!("{filter} ORDER BY requested."))
        };
        let sqlite = sql(false, raw.sqlite);
        let postgres = sql(true, raw.postgres);
        let rows = self.connection.query(aros_storage::Sql::new("Select knowledge candidates", &sqlite, &postgres),
            params![serde_json::to_string(references)?, scope.key()?, through, include_history, kind, category, library_filter])?;
        let mut items = Vec::new();
        for row in rows {
            let position: usize = row.get(22)?;
            items.push(records::project(&references[position], &row)?);
        }
        collections::annotate(&self.connection, &mut items, scope, through as i64, category, include_history)?;
        Ok(json!({"items":items,"source_cut":through}))
    }

    pub fn discover(&self, request: DiscoverRequest) -> Result<Value> {
        self.check_storage()?;
        check_limit(request.limit)?;
        if request.query.trim().is_empty() {
            return Err(Error::Invalid("A discovery query must contain searchable terms".into()));
        }
        let scope = request.scope.read_scope(request.exact_scope);
        let key = scope.key()?;
        let selected = category::selector(request.category.as_deref())?;
        let library_filter = library::filter_json(request.library_filter.as_ref())?;
        let mut selection = json!(["discover",key,request.query,
            request.kind,request.category,request.include_history]);
        if library_filter != "{}" {
            selection.as_array_mut().unwrap().push(json!({"library_filter":library_filter}));
        }
        if let Some(terms) = &request.terms {
            selection.as_array_mut().unwrap().push(json!({"terms":terms}));
        }
        let fingerprint = hash(serde_json::to_vec(&selection)?.as_slice());
        let mut page = self.cursor(request.cursor.as_deref(), fingerprint)?;
        let (query, sqlite, pg_sql) = if let Some(terms) = &request.terms {
            let scores = term_ranking::scores(self, terms, &key, page.through)?;
            let sqlite = selection_sql(false, "scores AS NOT MATERIALIZED (SELECT rowid,score FROM discovery_scores)".into(), selected.is_some());
            let postgres = selection_sql(true, "scores AS MATERIALIZED (SELECT (value->>0)::bigint AS rowid,(value->>1)::bigint AS score FROM jsonb_array_elements(($5::text)::jsonb))".into(), selected.is_some());
            (scores, sqlite, postgres)
        } else if self.connection.is_postgres() {
            let compiled = search::postgres_query(&request.query)?;
            let sql = discovery_sql(Some(&compiled), selected.is_some());
            (compiled.parameter, String::new(), sql)
        } else { (search::sqlite_query(&request.query), discovery_sql(None, selected.is_some()), String::new()) };
        let statement = aros_storage::Sql::new("Knowledge discovery", &sqlite, &pg_sql);
        let parameters = params![key, request.kind, page.after, page.through, query,
            request.limit as i64 + 1, selected, !request.include_history, page.search_score, library_filter];
        let rows = if request.terms.is_some() && !self.connection.is_postgres() {
            // JSON-derived CTEs can make SQLite repeatedly scan all scores for
            // each candidate. A query-local primary key gives both joins exact
            // lookups. This temporary relation is dropped before returning.
            self.connection.execute_batch(aros_storage::Sql::new("Create query scores",
                "CREATE TEMP TABLE discovery_scores(rowid INTEGER PRIMARY KEY,score INTEGER NOT NULL)", ""))?;
            let result = self.connection.execute(aros_storage::Sql::new("Load query scores",
                "INSERT INTO discovery_scores SELECT CAST(json_extract(value,'$[0]') AS INTEGER),CAST(json_extract(value,'$[1]') AS INTEGER) FROM json_each(?1)", ""), params![query])
                .and_then(|_| self.connection.query(statement, parameters));
            let cleanup = self.connection.execute_batch(aros_storage::Sql::new("Release query scores",
                "DROP TABLE discovery_scores", ""));
            result.and_then(|rows| cleanup.map(|_| rows))
        } else { self.connection.query(statement, parameters) }.map_err(search::query_error)?;
        let through = page.through;
        let mut ids = Vec::new();
        for (i, row) in rows.iter().enumerate() {
            if i < request.limit { page.search_score = Some(row.get(4)?); }
            ids.push(row_identity(row)?);
        }
        let mut result = self.object_page_selected(ids, scope, page, request.limit, selected, request.include_history)?;
        let originals: Vec<ObjectRef> = result["items"].as_array().unwrap().iter().map(|item|
            serde_json::from_value(if item["kind"] == "representation_part" {
                item["metadata"]["material_ref"].clone()
            } else { item["ref"].clone() })).collect::<std::result::Result<_,_>>()?;
        let objects = records::page_selected(&self.connection, &originals, scope, through, selected, request.include_history)?;
        for (item, object) in result["items"].as_array_mut().unwrap().iter_mut().zip(objects) {
            item["object"] = object;
            item["signals"] = json!(["keyword"]);
        }
        let matched = rows.iter().take(request.limit).map(|row| row.get(5))
            .collect::<aros_storage::Result<Vec<i64>>>()?;
        search_fields::annotate(&self.connection, &self.content, result["items"].as_array_mut().unwrap(), &matched, &request.query)?;
        result["source_cut"] = json!(through);
        Ok(result)
    }

    pub fn changes(&self, scope: ReadScope<'_>, after: u64, limit: usize,
                   searchable_only: bool, include_structured: bool, include_count: bool) -> Result<Value> {
        self.check_storage()?;
        check_limit(limit)?;
        let through: i64 = self.connection.query_row(Q::Watermark.sql(), [], |r| r.get(0))?;
        // Use the same source kinds as discovery, before pagination or object
        // projection. Research task/Run records do not consume indexer batches.
        let selected = if searchable_only {
            // Consumers opt in only when they read the scientific field
            // projection instead of embedding a synthesis's raw JSON body.
            let structured = if include_structured { "" } else { " AND o.kind!='knowledge_synthesis'" };
            format!(" AND (({}{structured}) OR o.kind IN ('representation_part','collection_member'))", category::is_original("o"))
        } else { String::new() };
        let query = |pg| {
            let visible = category::visible(pg, "o", 1);
            format!("SELECT v.seq,v.origin,v.object_id,v.version_id FROM versions v
                JOIN objects o ON o.origin=v.origin AND o.object_id=v.object_id
                WHERE {visible}{selected} AND v.seq>{0}2 AND v.seq<={0}3 ORDER BY v.seq LIMIT {0}4", if pg { "$" } else { "?" })
        };
        let sqlite = query(false);
        let postgres = query(true);
        let count_query = |pg| {
            let visible = category::visible(pg, "o", 1);
            let p = if pg { "$" } else { "?" };
            format!("SELECT COUNT(*) FROM versions v JOIN objects o ON o.origin=v.origin AND o.object_id=v.object_id
                WHERE {visible}{selected} AND v.seq>{p}2 AND v.seq<={p}3")
        };
        let remaining: Option<u64> = if include_count {
            Some(self.connection.query_row(aros_storage::Sql::new("Count visible changes",
                &count_query(false), &count_query(true)), params![scope.key()?, after, through], |row| row.get(0))?)
        } else { None };
        let rows = self.connection.query(aros_storage::Sql::new("Universe changes", &sqlite, &postgres),
            params![scope.key()?, after, through, limit as i64 + 1])?;
        let more = rows.len() > limit;
        let ids = rows.iter().take(limit).map(row_identity).collect::<aros_storage::Result<Vec<_>>>()?;
        let next = if more { ids.last().unwrap().0 } else { through.max(after as i64) };
        let references = ids.iter().map(|(_, origin, object_id, version_id)| ObjectRef {
            origin: origin.clone(), object_id: object_id.clone(), version_id: version_id.clone()
        }).collect::<Vec<_>>();
        let records = records::page(&self.connection, &references, scope, through)?;
        let items = ids.into_iter().zip(records).map(|((seq,_,_,_), object)|
            json!({"cursor":seq,"object":object})).collect::<Vec<_>>();
        let mut result = json!({"items":items,"next_after":next,"through":through,"has_more":more});
        if let Some(remaining) = remaining { result["remaining"] = json!(remaining); }
        Ok(result)
    }
}
