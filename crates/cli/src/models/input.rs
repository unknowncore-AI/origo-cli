use super::Result;
use crossterm::{
    event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
    terminal,
};
use std::io::{self, Read, Write};

pub(super) fn line(prompt: &str) -> Result<String> {
    eprint!("{prompt}");
    io::stderr().flush()?;
    let mut value = String::new();
    if io::stdin().read_line(&mut value)? == 0 {
        return Err("Input closed".into());
    }
    Ok(value.trim().into())
}

pub(super) fn stdin_key() -> Result<String> {
    let mut value = String::new();
    io::stdin().read_to_string(&mut value)?;
    Ok(value.trim().into())
}

/// The key is read directly without terminal echo or a process argument.
pub(super) fn secret(prompt: &str) -> Result<String> {
    eprint!("{prompt}");
    io::stderr().flush()?;
    terminal::enable_raw_mode()?;
    struct Raw;
    impl Drop for Raw {
        fn drop(&mut self) {
            let _ = terminal::disable_raw_mode();
            eprintln!();
        }
    }
    let _raw = Raw;
    let mut value = String::new();
    loop {
        match event::read()? {
            Event::Key(key) if key.kind != KeyEventKind::Release => match key.code {
                KeyCode::Enter => return Ok(value.trim().into()),
                KeyCode::Esc => return Err("Model setup cancelled".into()),
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    return Err("Model setup cancelled".into())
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
    let width = ids.iter().map(|s| s.len()).max().unwrap_or(0) + 6;
    let columns = (usize::from(terminal::size().map_or(80, |s| s.0)) / width).clamp(1, 4);
    eprintln!("\nConnect a model\n");
    for (row, group) in ids.chunks(columns).enumerate() {
        let line: String = group
            .iter()
            .enumerate()
            .map(|(column, id)| {
                let n = row * columns + column + 1;
                format!("{n:>2}. {id:<pad$}", pad = width - 4)
            })
            .collect();
        eprintln!("{}", line.trim_end());
    }
    eprintln!("\nChoose a number or ID. Use custom for your own gateway or model server.");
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
    for (i, (id, label)) in choices.iter().enumerate() {
        let name = label
            .as_ref()
            .map(|text| format!(" · {text}"))
            .unwrap_or_default();
        eprintln!("{:>3}. {id}{name}", i + 1);
    }
    let value = line("Model (number or ID): ")?;
    Ok(value
        .parse::<usize>()
        .ok()
        .and_then(|n| n.checked_sub(1))
        .and_then(|n| choices.get(n))
        .map(|item| item.0.clone())
        .unwrap_or(value))
}
