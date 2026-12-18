//! Rebuildable, human-readable Run titles. Source messages remain authoritative;
//! the directory never decodes native history during a product list query.
use crate::Result;
use aros_protocol::{ContentBlock, Message, MessageRole};
use aros_storage::{params, Connection, Sql};
use serde::Deserialize;

const SCHEMA: Sql<'static> = Sql::new("Run directory projection",
    "CREATE TABLE IF NOT EXISTS run_directory(run_id TEXT PRIMARY KEY REFERENCES runs(run_id),title TEXT)",
    "CREATE TABLE IF NOT EXISTS run_directory(run_id TEXT PRIMARY KEY REFERENCES runs(run_id),title TEXT)");
pub(super) const OWNERS_SCHEMA: Sql<'static> = Sql::new("research Run directory owners",
    "CREATE TABLE IF NOT EXISTS research_run_bindings(run_id TEXT PRIMARY KEY REFERENCES runs(run_id),owner TEXT NOT NULL)",
    "CREATE TABLE IF NOT EXISTS research_run_bindings(run_id TEXT PRIMARY KEY REFERENCES runs(run_id),owner TEXT NOT NULL)");
const UPSERT: Sql<'static> = Sql::new("project Run title",
    "INSERT INTO run_directory(run_id,title) VALUES(?1,?2) ON CONFLICT(run_id) DO UPDATE SET title=COALESCE(run_directory.title,excluded.title)",
    "INSERT INTO run_directory(run_id,title) VALUES($1,$2) ON CONFLICT(run_id) DO UPDATE SET title=COALESCE(run_directory.title,excluded.title)");

fn excerpt(text: &str) -> Option<String> {
    let mut title = String::new();
    let mut remaining = 96;
    for line in text.lines().skip_while(|line| line.trim().is_empty()) {
        if line.trim().is_empty() { break; }
        for word in line.split_whitespace() {
            if !title.is_empty() {
                if remaining == 0 { return Some(title); }
                title.push(' ');
                remaining -= 1;
            }
            for character in word.chars() {
                if remaining == 0 { return Some(title.trim_end().into()); }
                if character == '\0' {
                    if remaining < 6 { return Some(title.trim_end().into()); }
                    title.push_str("\\u0000");
                    remaining -= 6;
                } else {
                    title.push(character);
                    remaining -= 1;
                }
            }
        }
    }
    (!title.is_empty()).then_some(title)
}

pub(crate) fn title(messages: &[Message]) -> Option<String> {
    messages.iter().filter(|m| m.role == MessageRole::User).find_map(|message| {
        message.content.iter().find_map(|block| match block {
            ContentBlock::Text { text } => excerpt(text),
            _ => None,
        })
    })
}

pub(crate) fn save(db: &Connection, id: &str, title: Option<String>) -> Result<()> {
    db.execute(UPSERT, params![id, title])?;
    Ok(())
}

#[derive(Deserialize)]
struct TitleMessage { role: MessageRole, content: Vec<TitleBlock> }
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum TitleBlock {
    Text { text: String },
    #[serde(other)]
    Other,
}
fn stored_title(body: &str) -> Result<Option<String>> {
    let messages: Vec<TitleMessage> = serde_json::from_str(body)?;
    Ok(messages.into_iter().filter(|m| m.role == MessageRole::User).find_map(|m| {
        m.content.into_iter().find_map(|block| match block {
            TitleBlock::Text { text } => excerpt(&text),
            TitleBlock::Other => None,
        })
    }))
}

pub(crate) fn initialize(db: &Connection) -> Result<()> {
    db.execute_batch(SCHEMA)?;
    db.execute_batch(OWNERS_SCHEMA)?;
    // New submissions populate the projection in their own transaction. Only
    // preexisting/imported ledgers or an explicitly removed projection need it
    // rebuilt, one history at a time instead of retaining them all in memory.
    let missing = db.query(Sql::new("missing Run titles",
        "SELECT r.run_id FROM runs r LEFT JOIN run_directory d ON d.run_id=r.run_id WHERE d.run_id IS NULL",
        "SELECT r.run_id FROM runs r LEFT JOIN run_directory d ON d.run_id=r.run_id WHERE d.run_id IS NULL"), [])?;
    for row in missing {
        let id: String = row.get(0)?;
        let body: String = db.query_row(Sql::new("Run title source",
            "SELECT body FROM run_contexts WHERE run_id=?1 AND kind='initial'",
            "SELECT body FROM run_contexts WHERE run_id=$1 AND kind='initial'"), [&id], |r| r.get(0))?;
        let mut title = stored_title(&body)?;
        if title.is_none() {
            let mut query = db.prepare(Sql::new("Run user message titles",
                "SELECT body FROM run_messages WHERE run_id=?1 AND json_extract(body,'$.role')='user' ORDER BY ordinal",
                "SELECT body FROM run_messages WHERE run_id=$1 AND index_data::jsonb->>'role'='user' ORDER BY ordinal"))?;
            for body in query.query_map([&id], |r| r.get::<_, String>(0))? {
                let message: TitleMessage = serde_json::from_str(&body?)?;
                title = message.content.iter().find_map(|block| match block {
                    TitleBlock::Text { text } => excerpt(text),
                    TitleBlock::Other => None,
                });
                if title.is_some() { break; }
            }
        }
        save(db, &id, title)?;
    }
    Ok(())
}
