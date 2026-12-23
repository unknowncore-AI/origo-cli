use crossterm::style::{style, Stylize};
use unicode_width::UnicodeWidthChar;

#[derive(Clone, Copy)]
pub(super) enum Tone {
    Normal,
    Accent,
    Brand,
    Success,
    Star,
    Muted,
    Title,
    Selected,
}

pub(super) fn paint(tone: Tone, value: impl std::fmt::Display) -> String {
    if std::env::var_os("NO_COLOR").is_some() || std::env::var("TERM").as_deref() == Ok("dumb") {
        return value.to_string();
    }
    let text = style(value);
    match tone {
        Tone::Normal => text,
        Tone::Accent => text.cyan(),
        Tone::Brand => text.with(crossterm::style::Color::AnsiValue(69)).bold(),
        Tone::Success => text.green(),
        Tone::Star => text.yellow(),
        Tone::Muted => text.dim(),
        Tone::Title => text.bold(),
        Tone::Selected => text.black().on_cyan().bold(),
    }
    .to_string()
}

pub(super) fn clip(value: &str, width: usize) -> String {
    let mut room = width;
    let mut text = String::new();
    for ch in value.chars().filter(|ch| !ch.is_control()) {
        let Some(left) = room.checked_sub(ch.width().unwrap_or(0)) else {
            while room == 0 && !text.is_empty() {
                room += text.pop().unwrap().width().unwrap_or(0);
            }
            if room > 0 {
                text.push('…');
            }
            break;
        };
        room = left;
        text.push(ch);
    }
    text
}
