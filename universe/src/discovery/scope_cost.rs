//! Executes the owning SQL against real catalogs. SQLite counts the text passed
//! to its length function; PostgreSQL reports rows materialized for ranking.
//! Run with --manifest-path universe/Cargo.toml --features test-scope-cost --lib.
use super::*;
use aros_storage::{Cell, Sql};
use rusqlite::{functions::FunctionFlags, types::ValueRef, StatementStatus};
use std::{
    path::Path,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};

fn run(store: &mut Store, request: Value) -> Value {
    store
        .execute(serde_json::from_value(request).unwrap())
        .unwrap()
}

fn scope(project: bool) -> Value {
    if project {
        json!({"user_id":"owner","workspace_id":"work","project_id":"project"})
    } else {
        json!({"user_id":"owner","workspace_id":"work"})
    }
}

fn material(store: &mut Store, id: &str, scope: Value, text: &str) -> Value {
    run(
        store,
        json!({"op":"publish","command_id":id,"object_id":id,
        "scope":scope,"kind":"material","title":id,"text":text,"media_type":"text/plain"}),
    )
}

fn seed(store: &mut Store) {
    let original = run(
        store,
        json!({"op":"publish","command_id":"original","object_id":"original",
        "scope":scope(false),"kind":"material","title":"original.pdf","text":"opaque original",
        "media_type":"application/pdf"}),
    );
    for project in [false, true] {
        let identity = json!({"title":if project {"commonterm project identity"} else {"commonterm shared identity"},
            "material_type":"paper"});
        run(
            store,
            json!({"op":"publish","command_id":format!("identity-{project}"),
            "scope":scope(project),"kind":"material_overview","title":"neutral reading",
            "media_type":"application/json","text":json!({"material_identity":identity}).to_string(),
            "metadata":{"material_ref":original["ref"],"material_identity":identity,"request_context":null},
            "relations":[{"predicate":"derived_from","target":original["ref"]}]}),
        );
    }
    material(
        store,
        "project-result",
        scope(true),
        "commonterm focused result",
    );
    material(
        store,
        "shared-result",
        scope(false),
        "commonterm shared evidence",
    );
    material(
        store,
        "other-project",
        json!({"user_id":"owner","workspace_id":"work","project_id":"other"}),
        "commonterm unrelated project",
    );
    material(
        store,
        "other-workspace",
        json!({"user_id":"owner","workspace_id":"different"}),
        "commonterm unrelated workspace",
    );
}

fn statement(store: &Store, discover: bool, project: bool, exact: bool) -> (String, Vec<Cell>) {
    let owner: Scope = serde_json::from_value(scope(project)).unwrap();
    let cut: i64 = store
        .connection
        .query_row(Q::Watermark.sql(), [], |row| row.get(0))
        .unwrap();
    let pg = store.connection.is_postgres();
    let query = search::postgres_query("commonterm").unwrap();
    let sql = if discover {
        discovery_sql(pg.then_some(&query), true)
    } else {
        let sql = Q::FindText.category_sql(true, false);
        if pg {
            sql.postgres
                .replace("{search_scores}", &query.eligible_scores())
        } else {
            sql.sqlite.into()
        }
    };
    let mut parameters = vec![
        Cell::Text(owner.read_scope(exact).key().unwrap()),
        Cell::Text("material".into()),
        Cell::Integer(0),
        Cell::Integer(cut),
        Cell::Text(if pg {
            query.parameter
        } else {
            search::sqlite_query("commonterm")
        }),
        Cell::Integer(100),
        Cell::Text("%".into()),
        Cell::Integer(i64::from(discover)),
        Cell::Null,
    ];
    if !discover {
        parameters.push(Cell::Integer(1));
    }
    parameters.push(Cell::Text("{}".into()));
    if !discover {
        parameters.push(Cell::Null);
    }
    (sql, parameters)
}

#[derive(Debug)]
struct Measured {
    rows: Vec<(i64, i64)>,
    foreign_bytes: u64,
    scored_rows: u64,
    rejected_candidates: u64,
    vm_steps: i32,
}

