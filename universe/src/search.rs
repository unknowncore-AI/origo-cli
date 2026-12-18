//! Derived token boundaries and native full-text query compilation.
use crate::{Error, Result};
use aros_storage::{params, Cell, Connection, OptionalExtension, Sql};
use serde::Serialize;
use std::borrow::Cow;
use unicode_normalization::{char::is_combining_mark, UnicodeNormalization};

fn cjk(c: char) -> bool {
    c.is_alphanumeric()
        && matches!(c as u32,
        0x3400..=0x4dbf | 0x4e00..=0x9fff | 0xf900..=0xfaff |
        0x20000..=0x2fa1f | 0x30000..=0x323af |
        0x3040..=0x30ff | 0x31f0..=0x31ff | 0xff66..=0xff9d |
        0x1b000..=0x1b2ff | 0x1100..=0x11ff | 0x3130..=0x318f |
        0xa960..=0xa97f | 0xac00..=0xd7ff)
}

/// Only the rebuildable search projection changes. This is idempotent, including
/// canonical composed/decomposed Hangul and kana; original content stays intact.
pub(crate) fn projection(text: &str) -> Cow<'_, str> {
    if !text.chars().any(|c| cjk(c) || c == '\0') {
        return Cow::Borrowed(text);
    }
    let mut result = String::with_capacity(text.len());
    project_into(&mut result, text);
    Cow::Owned(result)
}

/// Append one field without allocating another complete normalized copy.
pub(crate) fn project_into(result: &mut String, text: &str) {
    let mut previous_cjk = false;
    let mut boundary = true;
    let mut emit = |c: char| {
        let c = if c == '\0' { ' ' } else { c };
        let current_cjk = cjk(c);
        let combining = is_combining_mark(c);
        if (current_cjk || previous_cjk) && !boundary && !c.is_whitespace() && !combining {
            result.push(' ');
        }
        result.push(c);
        boundary = c.is_whitespace();
        if !combining {
            previous_cjk = current_cjk;
        }
    };
    // Normalize only CJK runs: a Latin token must not change merely because
    // another part of its document contains CJK while its query does not.
    let mut run = None;
    for (at, c) in text.char_indices() {
        if cjk(c) || (run.is_some() && is_combining_mark(c)) {
            run.get_or_insert(at);
        } else {
            if let Some(start) = run.take() {
                for c in text[start..at].nfc() { emit(c); }
            }
            emit(c);
        }
    }
    if let Some(start) = run {
        for c in text[start..].nfc() { emit(c); }
    }
}

fn owned_projection(text: String) -> String {
    match projection(&text) {
        Cow::Owned(projected) => projected,
        Cow::Borrowed(_) => text,
    }
}

pub(crate) fn insert(connection: &Connection, seq: i64, title: &str, body: String,
    kind: &str, metadata: &std::collections::BTreeMap<String, serde_json::Value>) -> Result<()> {
    let title = projection(&crate::material_identity::indexed_title(title, kind, metadata)).into_owned();
    let body = match crate::material_identity::indexed_body(&body, kind, metadata) {
        Cow::Owned(enriched) => enriched,
        Cow::Borrowed(_) => body,
    };
    // Vec<Cell> transfers ownership through both drivers. params![body] would
    // allocate an additional whole-document String at the storage boundary.
    connection.execute(crate::queries::QueryId::InsertSearch.sql(),
        vec![Cell::Integer(seq), Cell::Text(title), Cell::Text(owned_projection(body))])?;
    Ok(())
}

pub(crate) fn update_body(connection: &Connection, seq: i64, body: String) -> Result<()> {
    connection.execute(Sql::new("Update complete search body",
        "UPDATE search SET body=?2 WHERE rowid=?1", "UPDATE search SET body=$2 WHERE rowid=$1"),
        vec![Cell::Integer(seq), Cell::Text(body)])?;
    Ok(())
}

