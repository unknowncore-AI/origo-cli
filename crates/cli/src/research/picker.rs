use super::{
    display, field,
    terminal::{clip, paint, Tone},
    ResearchApi, Result,
};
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
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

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
            status: display::progress(row),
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

fn cell(
    out: &mut impl Write,
    x: u16,
    y: u16,
    width: u16,
    text: &str,
    tone: Tone,
) -> io::Result<()> {
    queue!(out, MoveTo(x, y))?;
    write!(out, "{}", paint(tone, clip(text, usize::from(width))))
}

fn render(
    matches: &[&Study],
    total: usize,
    more: bool,
    selected: usize,
    query: &str,
) -> io::Result<usize> {
    use Tone::*;
    let (cols, height) = display::terminal_size();
    let pad = if cols >= 44 { 2 } else { 0 };
    let width = cols.saturating_sub(pad + 1);
    let header = u16::from(height >= 4);
    let filter = u16::from(height >= 2 && total > 0);
    let detail = u16::from(height >= 5 && !matches.is_empty());
    let keys = u16::from(height >= 3);
    let gap = u16::from(height >= 9);
    let start = header + filter + gap;
    let count = usize::from(height - start - detail - keys - gap);
    let first = selected
        .saturating_sub(count / 2)
        .min(matches.len().saturating_sub(count));
    let visible = &matches[first..(first + count).min(matches.len())];
    let mut frame = Vec::new();
    queue!(frame, Clear(ClearType::All))?;
    let mut line = |x, y, w, text: &str, tone| cell(&mut frame, x + pad, y, w, text, tone);
    if header > 0 {
        line(0, 0, width, "Resume session", Title)?;
        if width >= 24 && total > 0 {
            let tally = format!(
                "{} of {total}{}",
                matches.len(),
                if more { "+" } else { "" }
            );
            line(17, 0, width - 17, &tally, Muted)?;
        }
    }
    if filter > 0 {
        if query.is_empty() {
            let hint = if width >= 32 {
                "Filter: Type a title, goal or ID"
            } else {
                "Type to filter"
            };
            line(0, header, width, hint, Muted)?;
        } else {
            line(0, header, width, &filter_line(query, width + 1), Normal)?;
        }
    }
    if visible.is_empty() {
        let message = if total == 0 {
            "No sessions to resume."
        } else {
            "No matching sessions"
        };
        line(0, start, width, message, Normal)?;
    }
    let status_x = width.saturating_sub(30).min(84);
    let title_width = if width >= 60 { status_x - 2 } else { width };
    for (i, study) in visible.iter().enumerate() {
        let y = start + i as u16;
        let active = i + first == selected;
        let marker = if active { "› " } else { "  " };
        let title = if study.subject.is_empty() {
            &study.id
        } else {
            &study.subject
        };
        line(
            0,
            y,
            title_width,
            &format!("{marker}{title}"),
            if active { Accent } else { Normal },
        )?;
        if width >= 60 {
            let label = study.status.split(" · ").next().unwrap_or_default();
            line(
                status_x,
                y,
                width - status_x,
                label,
                if active { Title } else { Muted },
            )?;
        }
    }
    let footer = start + visible.len().max(1) as u16 + gap;
    if detail > 0 {
        let study = matches[selected];
        let (label, tail) = study
            .status
            .split_once(" · ")
            .unwrap_or((&study.status, ""));
        let text = if width >= 60 && label.width() <= usize::from(width - status_x) {
            if tail.is_empty() {
                study.id.clone()
            } else {
                format!("{}  ·  {tail}", study.id)
            }
        } else if study.id.width() + 5 + label.width() <= usize::from(width) {
            format!("{}  ·  {}", study.id, study.status)
        } else {
            study.status.clone()
        };
        line(0, footer, width, &text, Normal)?;
    }
    if keys > 0 {
        let mut hint = if total == 0 {
            "Esc Back".to_owned()
        } else {
            let extra = if more {
                "   Tab Older"
            } else if !query.is_empty() {
                "   Ctrl+U Clear"
            } else {
                ""
            };
            format!("↑↓ Move   Enter Open   Esc Back{extra}")
        };
        if hint.width() > usize::from(width) {
            hint = if more {
                "Esc  ↑↓  ↵  Tab Older"
            } else {
                "Esc  ↑↓  ↵ Open"
            }
            .into();
        }
        line(0, footer + detail, width, &hint, Muted)?;
    }
    let mut out = io::stdout().lock();
    out.write_all(&frame)?;
    out.flush()?;
    Ok(count)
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
    terminal::enable_raw_mode()?;
    let _screen = Screen;
    execute!(
        io::stdout(),
        EnterAlternateScreen,
        Hide,
        EnableBracketedPaste
    )?;
    let mut query = String::new();
    let mut selected = 0usize;
    loop {
        let needle = phrase(&query).to_lowercase();
        let matches: Vec<_> = studies
            .iter()
            .filter(|study| study.search.contains(&needle))
            .collect();
        let last = matches.len().saturating_sub(1);
        let count = render(&matches, studies.len(), more.is_some(), selected, &query)?;
        match event::read()? {
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                match key.code {
                    KeyCode::Esc => return Ok(None),
                    KeyCode::Char('c') if ctrl => return Ok(None),
                    KeyCode::Enter if studies.is_empty() => return Ok(None),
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