fn sqlite_measure(
    store: &Store,
    root: &Path,
    discover: bool,
    project: bool,
    exact: bool,
) -> Measured {
    let sql = rusqlite::Connection::open(root.join("universe.sqlite3")).unwrap();
    let foreign = Arc::new(AtomicU64::new(0));
    let counter = foreign.clone();
    sql.create_scalar_function("length", 1, FunctionFlags::SQLITE_UTF8, move |context| {
        // The owner queries call length on title/body text only. Preserve the
        // builtin's NULL/blob behavior too; numeric length is outside this fixture.
        Ok(match context.get_raw(0) {
            ValueRef::Null => None,
            ValueRef::Blob(value) => Some(value.len() as i64),
            ValueRef::Text(value) => {
                let text = std::str::from_utf8(value).unwrap();
                if text.contains("foreignbulk") {
                    counter.fetch_add(value.len() as u64, Ordering::Relaxed);
                }
                Some(text.chars().take_while(|ch| *ch != '\0').count() as i64)
            }
            _ => panic!("scoring unexpectedly called length on a numeric value"),
        })
    })
    .unwrap();
    let (query, parameters) = statement(store, discover, project, exact);
    let mut statement = sql.prepare(&query).unwrap();
    let rows = statement
        .query_map(rusqlite::params_from_iter(parameters), |row| {
            Ok((row.get(0)?, row.get(4)?))
        })
        .unwrap()
        .collect::<std::result::Result<Vec<_>, _>>()
        .unwrap();
    Measured {
        rows,
        foreign_bytes: foreign.load(Ordering::Relaxed),
        scored_rows: 0,
        rejected_candidates: 0,
        vm_steps: statement.get_status(StatementStatus::VmStep),
    }
}

fn score_rows(plan: &Value) -> Option<u64> {
    if plan["Subplan Name"] == "CTE scores" {
        return Some(
            (plan["Actual Rows"].as_f64().unwrap() * plan["Actual Loops"].as_f64().unwrap()) as u64,
        );
    }
    plan["Plans"]
        .as_array()
        .and_then(|children| children.iter().find_map(score_rows))
}

fn rejected_candidates(plan: &Value) -> u64 {
    let rejected = if plan["Relation Name"] == "search"
        && plan["Filter"].as_str().is_some_and(|filter| filter.contains("universe_search_index_keys"))
    {
        plan["Rows Removed by Filter"].as_f64().unwrap_or(0.0)
            * plan["Actual Loops"].as_f64().unwrap_or(0.0)
    } else {
        0.0
    };
    rejected as u64 + plan["Plans"].as_array()
        .map(|plans| plans.iter().map(rejected_candidates).sum::<u64>()).unwrap_or(0)
}

fn postgres_measure(
    store: &Store,
    _: &Path,
    discover: bool,
    project: bool,
    exact: bool,
) -> Measured {
    let (query, parameters) = statement(store, discover, project, exact);
    let rows = store
        .connection
        .query(
            Sql::new("Actual scope search", "", &query),
            parameters.clone(),
        )
        .unwrap()
        .iter()
        .map(|row| (row.get(0).unwrap(), row.get(4).unwrap()))
        .collect();
    let plan = store
        .connection
        .query_row(
            Sql::new(
                "Measure materialized scoring",
                "",
                &format!("EXPLAIN (ANALYZE,FORMAT JSON) {query}"),
            ),
            parameters,
            |row| row.get::<_, String>(0),
        )
        .unwrap();
    let plan: Value = serde_json::from_str(&plan).unwrap();
    Measured {
        rows,
        foreign_bytes: 0,
        scored_rows: score_rows(&plan[0]["Plan"]).expect("owning materialized score node"),
        rejected_candidates: rejected_candidates(&plan[0]["Plan"]),
        vm_steps: 0,
    }
}

fn query(
    store: &mut Store,
    discover: bool,
    project: bool,
    exact: bool,
    limit: usize,
    cursor: Value,
) -> Value {
    run(
        store,
        json!({"op":if discover {"discover"} else {"find"},"scope":scope(project),
        "exact_scope":exact,"kind":"material","category":"all","query":"commonterm","limit":limit,"cursor":cursor}),
    )
}

