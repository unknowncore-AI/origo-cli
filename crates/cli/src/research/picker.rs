use super::{display, field, ResearchApi, Result};
use crossterm::{
    cursor::{Hide, MoveTo, Show},
    event::{
        self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEventKind,
        KeyModifiers,
    },
    execute, queue,
    style::{Attribute, SetAttribute},
    terminal::{self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen},
};
use std::io::{self, IsTerminal, Write};
use unicode_width::UnicodeWidthChar;

struct Screen;

impl Drop for Screen {
    fn drop(&mut self) {
        let _ = execute!(
            io::stdout(),
            SetAttribute(Attribute::Reset),
            DisableBracketedPaste,
            Show,
            LeaveAlternateScreen
        );
        let _ = terminal::disable_raw_mode();
    }
}

struct Study {
    id: String,
    subject: String,
    status: String,
    search: String,
}

fn phrase(text: &str) -> String {
    text.split(|ch: char| ch.is_whitespace() || ch.is_control())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn filter_line(query: &str, width: u16) -> String {
    let label = if width >= 13 { "Filter: " } else { "/" };
    let mut remaining = usize::from(width.saturating_sub(1)).saturating_sub(label.len());
    let mut start = query.len();
    for (offset, ch) in query.char_indices().rev() {
        let cells = ch.width().unwrap_or(0);
        if cells + usize::from(offset > 0) > remaining {
            return format!("{label}…{}", &query[start..]);
        }
        remaining -= cells;
        if cells != 0 {
            start = offset;
        }
    }
    format!("{label}{query}")
}

fn page(
    api: &ResearchApi,
    cursor: Option<String>,
    studies: &mut Vec<Study>,
) -> Result<Option<String>> {
    let mut params = vec![
        ("life", "active".into()),
        ("archive", "active".into()),
        ("limit", "100".into()),
        ("page", "1".into()),
    ];
    if let Some(cursor) = cursor {
        params.push(("cursor", cursor));
    }
    let data = api.request(&["sessions"], &params, None)?;
    let rows = data
        .as_array()
        .or_else(|| data["items"].as_array())
        .ok_or("Missing session list")?;
    for row in rows {
        let id = field(row, "id");
        let title = field(row, "title");
        let goal = field(row, "goal");
        studies.push(Study {
            id: id.into(),
            subject: display::subject(row),
            status: display::status(row),
            search: if title == goal {
                format!("{id}\n{}", phrase(goal))
            } else {
                format!("{id}\n{}\n{}", phrase(title), phrase(goal))
            }
            .to_lowercase(),
        });
    }
    Ok(data["next_cursor"].as_str().map(str::to_owned))
}

fn line(out: &mut impl Write, y: u16, width: u16, text: &str) -> io::Result<()> {
    queue!(out, MoveTo(0, y))?;
    let mut remaining = usize::from(width.saturating_sub(1));
    for ch in text.chars().filter(|ch| !ch.is_control()) {
        let Some(space) = remaining.checked_sub(ch.width().unwrap_or(0)) else {
            break;
        };
        write!(out, "{ch}")?;
        remaining = space;
    }
    Ok(())
}

pub(super) fn select(api: &ResearchApi) -> Result<Option<String>> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(
            "The session picker needs a terminal. Use sessions --json and resume --session ID."
                .into(),
        );
    }
    let mut studies = Vec::new();
    let mut more = page(api, None, &mut studies)?;
    if studies.is_empty() {
        println!("No sessions to resume.");
        return Ok(None);
    }
    terminal::enable_raw_mode()?;
    let _screen = Screen;
    let mut out = io::stdout().lock();
    execute!(out, EnterAlternateScreen, Hide, EnableBracketedPaste)?;
    let mut query = String::new();
    let mut selected = 0usize;
    loop {
        let needle = phrase(&query).to_lowercase();
        let matches: Vec<_> = studies
            .iter()
            .filter(|study| study.search.contains(&needle))
            .collect();
        let last = matches.len().saturating_sub(1);
        let (width, height) = display::terminal_size();
        let count = usize::from(height.saturating_sub(4)).max(1);
        let first = selected
            .saturating_sub(count / 2)
            .min(matches.len().saturating_sub(count));
        queue!(out, Clear(ClearType::All))?;
        let older = if more.is_some() {
            "  ·  Tab for older sessions"
        } else {
            ""
        };
        line(
            &mut out,
            0,
            width,
            &format!(
                "Resume session  ·  {} of {}{older}",
                matches.len(),
                studies.len()
            ),
        )?;
        line(&mut out, 1, width, &filter_line(&query, width))?;
        for (i, study) in matches.iter().skip(first).take(count).enumerate() {
            let active = i + first == selected;
            let marker = if active { "›" } else { " " };
            if active {
                queue!(out, SetAttribute(Attribute::Reverse))?;
            }
            line(
                &mut out,
                i as u16 + 2,
                width,
                &format!("{marker} {}  {}", study.id, study.subject),
            )?;
            if active {
                queue!(out, SetAttribute(Attribute::Reset))?;
            }
        }
        let status = matches
            .get(selected)
            .map_or("No matching sessions", |s| s.status.as_str());
        line(&mut out, height.saturating_sub(2), width, status)?;
        line(
            &mut out,
            height.saturating_sub(1),
            width,
            "↑ ↓ Move  ·  Enter Open  ·  Esc Cancel",
        )?;
        out.flush()?;
        match event::read()? {
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                match key.code {
                    KeyCode::Esc => return Ok(None),
                    KeyCode::Char('c') if ctrl => return Ok(None),
                    KeyCode::Enter => {
                        if let Some(study) = matches.get(selected) {
                            return Ok(Some(study.id.clone()));
                        }
                    }
                    KeyCode::Up => selected = selected.saturating_sub(1),
                    KeyCode::Down => selected = (selected + 1).min(last),
                    KeyCode::PageUp => selected = selected.saturating_sub(count),
                    KeyCode::PageDown => selected = (selected + count).min(last),
                    KeyCode::Home => selected = 0,
                    KeyCode::End => selected = last,
                    KeyCode::Tab if more.is_some() => more = page(api, more, &mut studies)?,
                    KeyCode::Char('u') if ctrl => {
                        query.clear();
                        selected = 0;
                    }
                    KeyCode::Backspace => {
                        query.pop();
                        selected = 0;
                    }
                    KeyCode::Char(c) if !ctrl && !c.is_control() => {
                        query.push(c);
                        selected = 0;
                    }
                    _ => (),
                }
            }
            Event::Paste(text) => {
                query.push_str(&phrase(&text));
                selected = 0;
            }
            _ => (),
        }
    }
}

#[test]
fn pasted_filters_match_wrapped_goals_and_show_the_edited_end() {
    let query = phrase("观点\r\n  分析\tαβ");
    assert_eq!(query, "观点 分析 αβ");
    assert_eq!(filter_line(&query, 17), "Filter: …分析 αβ");
    assert_eq!(filter_line(&query, 21), "Filter: 观点 分析 αβ");
}
