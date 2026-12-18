//! Natural-language retrieval using scoped term rarity and existing field scores.
//! Counts and matches share the reader's catalog cut, including on later pages.
use super::*;
use std::collections::{BTreeMap, BTreeSet};

pub(super) fn scores(store: &Store, terms: &[String], key: &str, through: i64) -> Result<String> {
    let scope_sqlite = queries::search_scope(false, 1);
    let scope_postgres = queries::search_scope(true, 1);
    let count_sqlite = format!("SELECT COUNT(*) FROM search WHERE rowid<=?2 AND {scope_sqlite}");
    let count_postgres = format!("SELECT COUNT(*) FROM search WHERE rowid<=$2 AND {scope_postgres}");
    let count: i64 = store.connection.query_row(aros_storage::Sql::new(
        "Scoped search population", &count_sqlite, &count_postgres), params![key, through], |r| r.get(0))?;
    let mut ranked = BTreeMap::<i64, f64>::new();
    // Deduplicate before adding evidence; repeated question words carry no extra weight.
    let unique: BTreeSet<_> = terms.iter().map(|term| term.to_lowercase()).collect();
    let mut selected = Vec::new();
    for term in unique {
        if term.trim().is_empty() { continue; }
        let literal = format!("\"{}\"", term.replace('"', "\"\""));
        let (query, postgres, matches, title_matches) = if store.connection.is_postgres() {
            let compiled = search::postgres_query(&literal)?;
            let frequency = compiled.scoped_select(&scope_postgres, "COUNT(*)");
            let matches = compiled.scoped_select(&scope_postgres, &format!("rowid,{} AS score", compiled.rank));
            let title_matches = compiled.scoped_select(&scope_postgres, &format!("rowid,{} AS score", compiled.title_rank));
            (compiled.parameter, frequency, matches, title_matches)
        } else { (search::sqlite_query(&literal), String::new(), String::new(), String::new()) };
        let sqlite = format!("SELECT COUNT(*) FROM search WHERE rowid<=?2 AND search MATCH ?3 AND {scope_sqlite}");
        let frequency: i64 = store.connection.query_row(aros_storage::Sql::new("Scoped term frequency", &sqlite, &postgres),
            params![key, through, query], |row| row.get(0)).map_err(search::query_error)?;
        if frequency > 0 { selected.push((query, matches, title_matches, frequency)); }
    }
    // Common words retain candidates and title matches. Recounting repetitions
    // in their long bodies adds work with little discriminatory value.
    let informative = selected.iter().any(|(_, _, _, frequency)| *frequency <= count / 2);
    for (query, matches, title_matches, frequency) in selected {
        let common = informative && frequency > count / 2;
        let postgres = if common { &title_matches } else { &matches };
        let body_fields = if common { "0.0 AS bh,0 AS size" } else {
            "(length(highlight(search,1,char(1),char(2)))-length(body))/2.0 AS bh,length(body) AS size" };
        let sqlite = format!("WITH hits AS MATERIALIZED (SELECT rowid,
            (length(highlight(search,0,char(1),char(2)))-length(title))/2.0 AS th,
            {body_fields} FROM search WHERE rowid<=?2 AND search MATCH ?3 AND {scope_sqlite})
            SELECT rowid,4.0*th/(1.0+th)+bh/(1.0+bh+size/800.0) FROM hits");
        let rows = store.connection.query(aros_storage::Sql::new("Scoped term matches", &sqlite, postgres),
            params![key, through, query])
            .map_err(search::query_error)?;
        let frequency = frequency as f64;
        let weight = (1.0 + (count as f64 - frequency + 0.5) / (frequency + 0.5)).ln();
        for row in rows {
            *ranked.entry(row.get(0)?).or_default() += weight * row.get::<_, f64>(1)?;
        }
    }
    Ok(serde_json::to_string(&ranked.into_iter().map(|(row, score)|
        (row, (score * 1_000_000.0) as i64)).collect::<Vec<_>>())?)
}