fn exercise(
    store: &mut Store,
    root: &Path,
    measure: fn(&Store, &Path, bool, bool, bool) -> Measured,
) {
    seed(store);
    let mut before = Vec::new();
    let mut pages = Vec::new();
    for discover in [false, true] {
        for (project, exact, expected) in [
            (true, false, 3),
            (true, true, 1),
            (false, false, 4),
            (false, true, 2),
        ] {
            let public = query(store, discover, project, exact, 100, Value::Null);
            assert_eq!(public["items"].as_array().unwrap().len(), expected);
            if !exact {
                let original = public["items"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|item| {
                        (if discover {
                            &item["object"]["ref"]
                        } else {
                            &item["ref"]
                        })["object_id"]
                            == "original"
                    })
                    .unwrap();
                let object = if discover {
                    &original["object"]
                } else {
                    original
                };
                assert_eq!(
                    object["material_identity"]["title"],
                    if project {
                        "commonterm project identity"
                    } else {
                        "commonterm shared identity"
                    }
                );
            }
            before.push((
                discover,
                project,
                exact,
                measure(store, root, discover, project, exact),
            ));
        }
        pages.push((
            discover,
            query(store, discover, true, false, 100, Value::Null)["items"].clone(),
            query(store, discover, true, false, 1, Value::Null),
        ));
    }
    let text = "foreignbulk commonterm retained unrelated evidence ".repeat(700);
    for i in 0..96 {
        material(
            store,
            &format!("bulk-{i}"),
            json!({"user_id":"another","workspace_id":"work"}),
            &text,
        );
    }
    run(store, json!({"op":"publish","command_id":"internal-history","object_id":"internal-history",
        "scope":scope(false),"kind":"research_step","title":"Retained research history",
        "text":"commonterm detailed internal research history ".repeat(700)}));
    let mut no_foreign_scoring = true;
    for (discover, project, exact, before) in before {
        let after = measure(store, root, discover, project, exact);
        assert_eq!(
            before.rows, after.rows,
            "source scores and ordering are document-local"
        );
        eprintln!("discover={discover} project={project} exact={exact}: before={before:?} after={after:?} vm_delta={}",after.vm_steps-before.vm_steps);
        no_foreign_scoring &= after.foreign_bytes == 0 && before.scored_rows == after.scored_rows;
    }
    for (discover, all, first) in pages {
        let mut actual = first["items"].as_array().unwrap().clone();
        let mut cursor = first["next_cursor"].clone();
        while !cursor.is_null() {
            let page = query(store, discover, true, false, 1, cursor);
            actual.extend(page["items"].as_array().unwrap().clone());
            cursor = page["next_cursor"].clone();
        }
        assert_eq!(
            Value::Array(actual),
            all,
            "existing ranked cursor retains its cut and score"
        );
    }
    assert!(
        no_foreign_scoring,
        "unrelated users must not enter highlight/rank evaluation"
    );
}

#[test]
fn sqlite_scores_only_the_read_scope() {
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::open(root.path(), None).unwrap();
    exercise(&mut store, root.path(), sqlite_measure);
}

#[cfg(unix)]
#[path = "../../../crates/storage/tests/support/postgres.rs"]
mod postgres;

#[cfg(unix)]
#[test]
#[ignore = "requires isolated local PostgreSQL binaries"]
fn postgres_scores_only_the_read_scope() {
    let pg = postgres::Pg::launch();
    let config = postgres_config(&pg);
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::open_with_storage(root.path(), None, &config).unwrap();
    exercise(&mut store, root.path(), postgres_measure);
}

#[cfg(unix)]
fn postgres_config(pg: &postgres::Pg) -> aros_storage::StoreConfig {
    let name = format!("AROS_SCOPE_COST_{}", uuid::Uuid::new_v4().simple());
    std::env::set_var(
        &name,
        format!(
            "host=localhost port={} user=aros_fixture dbname=postgres",
            pg.port
        ),
    );
    aros_storage::StoreConfig {
        namespace: format!("scope_cost_{}", uuid::Uuid::new_v4().simple()),
        backend: aros_storage::BackendConfig::Postgres(aros_storage::PostgresConfig {
            connection_ref: name,
            tls_mode: aros_storage::TlsMode::VerifyFull,
            tls_ca_file: Some(pg.directory.path().join("server.crt")),
            connect_timeout_ms: 5000,
            operation_timeout_ms: 30000,
        }),
    }
}

#[cfg(unix)]
#[test]
#[ignore = "requires isolated local PostgreSQL binaries"]
fn postgres_candidates_skip_unmatched_bodies() {
    let pg = postgres::Pg::launch();
    let config = postgres_config(&pg);
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::open_with_storage(root.path(), None, &config).unwrap();
    for (id, text) in [
        ("commonterm-title-one", "first evidence"),
        ("commonterm-title-two", "second evidence"),
        ("body-result", "commonterm"),
    ] {
        material(&mut store, id, scope(false), text);
    }
    let tail = format!("{}commonterm", "padding ".repeat(40000));
    material(&mut store, "tail-result", scope(false), &tail);
    let before = postgres_measure(&store, root.path(), false, false, false);
    assert_eq!(before.rows.len(), 4);
    assert_eq!(before.rows.last().unwrap().1, 0);
    let first = query(&mut store, false, false, false, 3, Value::Null);
    let all = query(&mut store, false, false, false, 100, Value::Null);
    let body = "unrelated retained detailed experiment ".repeat(12000);
    for index in 0..96 {
        material(&mut store, &format!("unmatched-{index}"), scope(false), &body);
    }
    let after = postgres_measure(&store, root.path(), false, false, false);
    eprintln!("long nonmatches: before={before:?} after={after:?}");
    assert_eq!(before.rows, after.rows);
    let next = query(&mut store, false, false, false, 3, first["next_cursor"].clone());
    let mut actual = first["items"].as_array().unwrap().clone();
    actual.extend(next["items"].as_array().unwrap().clone());
    assert_eq!(Value::Array(actual), all["items"]);
    assert!(next["next_cursor"].is_null());
    assert_eq!(after.rejected_candidates, 0, "nonmatching bodies must be eliminated by the lexical index");
}

