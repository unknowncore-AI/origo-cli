use super::Result;
use crossterm::{
    event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
    style::{style, StyledContent, Stylize},
    terminal,
};
use std::io::{self, IsTerminal, Read, Write};
use unicode_width::UnicodeWidthStr;

fn color() -> bool {
    io::stdin().is_terminal()
        && io::stderr().is_terminal()
        && io::stdout().is_terminal()
        && std::env::var_os("NO_COLOR").is_none()
        && std::env::var("TERM").as_deref() != Ok("dumb")
}

fn columns() -> usize {
    terminal::size()
        .ok()
        .map(|(width, _)| usize::from(width))
        .filter(|width| *width > 0)
        .unwrap_or(80)
}

fn accent(text: &str) -> StyledContent<&str> {
    if color() {
        style(text).cyan().bold()
    } else {
        style(text)
    }
}

fn muted(text: &str, enabled: bool) -> StyledContent<&str> {
    if enabled {
        style(text).dim()
    } else {
        style(text)
    }
}

pub(super) fn line(prompt: &str) -> Result<String> {
    loop {
        eprint!("{}", accent(prompt));
        io::stderr().flush()?;
        let mut value = String::new();
        if io::stdin().read_line(&mut value)? == 0 {
            return Err("Input closed".into());
        }
        if !value.trim().is_empty() {
            return Ok(value.trim().into());
        }
    }
}

pub(super) fn stdin_key() -> Result<String> {
    let mut value = String::new();
    io::stdin().read_to_string(&mut value)?;
    Ok(value.trim().into())
}

/// The key is read directly without terminal echo or a process argument.
pub(super) fn secret(prompt: &str) -> Result<String> {
    terminal::enable_raw_mode()?;
    struct Raw;
    impl Drop for Raw {
        fn drop(&mut self) {
            let _ = terminal::disable_raw_mode();
            eprintln!();
        }
    }
    let _raw = Raw;
    eprint!("{}", accent(prompt));
    io::stderr().flush()?;
    let mut value = String::new();
    loop {
        match event::read()? {
            Event::Key(key) if key.kind != KeyEventKind::Release => match key.code {
                KeyCode::Enter if value.trim().is_empty() => {
                    value.clear();
                    eprint!(
                        "\r\nEnter a key or press Esc to cancel.\r\n{}",
                        accent(prompt)
                    );
                    io::stderr().flush()?;
                }
                KeyCode::Enter => return Ok(value.trim().into()),
                KeyCode::Esc => return Err("Model setup cancelled".into()),
                KeyCode::Char('c' | 'd') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    return Err("Model setup cancelled".into())
                }
                KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    value.clear()
                }
                KeyCode::Backspace => {
                    value.pop();
                }
                KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    value.push(ch)
                }
                _ => {}
            },
            Event::Paste(text) => value.push_str(&text),
            _ => {}
        }
    }
}

pub(super) fn provider(catalog: &super::ModelProviderCatalog) -> Result<String> {
    let mut ids: Vec<_> = catalog.profiles.iter().map(|p| p.id.as_str()).collect();
    ids.push("custom");
    ids.sort_unstable();
    let styled = color();
    let width = ids.iter().map(|s| s.width()).max().unwrap_or(0) + 6;
    let count = (columns() / width).clamp(1, 4);
    eprintln!("\n{}\n", accent("Connect a model"));
    for (row, group) in ids.chunks(count).enumerate() {
        let mut line = String::new();
        for (column, id) in group.iter().enumerate() {
            let n = format!("{:>2}.", row * count + column + 1);
            line.push_str(&format!("{} {id}", muted(&n, styled)));
            line.push_str(&" ".repeat(width - 4 - id.width()));
        }
        eprintln!("{}", line.trim_end());
    }
    eprintln!(
        "\n{}\n{}",
        muted("Enter a provider number or ID.", styled),
        muted("Use custom for your own server.", styled)
    );
    loop {
        let value = line("Provider: ")?;
        if let Some(id) = value
            .parse::<usize>()
            .ok()
            .and_then(|n| n.checked_sub(1))
            .and_then(|n| ids.get(n))
        {
            return Ok(id.to_string());
        }
        if let Some(id) = ids.iter().find(|id| id.eq_ignore_ascii_case(&value)) {
            return Ok(id.to_string());
        }
        eprintln!("Choose a provider from the list above.");
    }
}

pub(super) fn model(choices: &[(String, Option<String>)], manual: bool) -> Result<String> {
    if manual || choices.is_empty() {
        return line(if manual {
            "Deployed model name: "
        } else {
            "Model ID: "
        });
    }
    let styled = color();
    let width = columns();
    eprintln!("\n{}\n", accent("Choose a model"));
    for (i, (id, label)) in choices.iter().enumerate() {
        let n = format!("{:>3}.", i + 1);
        let id: String = id.chars().filter(|c| !c.is_control()).collect();
        let name = label
            .as_deref()
            .filter(|name| {
                !name.chars().any(char::is_control) && id.width() + name.width() + 8 <= width
            })
            .map(|name| format!(" · {name}"))
            .unwrap_or_default();
        eprintln!("{} {id}{}", muted(&n, styled), muted(&name, styled));
    }
    eprintln!();
    let value = line("Model (number or ID): ")?;
    Ok(value
        .parse::<usize>()
        .ok()
        .and_then(|n| n.checked_sub(1))
        .and_then(|n| choices.get(n))
        .map(|item| item.0.clone())
        .unwrap_or(value))
}