/// Retain SQLite's full FTS5 syntax, including column/NEAR/initial filters.
/// Punctuation inside ordinary terms (paper IDs, names and paths) is literal.
/// Quoted text and CJK-bearing words get projected token boundaries.
pub(crate) fn sqlite_query(query: &str) -> String {
    let mut chars = query.chars().peekable();
    let mut result = String::with_capacity(query.len());
    while let Some(c) = chars.next() {
        if c == '"' {
            let mut phrase = String::new();
            let mut closed = false;
            while let Some(c) = chars.next() {
                if c == '"' {
                    if chars.peek() == Some(&'"') {
                        chars.next();
                        phrase.push('"');
                    } else {
                        closed = true;
                        break;
                    }
                } else {
                    phrase.push(c);
                }
            }
            result.push('"');
            result.push_str(&projection(&phrase).replace('"', "\"\""));
            if closed {
                result.push('"');
            }
        } else if bare(c) {
            let mut word = String::from(c);
            while chars.peek().is_some_and(|c| word_char(*c)) {
                word.push(chars.next().unwrap());
            }
            if word.chars().any(cjk) || !word.chars().all(bare) {
                result.push('"');
                result.push_str(&projection(&word).replace('"', "\"\""));
                result.push('"');
            } else {
                result.push_str(&word);
            }
        } else {
            result.push(c);
        }
    }
    result
}

/// Caller owns the migration transaction and catalog writer lock. Read bounded
/// pages of the old projection, never immutable object files or whole catalogs.
pub(crate) fn rebuild(connection: &Connection) -> Result<()> {
    let mut after = 0i64;
    loop {
        let rows = connection.query(
            Sql::new(
                "search rebuild page",
                "SELECT rowid,title,body FROM search WHERE rowid>?1 ORDER BY rowid LIMIT 1",
                "SELECT rowid,title,body FROM search WHERE rowid>$1 ORDER BY rowid LIMIT 1",
            ),
            [after],
        )?;
        if rows.is_empty() {
            return Ok(());
        }
        for row in rows {
            after = row.get(0)?;
            let mut values = row.into_values().into_iter().skip(1);
            let (Some(Cell::Text(title)), Some(Cell::Text(body))) = (values.next(), values.next()) else {
                return Err(Error::Integrity("invalid stored search projection".into()));
            };
            connection.execute(
                Sql::new(
                    "rebuild search projection",
                    "UPDATE search SET title=?2,body=?3 WHERE rowid=?1",
                    "UPDATE search SET title=$2,body=$3 WHERE rowid=$1",
                ),
                vec![Cell::Integer(after), Cell::Text(owned_projection(title)), Cell::Text(owned_projection(body))],
            )?;
        }
    }
}

/// Upgrade only the retained ordinary prefixes from immutable content. Small
/// complete documents keep their index and scores; structured fields have their
/// own source-aware rebuild in search_fields.
pub(crate) fn complete_bodies(connection: &Connection, content: &crate::content::ContentStore) -> Result<()> {
    let mut after = 0i64;
    loop {
        let rows = connection.query(Sql::new("Incomplete body versions",
            "SELECT v.seq,o.kind,v.metadata,v.sha256,c.size_bytes,v.media_type FROM versions v JOIN objects o ON o.origin=v.origin AND o.object_id=v.object_id JOIN contents c ON c.sha256=v.sha256 WHERE v.seq>?1 AND v.body_index_status='prefix' ORDER BY v.seq LIMIT 32",
            "SELECT v.seq,o.kind,v.metadata,v.sha256,c.size_bytes,v.media_type FROM versions v JOIN objects o ON o.origin=v.origin AND o.object_id=v.object_id JOIN contents c ON c.sha256=v.sha256 WHERE v.seq>$1 AND v.body_index_status='prefix' ORDER BY v.seq LIMIT 32"), [after])?;
        if rows.is_empty() { return Ok(()); }
        for row in rows {
            after = row.get(0)?;
            let kind: String = row.get(1)?;
            let metadata = serde_json::from_str(&row.get::<_, String>(2)?)?;
            let index = content.index(&row.get::<_, String>(3)?, row.get(4)?, &row.get::<_, String>(5)?)?;
            connection.execute(Sql::new("Complete body coverage",
                "UPDATE versions SET body_index_status=?2,body_indexed_bytes=?3,body_index_reason=?4 WHERE seq=?1",
                "UPDATE versions SET body_index_status=$2,body_indexed_bytes=$3,body_index_reason=$4 WHERE seq=$1"),
                params![after,index.status,index.text.len(),index.reason])?;
            let body = match crate::material_identity::indexed_body(&index.text, &kind, &metadata) {
                Cow::Owned(enriched) => enriched,
                Cow::Borrowed(_) => index.text,
            };
            update_body(connection, after, owned_projection(body))?;
        }
    }
}