#[cfg(unix)]
#[test]
#[ignore = "requires isolated local PostgreSQL binaries"]
fn postgres_common_terms_in_long_documents() {
    let pg = postgres::Pg::launch();
    let config = postgres_config(&pg);
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::open_with_storage(root.path(), None, &config).unwrap();
    let body = "spectrum pulse amplitude ".repeat(12000);
    for index in 0..24 {
        material(&mut store, &format!("long-{index}"), scope(false), &body);
    }
    material(&mut store, "spectrum pulse", scope(false), "Focused result");
    material(&mut store, "foreign spectrum pulse", json!({"user_id":"another","workspace_id":"work"}), &body);
    let compiled = search::postgres_query("\"spectrum\"").unwrap();
    let filter = queries::search_scope(true, 1);
    let plan: String = store.connection.query_row(Sql::new("Measure term frequency", "",
        &format!("EXPLAIN (ANALYZE,BUFFERS,FORMAT JSON) {}", compiled.scoped_select(&filter, "COUNT(*)"))),
        params![serde_json::from_value::<Scope>(scope(false)).unwrap().read_scope(false).key().unwrap(), i64::MAX, compiled.parameter],
        |row| row.get(0)).unwrap();
    let plan: Value = serde_json::from_str(&plan).unwrap();
    eprintln!("term frequency: {}ms", plan[0]["Execution Time"]);
    for natural in [false, true] {
        let started = std::time::Instant::now();
        let request = if natural {
            json!({"op":"discover","scope":scope(false),"query":"spectrum pulse",
                "terms":["spectrum","pulse"],"kind":"material","limit":100})
        } else {
            json!({"op":"find","scope":scope(false),"query":"spectrum pulse","kind":"material","limit":100})
        };
        let result = run(&mut store, request);
        eprintln!("common long documents: natural={natural} elapsed={:?}", started.elapsed());
        assert_eq!(result["items"].as_array().unwrap().len(), 25);
        assert_eq!(result["items"][0]["title"], "spectrum pulse");
        assert!(result["next_cursor"].is_null());
    }
}

#[cfg(unix)]
#[test]
#[ignore = "requires isolated local PostgreSQL binaries"]
fn postgres_index_candidates_preserve_exact_queries() {
    let pg = postgres::Pg::launch();
    let config = postgres_config(&pg);
    let root = tempfile::tempdir().unwrap();
    let mut store = Store::open_with_storage(root.path(), None, &config).unwrap();
    for (id, body) in [("alpha", "foo far apart bar baz"), ("beta", "bar far apart baz"),
        ("gamma", "bar baz"), ("delta", "foo baz"), ("epsilon", "foofoo"), ("zeta", "foo isolated")] {
        material(&mut store, id, scope(false), body);
    }
    material(&mut store, "exact512", scope(false), &"a".repeat(512));
    material(&mut store, "long513", scope(false), &"a".repeat(513));
    for (query, expected) in [
        ("foo OR \"bar baz\"".to_owned(), vec!["alpha", "delta", "gamma", "zeta"]),
        ("foo NOT baz".to_owned(), vec!["zeta"]),
        ("foo OR missingword".to_owned(), vec!["alpha", "delta", "zeta"]),
        ("foo AND baz".to_owned(), vec!["alpha", "delta"]),
        ("foo*".to_owned(), vec!["alpha", "delta", "epsilon", "zeta"]),
        ("\"foo foo\"".to_owned(), vec![]),
        ("a".repeat(511), vec![]),
        ("a".repeat(512), vec!["exact512"]),
        ("a".repeat(513), vec!["long513"]),
    ] {
        let result = run(&mut store, json!({"op":"find","scope":scope(false),"query":query,"kind":"material","limit":100}));
        let mut titles: Vec<_> = result["items"].as_array().unwrap().iter()
            .map(|item| item["title"].as_str().unwrap()).collect();
        titles.sort();
        assert_eq!(titles, expected, "{query}");
    }
}