pub(crate) fn install_postgres(connection: &Connection) -> Result<()> {
    connection.execute_batch(Sql::new(
        "CJK search functions",
        "",
        include_str!("search_postgres.sql"),
    ))?;
    connection.execute_batch(Sql::new("Complete native search", "", include_str!("search_fulltext_postgres.sql")))?;
    install_index_keys(connection)?;
    install_phrase_matcher(connection)?;
    Ok(())
}

pub(crate) fn install_index_keys(connection: &Connection) -> Result<()> {
    connection.execute_batch(Sql::new("Bounded native index keys", "", include_str!("search_index_keys_postgres.sql")))?;
    Ok(())
}

pub(crate) fn phrase_matcher_current(connection: &Connection) -> Result<bool> {
    let value: Option<String> = connection.query_row(crate::catalog::SETTING,
        ["aros.search_phrase_matcher"], |row| row.get(0)).optional()?;
    Ok(value.as_deref() == Some("native_positions"))
}

pub(crate) fn install_phrase_matcher(connection: &Connection) -> Result<()> {
    if phrase_matcher_current(connection)? { return Ok(()); }
    connection.execute_batch(Sql::new("Native phrase positions", "", include_str!("search_phrase_postgres.sql")))?;
    connection.execute(Sql::new("Installed phrase matcher", "",
        "INSERT INTO settings(key,value) VALUES('aros.search_phrase_matcher','native_positions') \
         ON CONFLICT(key) DO UPDATE SET value=excluded.value"), [])?;
    Ok(())
}

#[derive(Serialize)]
struct Part {
    text: String,
    prefix: bool,
    #[serde(skip)]
    source: String,
}

enum Node {
    Phrase(Vec<Part>),
    Boolean {
        left: usize,
        operator: &'static str,
        right: usize,
    },
}

// Child indices precede their parents. A flat user expression therefore neither
// compiles nor drops through an unbounded recursive Box chain.
struct Expression {
    nodes: Vec<Node>,
    root: usize,
}

fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\\', "\\\\").replace('\'', "''"))
}

fn native_phrase(parts: &[Part]) -> String {
    parts
        .iter()
        .map(|p| format!("{}{}", quote(&p.text), if p.prefix { ":*" } else { "" }))
        .collect::<Vec<_>>()
        .join(" <-> ")
}

// These are single simple-dictionary lexemes, so matching needs no positions.
// Punctuation, Unicode segmentation and quoted multiword text use PostgreSQL's
// own tokenizer through the retained lossless phrase functions instead.
fn simple_term(parts: &[Part]) -> bool {
    parts.len() == 1 && parts[0].text.bytes().all(|c| c.is_ascii_alphanumeric())
}

impl Expression {
    fn native(&self) -> String {
        let mut compiled: Vec<Option<String>> = Vec::with_capacity(self.nodes.len());
        for node in &self.nodes {
            let result = match node {
                Node::Phrase(parts) => native_phrase(parts),
                Node::Boolean {
                    left,
                    operator,
                    right,
                } => {
                    let left = compiled[*left].take().unwrap();
                    let right = compiled[*right].take().unwrap();
                    format!("({left} {operator} {right})")
                }
            };
            compiled.push(Some(result));
        }
        compiled[self.root].take().unwrap()
    }

    fn checked(
        &self,
        phrases: &mut Vec<serde_json::Value>,
    ) -> (String, String, String) {
        let mut compiled: Vec<Option<(String, String, String)>> = Vec::with_capacity(self.nodes.len());
        for node in &self.nodes {
            let result = match node {
                Node::Phrase(parts) => {
                    let at = phrases.len();
                    phrases.push(serde_json::to_value(parts).expect("serializable search phrase"));
                    let argument = format!("(($5::text)::jsonb->'phrases'->{at})");
                    let candidate = format!("universe_search_terms({argument})");
                    let required = format!("universe_search_required({argument})");
                    let keys = format!("universe_search_index_keys({required})");
                    let candidates = format!("(universe_search_index_keys(title_tokens) @> {keys} OR universe_search_index_keys(body_tokens) @> {keys})");
                    let rows = format!("(SELECT rowid FROM eligible_search_ids WHERE cardinality({keys})=0
                        UNION ALL SELECT rowid FROM search WHERE cardinality({keys})>0 AND {candidates})");
                    let exact = if !simple_term(parts) || parts[0].prefix {
                        format!("(universe_search_phrase(title_tokens,{argument}) OR universe_search_phrase(body_tokens,{argument}))")
                    } else {
                        format!("(title_tokens @> {required} OR body_tokens @> {required})")
                    };
                    (candidate, exact, rows)
                }
                Node::Boolean {
                    left,
                    operator,
                    right,
                } => {
                    let (lc, le, lr) = compiled[*left].take().unwrap();
                    let (rc, re, rr) = compiled[*right].take().unwrap();
                    match *operator {
                        "|" => (format!("({lc} || {rc})"), format!("({le} OR {re})"), format!("({lr} UNION {rr})")),
                        "& !" => (lc, format!("({le} AND NOT ({re}))"), lr),
                        _ => (format!("({lc} && {rc})"), format!("({le} AND {re})"), format!("({lr} INTERSECT {rr})")),
                    }
                }
            };
            compiled.push(Some(result));
        }
        compiled[self.root].take().unwrap()
    }

    fn exact_candidates(&self) -> bool {
        let mut exact = Vec::with_capacity(self.nodes.len());
        for node in &self.nodes {
            exact.push(match node {
                Node::Phrase(parts) => simple_term(parts) && !parts[0].prefix && parts[0].text.len() < 512,
                Node::Boolean { left, operator, right } => *operator != "& !" && exact[*left] && exact[*right],
            });
        }
        exact[self.root]
    }
}

pub(crate) struct PostgresQuery {
    pub parameter: String,
    pub rank: String,
    pub title_rank: String,
    candidates: String,
    exact: String,
    exact_candidates: bool,
}

impl PostgresQuery {
    fn eligible_matches(&self) -> String {
        let tokens = if self.exact_candidates { "" } else { ",title_tokens,body_tokens" };
        format!("eligible_search_ids AS MATERIALIZED (
                SELECT seq AS rowid FROM eligible UNION SELECT identity_seq FROM eligible WHERE identity_seq IS NOT NULL),
            search_candidates AS MATERIALIZED ({}),
            search_matches AS MATERIALIZED (
                SELECT search.rowid,title_document,body_document{tokens}
                FROM search JOIN search_candidates USING(rowid)
                JOIN eligible_search_ids USING(rowid))", self.candidates)
    }

    pub fn eligible_scores(&self) -> String {
        format!("{},
            scores AS MATERIALIZED (
                SELECT rowid,CAST(({})*1000000 AS BIGINT) AS score
                FROM search_matches AS search WHERE {})", self.eligible_matches(), self.rank, self.match_filter())
    }

    pub fn scoped_select(&self, scope: &str, fields: &str) -> String {
        format!("WITH eligible AS MATERIALIZED (
                SELECT rowid AS seq,NULL::BIGINT AS identity_seq FROM search
                WHERE rowid<=$2 AND {scope}),
            {} SELECT {fields} FROM search_matches AS search WHERE {}",
            self.eligible_matches(), self.match_filter()).replace("$5", "$3")
    }

    fn match_filter(&self) -> &str {
        if self.exact_candidates { "TRUE" } else { &self.exact }
    }
}

pub(crate) struct ExcerptTerm {
    pub text: String,
    pub word_start: bool,
    pub word_end: bool,
}

pub(crate) fn excerpt_terms(query: &str) -> Vec<ExcerptTerm> {
    let mut parts = Vec::new();
    if let Ok(expression) = parse(query) {
        let mut pending = vec![expression.root];
        while let Some(at) = pending.pop() {
            match &expression.nodes[at] {
                Node::Phrase(words) => parts.push((words.iter().map(|p|p.source.as_str()).collect::<Vec<_>>().join(" "), words.last().unwrap().prefix)),
                Node::Boolean { left, operator, right } => {
                    pending.push(*left);
                    if *operator != "& !" { pending.push(*right); }
                }
            }
        }
    } else {
        // SQLite's additional column/NEAR syntax remains native. Use its
        // positive text fragments for the bounded excerpt projection.
        parts.extend(query.split(|c: char| !c.is_alphanumeric() && c != '_')
            .filter(|word| !word.is_empty() && !matches!(*word,"AND"|"OR"|"NOT"|"NEAR"|"title"|"body"))
            .map(|word|(word.to_owned(),false)));
    }
    let word = |c: char| (c.is_alphanumeric() || c == '_') && !cjk(c);
    parts.into_iter().map(|(text,prefix)| ExcerptTerm {
        word_start: text.chars().next().is_some_and(word),
        word_end: !prefix && text.chars().last().is_some_and(word), text,
    }).collect()
}

pub(crate) fn postgres_query(query: &str) -> Result<PostgresQuery> {
    let expression = parse(query)?;
    let mut phrases = Vec::new();
    let (candidate, exact, rows) = expression.checked(&mut phrases);
    let mut parameter = serde_json::json!({"phrases":phrases});
    let rank_query = if query.chars().any(cjk) {
        candidate
    } else {
        // Existing non-CJK cursors contain the original positional score.
        // Broader candidate matching must not change the score of old hits.
        parameter["ranking"] = serde_json::Value::String(expression.native());
        "to_tsquery('simple'::regconfig,($5::text)::jsonb->>'ranking')".into()
    };
    Ok(PostgresQuery {
        parameter: serde_json::to_string(&parameter)?,
        rank: postgres_rank(&rank_query),
        title_rank: postgres_title_rank(&rank_query),
        candidates: rows,
        exact,
        exact_candidates: expression.exact_candidates(),
    })
}

// Document-local scores do not move when another user imports material or a
// later version arrives between pages. Title matches outweigh incidental body
// mentions; body density distinguishes focused material from long broad text.
fn postgres_rank(query: &str) -> String {
    format!("{}+ts_rank_cd(body_document,({query}),34)", postgres_title_rank(query))
}

fn postgres_title_rank(query: &str) -> String {
    format!("4.0*ts_rank_cd(title_document,({query}),32)")
}

#[derive(Debug, PartialEq)]
enum Token {
    Phrase(String),
    And,
    Or,
    Not,
    Open,
    Close,
    Prefix,
    Join,
}

fn invalid() -> Error {
    Error::Invalid("PostgreSQL search accepts words, quoted phrases, AND/OR/NOT, parentheses and single-word prefixes; column filters, NEAR and initial-token filters are not supported".into())
}

pub(crate) fn query_error(error: aros_storage::Error) -> Error {
    if let aros_storage::Error::Sqlite(rusqlite::Error::SqliteFailure(_, Some(message))) = &error {
        if message.starts_with("fts5: syntax error")
            || message == "unterminated string"
            || message.starts_with("no such column:")
        {
            return Error::Invalid(format!("invalid full-text query: {message}"));
        }
    }
    error.into()
}

fn tokens(query: &str) -> Result<Vec<Token>> {
    let mut chars = query.chars().peekable();
    let mut result = Vec::new();
    while let Some(ch) = chars.next() {
        let token = match ch {
            c if c.is_whitespace() => continue,
            '(' => Token::Open,
            ')' => Token::Close,
            '*' => Token::Prefix,
            '+' => Token::Join,
            '"' => {
                let mut text = String::new();
                loop {
                    match chars.next() {
                        None => return Err(invalid()),
                        Some('"') if chars.peek() == Some(&'"') => {
                            chars.next();
                            text.push('"');
                        }
                        Some('"') => break,
                        Some(c) => text.push(c),
                    }
                }
                if text.is_empty() {
                    return Err(invalid());
                }
                Token::Phrase(text)
            }
            c if bare(c) => {
                let mut text = String::from(c);
                while chars.peek().is_some_and(|c| word_char(*c)) {
                    text.push(chars.next().unwrap());
                }
                match text.as_str() {
                    "AND" => Token::And,
                    "OR" => Token::Or,
                    "NOT" => Token::Not,
                    "NEAR" => return Err(invalid()),
                    _ => Token::Phrase(text),
                }
            }
            _ => return Err(invalid()),
        };
        result.push(token);
    }
    Ok(result)
}

fn bare(c: char) -> bool {
    (!c.is_ascii() && !c.is_whitespace())
        || c.is_ascii_alphanumeric()
        || c == '_'
        || c == '\u{001a}'
}

fn word_char(c: char) -> bool {
    bare(c) || matches!(c, '.' | '\'' | '/' | '-' | '@')
}

fn parse(query: &str) -> Result<Expression> {
    let tokens = tokens(query)?;
    let mut parser = Parser {
        tokens: &tokens,
        at: 0,
        nodes: Vec::new(),
    };
    let result = parser.expression(0, 0)?;
    if parser.at != tokens.len() {
        return Err(invalid());
    }
    Ok(Expression {
        nodes: parser.nodes,
        root: result,
    })
}

struct Parser<'a> {
    tokens: &'a [Token],
    at: usize,
    nodes: Vec<Node>,
}

impl Parser<'_> {
    fn expression(&mut self, minimum: u8, depth: usize) -> Result<usize> {
        if depth > 128 {
            return Err(invalid());
        }
        let mut left = self.atom(depth)?;
        loop {
            // FTS5: implicit AND binds above NOT, explicit AND, then OR.
            let (priority, operator, consume) = match self.tokens.get(self.at) {
                Some(Token::Or) => (1, "|", true),
                Some(Token::And) => (2, "&", true),
                Some(Token::Not) => (3, "& !", true),
                Some(Token::Phrase(_) | Token::Open) => (4, "&", false),
                _ => break,
            };
            if priority < minimum {
                break;
            }
            if consume {
                self.at += 1;
            }
            let right = self.expression(priority + 1, depth + 1)?;
            self.nodes.push(Node::Boolean {
                left,
                operator,
                right,
            });
            left = self.nodes.len() - 1;
        }
        Ok(left)
    }

    fn atom(&mut self, depth: usize) -> Result<usize> {
        if self.tokens.get(self.at) == Some(&Token::Open) {
            self.at += 1;
            let result = self.expression(0, depth + 1)?;
            if self.tokens.get(self.at) != Some(&Token::Close) {
                return Err(invalid());
            }
            self.at += 1;
            return Ok(result);
        }
        let mut parts = vec![self.phrase()?];
        while self.tokens.get(self.at) == Some(&Token::Join) {
            self.at += 1;
            parts.push(self.phrase()?);
        }
        self.nodes.push(Node::Phrase(parts));
        Ok(self.nodes.len() - 1)
    }

    fn phrase(&mut self) -> Result<Part> {
        let Some(Token::Phrase(text)) = self.tokens.get(self.at) else {
            return Err(invalid());
        };
        self.at += 1;
        let prefix = self.tokens.get(self.at) == Some(&Token::Prefix);
        if prefix {
            // Keep the existing single-word prefix contract. Segmentation of a
            // CJK word must not apply the prefix to all its preceding characters.
            if !text.chars().all(char::is_alphanumeric) {
                return Err(invalid());
            }
            self.at += 1;
        }
        Ok(Part {
            text: projection(text).into_owned(),
            prefix,
            source: text.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn flat_expression_compiles_and_drops_without_recursive_tree_depth() {
        let query = vec!["material"; 10_000].join(" OR ");
        let compiled = super::postgres_query(&query).unwrap();
        assert!(compiled.parameter.contains("'material' | 'material'"));
    }
}
