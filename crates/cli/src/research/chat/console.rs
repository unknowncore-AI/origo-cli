mod browser;
pub(super) mod demo;
mod menu;
mod plot;
mod study;
mod transcript;
mod workspace;
use super::{ResearchApi, Value};
use workspace::Workspace;
mod welcome;
use super::super::{display, Result};
use crossterm::{
    cursor::{MoveTo, MoveToColumn, MoveUp},
    event::{
        self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEventKind,
        KeyModifiers,
    },
    execute, queue,
    terminal::{self, Clear, ClearType, LeaveAlternateScreen},
};
use std::{
    io::{self, BufRead, IsTerminal, Write},
    sync::mpsc,
    thread,
    time::Duration,
};
use unicode_width::UnicodeWidthChar;
pub(in crate::research) use welcome::Home;

use super::super::terminal::{clip, paint, Tone};

pub(super) enum Input {
    Waiting,
    Exit,
    Line(String),
}

fn cells(ch: char) -> usize {
    match ch {
        '\t' | '\n' => 1,
        _ => ch.width().unwrap_or(0),
    }
}

fn width_of(chars: &[char]) -> usize {
    chars.iter().copied().map(cells).sum()
}

fn advance(column: &mut usize, ch: char, cols: usize) -> bool {
    let size = cells(ch);
    let wraps = *column > 0 && *column + size > cols;
    *column = if wraps { size } else { *column + size };
    wraps
}

struct Frame {
    indent: usize,
    above: usize,
}

#[derive(Default)]
struct View {
    rows: Vec<std::ops::Range<usize>>,
    top: usize,
    row: usize,
    column: Option<usize>,
    drawn: Option<Frame>,
}

impl View {
    fn layout(&mut self, text: &[char], cursor: usize, cols: usize, height: usize) {
        self.rows.clear();
        let (mut start, mut used) = (0, 0);
        let mut boundary = 0;
        for (i, &ch) in text.iter().enumerate() {
            if ch == '\n' {
                self.rows.push(start..i);
                start = i + 1;
                used = 0;
            } else {
                if advance(&mut used, ch, cols) {
                    // Keep short words intact. Long paths and text without spaces still wrap by cell.
                    let split =
                        if boundary > start && !ch.is_whitespace() && i - boundary < cols / 2 {
                            let word_width = width_of(&text[boundary..=i]);
                            if word_width <= cols {
                                used = word_width;
                                boundary
                            } else {
                                i
                            }
                        } else {
                            i
                        };
                    self.rows.push(start..split);
                    start = split;
                }
                if ch.is_whitespace() {
                    boundary = i + 1;
                }
            }
        }
        self.rows.push(start..text.len());
        self.row = self.rows.partition_point(|r| r.start <= cursor) - 1;
        self.top = self
            .top
            .min(self.row)
            .min(self.rows.len().saturating_sub(height))
            .max((self.row + 1).saturating_sub(height));
    }

    fn vertical(&mut self, text: &[char], cursor: usize, up: bool) -> Option<usize> {
        let target = if up {
            self.row.checked_sub(1)?
        } else {
            self.row + 1
        };
        let row = self.rows.get(target)?;
        let start = self.rows[self.row].start;
        let goal = *self
            .column
            .get_or_insert_with(|| width_of(&text[start..cursor]));
        let mut used = 0;
        let mut next = row.start;
        while next < row.end && used + cells(text[next]) <= goal {
            used += cells(text[next]);
            next += 1;
        }
        if self.rows.get(target + 1).is_some_and(|r| r.start == next) {
            next = previous(text, next);
        }
        Some(next)
    }

    fn resize(&mut self, text: &[char], cursor: usize, cols: usize) {
        self.column = None;
        let Some(frame) = &mut self.drawn else {
            return;
        };
        frame.above = self.row - self.top;
        for row in &self.rows[self.top..=self.row] {
            let wraps = frame.indent.saturating_sub(1) / cols;
            let mut column = frame.indent - wraps * cols;
            frame.above += wraps;
            for &ch in &text[row.start..row.end.min(cursor + 1)] {
                frame.above += usize::from(advance(&mut column, ch, cols));
            }
        }
    }

    fn erase(&mut self, out: &mut impl Write) -> io::Result<()> {
        if let Some(frame) = self.drawn.take() {
            if frame.above > 0 {
                queue!(out, MoveUp(frame.above.min(u16::MAX as usize) as u16))?;
            }
            queue!(out, MoveToColumn(0), Clear(ClearType::FromCursorDown))
        } else {
            queue!(out, MoveToColumn(0))
        }
    }
}

fn previous(text: &[char], cursor: usize) -> usize {
    let mut i = cursor.saturating_sub(1);
    while i > 0 && cells(text[i]) == 0 {
        i -= 1;
    }
    i
}

fn following(text: &[char], cursor: usize) -> usize {
    let mut i = (cursor + 1).min(text.len());
    while i < text.len() && cells(text[i]) == 0 {
        i += 1;
    }
    i
}

fn write_chunk(
    out: &mut impl Write,
    actor: &str,
    text: &str,
    previous: Option<usize>,
    cols: usize,
) -> io::Result<usize> {
    let (mut column, text) = match previous {
        None => {
            write!(out, "{}\r\n", paint(Tone::Accent, display::plain(actor)))?;
            (0, text)
        }
        Some(column) if column < cols => {
            queue!(out, MoveUp(1), MoveToColumn(column as u16))?;
            (column, text)
        }
        Some(_) => (0, text.strip_prefix('\n').unwrap_or(text)),
    };
    write!(out, "{}\r\n", text.replace('\n', "\r\n"))?;
    for ch in text.chars() {
        match ch {
            '\n' => column = 0,
            '\t' => column = (column + 8 - column % 8).min(cols - 1),
            _ => {
                advance(&mut column, ch, cols);
            }
        }
    }
    Ok(column)
}

struct Recall {
    index: usize,
    draft: (Vec<char>, usize),
}

#[derive(Default)]
struct SavedDraft {
    text: Vec<char>,
    cursor: usize,
    recall: Option<Recall>,
    menu: menu::Menu,
}

#[derive(Default)]
pub(super) struct Console {
    interactive: bool,
    pipe: Option<mpsc::Receiver<io::Result<String>>>,
    text: Vec<char>,
    cursor: usize,
    prompt: String,
    status: String,
    dirty: bool,
    history: Vec<Vec<char>>,
    recall: Option<Recall>,
    view: View,
    live: Option<(String, usize)>,
    home: Option<welcome::Welcome>,
    workspace: Option<Workspace>,
    last_header: Vec<u8>,
    anchor: usize,
    menu: menu::Menu,
    saved: Option<SavedDraft>,
    pub(super) form: Option<super::form::Form>,
}

impl Console {
    pub(super) fn open() -> Result<Self> {
        let mut console = Self::default();
        if io::stdin().is_terminal() && io::stdout().is_terminal() {
            terminal::enable_raw_mode()?;
            if let Err(error) = execute!(io::stdout(), EnableBracketedPaste) {
                let _ = terminal::disable_raw_mode();
                return Err(error.into());
            }
            console.interactive = true;
        } else {
            let (send, receive) = mpsc::channel();
            thread::spawn(move || {
                for line in io::stdin().lock().lines() {
                    if send.send(line).is_err() {
                        break;
                    }
                }
            });
            console.pipe = Some(receive);
        }
        console.dirty = true;
        console.anchor = usize::MAX;
        Ok(console)
    }

    pub(super) fn workspace(
        &mut self,
        api: &ResearchApi,
        session: &Value,
        resume: &str,
        result: Option<&str>,
    ) -> Result<bool> {
        if !self.interactive || std::env::var("TERM").as_deref() == Ok("dumb") {
            return Ok(false);
        }
        let mut workspace = Workspace::new(api, session, resume.to_owned());
        if let Some(path) = result {
            workspace.open_result(path);
        }
        self.workspace = Some(workspace);
        execute!(io::stdout(), terminal::EnterAlternateScreen)?;
        Ok(true)
    }

    pub(super) fn detach(&mut self) -> Result<()> {
        if let Some(workspace) = self.workspace.take() {
            execute!(io::stdout(), crossterm::cursor::Show, LeaveAlternateScreen)?;
            self.write(&format!("Detached. Return with {}", workspace.resume))?;
        }
        Ok(())
    }
    pub(super) fn update(&mut self, session: &Value) {
        if let Some(workspace) = &mut self.workspace {
            workspace.update(session);
            self.dirty = true;
        }
    }
    pub(super) fn panel(&mut self, line: &str) -> bool {
        let handled = self.workspace.as_mut().is_some_and(|w| w.command(line));
        self.dirty |= handled;
        handled
    }
    pub(super) fn inspect(&mut self, text: &str) -> Result<()> {
        if let Some(workspace) = &mut self.workspace {
            workspace.transcript.inspect(&display::plain(text));
            self.dirty = true;
            Ok(())
        } else {
            self.write(text)
        }
    }

    pub(super) fn status(&mut self, text: String) {
        self.status = text;
        self.dirty = true;
    }

    pub(super) fn opening(&mut self, text: &str) -> Result<()> {
        if !self.interactive {
            return self.write(text);
        }
        let text = display::plain(text);
        let (metadata, history) = text.split_once("\n\n").unwrap_or((&text, ""));
        let mut out = io::stdout().lock();
        let mut lines = metadata.lines();
        let heading = lines.next().unwrap_or_default();
        let (id, state) = heading.split_once(" · ").unwrap_or((heading, ""));
        write!(
            out,
            "\r\n  {}  {}   {}\r\n",
            paint(Tone::Accent, "Q↗"),
            paint(Tone::Title, id),
            paint(Tone::Accent, state)
        )?;
        if let Some(title) = lines.next() {
            write!(out, "  {}\r\n", paint(Tone::Title, title))?;
        }
        for line in lines {
            write!(out, "  {}\r\n", paint(Tone::Muted, line))?;
        }
        write!(out, "\r\n")?;
        out.flush()?;
        drop(out);
        if !history.is_empty() {
            self.write(history)?;
        }
        Ok(())
    }

    pub(super) fn write(&mut self, text: &str) -> Result<()> {
        let text = display::plain(text);
        let mut output = io::stdout().lock();
        if let Some(workspace) = &mut self.workspace {
            workspace.transcript.push(&text);
            self.dirty = true;
            return Ok(());
        }
        let live = self.live.take().is_some();
        if self.interactive {
            self.view.erase(&mut output)?;
            for line in text.split('\n') {
                if matches!(
                    line,
                    "You" | "Spirit" | "Orchestrator" | "Preceptor" | "Constructor" | "Actuator"
                ) {
                    write!(output, "{}\r\n", paint(Tone::Accent, line))?;
                } else if line.starts_with("Use /history ")
                    || line.starts_with("Return with ")
                    || line.starts_with("Type / for ")
                {
                    write!(output, "{}\r\n", paint(Tone::Muted, line))?;
                } else {
                    write!(output, "{line}\r\n")?;
                }
            }
            write!(output, "\r\n")?;
        } else {
            if live {
                writeln!(output)?;
            }
            writeln!(output, "{text}")?;
        }
        output.flush()?;
        self.dirty = true;
        Ok(())
    }

    pub(super) fn stream(&mut self, id: &str, actor: &str, text: &str) -> Result<()> {
        let text = display::plain(text);
        if text.is_empty() {
            return Ok(());
        }
        if let Some(workspace) = &mut self.workspace {
            workspace
                .transcript
                .stream(id, &display::plain(actor), &text);
            self.dirty = true;
            return Ok(());
        }
        let previous = self
            .live
            .as_ref()
            .filter(|(run, _)| run == id)
            .map(|(_, column)| *column);
        let mut output = io::stdout().lock();
        let column = if self.interactive {
            self.view.erase(&mut output)?;
            write_chunk(
                &mut output,
                actor,
                &text,
                previous,
                usize::from(display::terminal_size().0),
            )?
        } else {
            if previous.is_none() {
                if self.live.is_some() {
                    writeln!(output)?;
                }
                writeln!(output, "{}", display::plain(actor))?;
            }
            write!(output, "{text}")?;
            0
        };
        output.flush()?;
        self.live = Some((id.into(), column));
        self.dirty = true;
        Ok(())
    }

    pub(super) fn finish_stream(&mut self, id: &str) -> Result<()> {
        if let Some(workspace) = &mut self.workspace {
            workspace.transcript.finish(id);
            self.dirty = true;
            return Ok(());
        }
        if self.live.as_ref().is_some_and(|(run, _)| run == id) {
            self.live = None;
            if self.interactive {
                let mut output = io::stdout().lock();
                self.view.erase(&mut output)?;
                write!(output, "\r\n")?;
            } else {
                writeln!(io::stdout())?;
            }
            io::stdout().flush()?;
            self.dirty = true;
        }
        Ok(())
    }

    fn menu_options(&self) -> Vec<menu::Entry> {
        if self.form.is_some() || self.workspace.as_ref().is_some_and(|w| w.focused) {
            return Vec::new();
        }
        self.menu.options(self.home.is_some(), &self.text)
    }

    fn redraw(&mut self) -> Result<()> {
        let placeholder = self.form.as_ref().map_or("Send a message or type / for commands", super::form::Form::hint);
        if let Some(w) = &mut self.workspace {
            self.dirty |= w.poll();
        }
        if !self.interactive || !self.dirty {
            return Ok(());
        }
        let (cols, lines) = display::terminal_size();
        let (width, lines) = (usize::from(cols.saturating_sub(1)), usize::from(lines));
        let home = self.home.is_some();
        let options = self.menu_options();
        if !options.is_empty() && self.menu.index >= options.len() {
            self.menu.index = 0;
        }
        let footer = usize::from(lines >= 3 && width >= 10);
        let rules = usize::from(lines >= 6 && width >= 18);
        let available = lines - footer - (if home { 2 } else { 1 }) * rules;
        let body = if self.workspace.is_some() {
            (lines / 3).min(4).min(available.saturating_sub(1))
        } else {
            0
        };
        let available = available - body;
        let menu = self
            .menu
            .rows(&options, width, available.saturating_sub(1).min(7));
        let reserved = self
            .home
            .as_ref()
            .map_or(0, |home| home.note.lines().count());
        let height = (available - menu.len())
            .saturating_sub(reserved)
            .clamp(1, if home { 12 } else { 8 });
        let prompt = if self.prompt.chars().map(cells).sum::<usize>() + 2 < width {
            &self.prompt
        } else if width >= 4 {
            "› "
        } else {
            ""
        };
        let prefix = prompt.chars().map(cells).sum::<usize>();
        let mut frame = Vec::new();
        let view = &mut self.view;
        view.layout(
            &self.text,
            self.cursor,
            width.saturating_sub(prefix).max(1),
            height,
        );
        let end = (view.top + height).min(view.rows.len());
        let visible = end - view.top;
        let rule = paint(Tone::Muted, "─".repeat(width));
        if let Some(workspace) = &mut self.workspace {
            let scrolled = workspace.transcript.scrolled();
            let mut bottom = menu;
            let hint = if !bottom.is_empty() {
                let keys = if width >= 58 {
                    "↑↓ select   Enter choose   Tab complete   Esc close"
                } else {
                    "↑↓  Enter  Tab  Esc"
                };
                format!("{}/{}  {keys}", self.menu.index + 1, options.len())
            } else if self.form.is_some() && !workspace.focused {
                "/back  Esc discard".to_owned()
            } else if self.saved.is_some() && !workspace.focused {
                "Esc back to draft".to_owned()
            } else {
                workspace.hint(width).to_owned()
            };
            if rules != 0 {
                bottom.push(rule);
            }
            let caret = bottom.len() + view.row - view.top;
            let column = prefix + width_of(&self.text[view.rows[view.row].start..self.cursor]);
            for (i, row) in view.rows[view.top..end].iter().enumerate() {
                let label = if i == 0 {
                    paint(
                        if workspace.focused {
                            Tone::Muted
                        } else {
                            Tone::Accent
                        },
                        prompt,
                    )
                } else {
                    " ".repeat(prefix)
                };
                let input = if self.text.is_empty() {
                    paint(
                        Tone::Muted,
                        clip(placeholder, width.saturating_sub(prefix)),
                    )
                } else {
                    clip(
                        &self.text[row.clone()]
                            .iter()
                            .collect::<String>()
                            .replace('\t', "⇥"),
                        width.saturating_sub(prefix),
                    )
                };
                bottom.push(format!("{label}{input}"));
            }
            if footer != 0 {
                let count = if view.rows.len() > visible {
                    format!("{}/{}  ", view.row + 1, view.rows.len())
                } else {
                    String::new()
                };
                bottom.push(paint(Tone::Muted, clip(&format!("  {count}{hint}"), width)));
            }
            workspace.draw(
                usize::from(cols),
                lines,
                &self.status,
                bottom,
                (column.min(width), caret),
            )?;
            self.dirty = scrolled != workspace.transcript.scrolled();
            return Ok(());
        }
        if let Some(welcome) = &self.home {
            let start = available - menu.len() - visible;
            let notes = if menu.is_empty() {
                welcome.notes(width, start.saturating_sub(1))
            } else {
                Vec::new()
            };
            let heading = welcome.header(
                width,
                start.saturating_sub(notes.len() + 1),
                &self.text,
                !menu.is_empty(),
            );
            let offset = usize::from(start > heading.len() + notes.len() + 1);
            let mut top = Vec::new();
            for (i, row) in heading.iter().enumerate() {
                queue!(top, MoveTo(0, (offset + i) as u16))?;
                write!(top, "{row}")?;
            }
            if top != self.last_header || self.anchor == usize::MAX {
                queue!(frame, MoveTo(0, 0), Clear(ClearType::All))?;
                frame.extend_from_slice(&top);
                self.last_header = top;
            }
            queue!(
                frame,
                MoveTo(0, self.anchor.min(start - notes.len()) as u16),
                Clear(ClearType::FromCursorDown)
            )?;
            self.anchor = start - notes.len();
            queue!(frame, MoveTo(0, self.anchor as u16))?;
            for row in notes {
                write!(frame, "{row}\r\n")?;
            }
            for row in &menu {
                write!(frame, "{row}\r\n")?;
            }
            if rules != 0 {
                write!(frame, "{rule}\r\n")?;
            }
        } else {
            view.erase(&mut frame)?;
        }
        let indent = " ".repeat(prefix);
        for (i, row) in view.rows[view.top..end].iter().enumerate() {
            if i == 0 {
                write!(frame, "{}", paint(Tone::Accent, prompt))?;
            } else {
                write!(frame, "\r\n{indent}")?;
            }
            let line = &self.text[row.clone()];
            if line.starts_with(&['#']) && home {
                write!(
                    frame,
                    "{}",
                    paint(
                        Tone::Title,
                        line.iter().collect::<String>().replace('\t', "⇥")
                    )
                )?;
            } else {
                for &ch in line {
                    write!(frame, "{}", if ch == '\t' { '⇥' } else { ch })?;
                }
            }
        }
        if self.text.is_empty() {
            let hint = if home {
                if width < 58 {
                    "Research goal"
                } else {
                    "Research goal: paste a brief or describe your objective"
                }
            } else {
                placeholder
            };
            write!(
                frame,
                "{}",
                paint(Tone::Muted, clip(hint, width.saturating_sub(prefix)))
            )?;
        }
        let mut below = end - 1 - view.row;
        if rules != 0 {
            write!(frame, "\r\n{rule}")?;
            below += 1;
        }
        if !home {
            for row in &menu {
                write!(frame, "\r\n{row}")?;
            }
            below += menu.len();
        }
        if footer != 0 {
            let mut hint = if !menu.is_empty() {
                let keys = if width >= 58 {
                    "↑↓ select   Enter choose   Tab complete   Esc close"
                } else {
                    "↑↓  Enter  Tab  Esc"
                };
                format!("{}/{}  {keys}", self.menu.index + 1, options.len())
            } else if let Some(welcome) = &self.home {
                let mut hints = vec![];
                if !welcome.materials.is_empty() {
                    hints.push(format!("{} attached", welcome.materials.len()));
                }
                if self.saved.is_some() {
                    hints.push("Esc back to draft".into());
                }
                if self.text.is_empty() {
                    hints.push("/ commands".into());
                    hints.push("Ctrl+R resume".into());
                } else if self.text.first() != Some(&'/') {
                    hints.push("Ctrl+O commands".into());
                }
                hints.push("Enter submit".into());
                hints.push("Alt+Enter newline".into());
                hints.join("   ")
            } else {
                if unicode_width::UnicodeWidthStr::width(self.status.as_str()) + 2 > width {
                    let state = self.status.split(" · ").next().unwrap_or_default();
                    if let Some(step) = self.status.split(" · ").find(|s| s.starts_with("Step ")) {
                        format!("{step} · {state}")
                    } else {
                        state.to_owned()
                    }
                } else {
                    self.status.clone()
                }
            };
            if view.rows.len() > visible {
                hint = format!("Line {}/{}   {hint}", view.row + 1, view.rows.len());
            }
            write!(
                frame,
                "\r\n  {}",
                paint(Tone::Muted, clip(&hint, width.saturating_sub(2)))
            )?;
            below += 1;
        }
        if below > 0 {
            queue!(frame, MoveUp(below as u16))?;
        }
        let column = prefix + width_of(&self.text[view.rows[view.row].start..self.cursor]);
        queue!(frame, MoveToColumn(column.min(width) as u16))?;
        let mut output = io::stdout().lock();
        output.write_all(&frame)?;
        output.flush()?;
        if !home {
            view.drawn = Some(Frame {
                indent: prefix,
                above: view.row - view.top,
            });
        }
        self.dirty = false;
        Ok(())
    }

    fn history(&mut self, older: bool) {
        let index = self.recall.as_ref().map_or(self.history.len(), |r| r.index);
        if older && index == 0 || !older && self.recall.is_none() {
            return;
        }
        let next = if older { index - 1 } else { index + 1 };
        if let Some(entry) = self.history.get(next) {
            let recall = self.recall.get_or_insert_with(|| Recall {
                index: next,
                draft: (std::mem::take(&mut self.text), self.cursor),
            });
            recall.index = next;
            self.text.clone_from(entry);
            self.cursor = self.text.len();
        } else if let Some(recall) = self.recall.take() {
            (self.text, self.cursor) = recall.draft;
        }
        self.view.column = None;
    }

    fn line_start(&self) -> usize {
        self.text[..self.cursor]
            .iter()
            .rposition(|c| *c == '\n')
            .map_or(0, |i| i + 1)
    }

    fn line_end(&self) -> usize {
        self.text[self.cursor..]
            .iter()
            .position(|c| *c == '\n')
            .map_or(self.text.len(), |i| self.cursor + i)
    }

    fn word(&self, backwards: bool) -> usize {
        let mut i = self.cursor;
        if backwards {
            while i > 0 && self.text[i - 1].is_whitespace() {
                i -= 1;
            }
            while i > 0 && !self.text[i - 1].is_whitespace() {
                i -= 1;
            }
        } else {
            while i < self.text.len() && !self.text[i].is_whitespace() {
                i += 1;
            }
            while i < self.text.len() && self.text[i].is_whitespace() {
                i += 1;
            }
        }
        i
    }

    pub(super) fn open_form(&mut self, form: super::form::Form) -> Result<()> {
        self.save_draft(Vec::new());
        self.write(&form.prompt())?;
        self.form = Some(form);
        Ok(())
    }

    pub(super) fn close_form(&mut self) {
        self.form = None;
        self.restore_draft();
    }

    fn open_commands(&mut self) {
        self.save_draft(vec!['/']);
    }

    fn save_draft(&mut self, input: Vec<char>) {
        let cursor = input.len();
        self.saved = Some(SavedDraft {
            text: std::mem::replace(&mut self.text, input),
            cursor: std::mem::replace(&mut self.cursor, cursor),
            recall: self.recall.take(),
            menu: std::mem::take(&mut self.menu),
        });
    }

    fn restore_draft(&mut self) {
        let draft = self.saved.take().unwrap_or_default();
        self.text = draft.text;
        self.cursor = draft.cursor;
        self.recall = draft.recall;
        self.menu = draft.menu;
        self.dirty = true;
    }

    pub(super) fn read(&mut self, prompt: &str) -> Result<Input> {
        if let Some(pipe) = &self.pipe {
            return match pipe.recv_timeout(Duration::from_millis(50)) {
                Ok(line) => Ok(Input::Line(line?)),
                Err(mpsc::RecvTimeoutError::Timeout) => Ok(Input::Waiting),
                Err(mpsc::RecvTimeoutError::Disconnected) => Ok(Input::Exit),
            };
        }
        if self.prompt != prompt {
            self.prompt = prompt.into();
            self.dirty = true;
        }
        self.redraw()?;
        if !event::poll(Duration::from_millis(if self.workspace.is_some() {
            24
        } else {
            50
        }))? {
            return Ok(Input::Waiting);
        }
        match event::read()? {
            Event::Resize(_, _) => {
                if let Some(w) = &mut self.workspace {
                    w.resize();
                }
                self.anchor = usize::MAX;
                self.view.resize(
                    &self.text,
                    self.cursor,
                    usize::from(display::terminal_size().0),
                );
                self.live = None;
                self.dirty = true;
            }
            Event::Paste(text) => {
                if let Some(w) = &mut self.workspace {
                    w.focused = false;
                }
                self.view.column = None;
                self.menu = menu::Menu::default();
                let chars: Vec<_> = text
                    .replace("\r\n", "\n")
                    .replace('\r', "\n")
                    .chars()
                    .filter(|ch| !ch.is_control() || matches!(*ch, '\n' | '\t'))
                    .collect();
                let count = chars.len();
                self.text.splice(self.cursor..self.cursor, chars);
                self.cursor += count;
                self.dirty = true;
            }
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                let control = key.modifiers.contains(KeyModifiers::CONTROL);
                let alt = key.modifiers.contains(KeyModifiers::ALT);
                if !matches!(key.code, KeyCode::Up | KeyCode::Down) {
                    self.view.column = None;
                }
                self.dirty = true;
                let options = self.menu_options();
                if let Some(w) = &mut self.workspace {
                    if w.key(key, !options.is_empty()) {
                        return Ok(Input::Waiting);
                    }
                }
                match key.code {
                    KeyCode::Char('o' | 'r')
                        if control
                            && (self.home.is_some()
                                || self.workspace.is_some() && key.code == KeyCode::Char('o'))
                            && self.saved.is_none() =>
                    {
                        if key.code == KeyCode::Char('r') {
                            return Ok(Input::Line("/resume".into()));
                        }
                        self.open_commands();
                        return Ok(Input::Waiting);
                    }
                    KeyCode::Esc if self.form.is_some() => {
                        return Ok(Input::Line("/cancel".into()));
                    }
                    KeyCode::Esc if self.saved.is_some() => {
                        self.restore_draft();
                        return Ok(Input::Waiting);
                    }
                    KeyCode::Esc if !options.is_empty() => {
                        if self.text == ['/'] {
                            self.text.clear();
                            self.cursor = 0;
                        }
                        self.menu.hidden = true;
                        return Ok(Input::Waiting);
                    }
                    KeyCode::Up | KeyCode::Down if !options.is_empty() => {
                        let delta = if key.code == KeyCode::Up {
                            options.len() - 1
                        } else {
                            1
                        };
                        self.menu.index = (self.menu.index + delta) % options.len();
                        return Ok(Input::Waiting);
                    }
                    KeyCode::Tab | KeyCode::Enter
                        if !options.is_empty() && !alt && self.cursor == self.text.len() =>
                    {
                        let choice = options[self.menu.index].0;
                        let complete = choice.trim_end().chars().eq(self.text.iter().copied());
                        self.text = choice.chars().collect();
                        if choice == "/answer " {
                            if let Some(id) = self.workspace.as_ref().and_then(Workspace::answer_id)
                            {
                                self.text.extend(id.chars());
                                self.text.push(' ');
                            }
                        }
                        self.cursor = self.text.len();
                        self.menu.hidden = true;
                        if key.code == KeyCode::Tab
                            || choice.ends_with(' ')
                            || (!complete && self.home.is_none() && menu::changes_study(choice))
                        {
                            return Ok(Input::Waiting);
                        }
                    }
                    _ => self.menu = menu::Menu::default(),
                }
                match key.code {
                    KeyCode::Char('c') if control => return Ok(Input::Exit),
                    KeyCode::Char('d') if control && self.text.is_empty() => {
                        return Ok(Input::Exit)
                    }
                    KeyCode::Enter if alt => {
                        self.text.insert(self.cursor, '\n');
                        self.cursor += 1;
                    }
                    KeyCode::Enter => {
                        let line: String = self.text.iter().collect();
                        if self.form.is_some() {
                            self.text.clear();
                            self.cursor = 0;
                            self.recall = None;
                            return Ok(Input::Line(line));
                        }
                        if self.saved.is_some()
                            && (!line.starts_with('/') || line.starts_with("//"))
                        {
                            self.restore_draft();
                            return Ok(Input::Waiting);
                        }
                        if !line.trim().is_empty() {
                            self.history.push(std::mem::take(&mut self.text));
                        }
                        self.restore_draft();
                        if self.history.len() > 100 {
                            self.history.remove(0);
                            if let Some(recall) = &mut self.recall {
                                recall.index = recall.index.saturating_sub(1);
                            }
                        }
                        if self.home.is_some() || self.workspace.is_some() {
                            return Ok(Input::Line(line));
                        }
                        let mut output = io::stdout().lock();
                        self.view.erase(&mut output)?;
                        output.flush()?;
                        return Ok(Input::Line(line));
                    }
                    KeyCode::Left | KeyCode::Right if control || alt => {
                        self.cursor = self.word(key.code == KeyCode::Left)
                    }
                    KeyCode::Left => self.cursor = previous(&self.text, self.cursor),
                    KeyCode::Right => self.cursor = following(&self.text, self.cursor),
                    KeyCode::Home if control => self.cursor = 0,
                    KeyCode::End if control => self.cursor = self.text.len(),
                    KeyCode::Home => self.cursor = self.line_start(),
                    KeyCode::End => self.cursor = self.line_end(),
                    KeyCode::Char('a') if control => self.cursor = self.line_start(),
                    KeyCode::Char('e') if control => self.cursor = self.line_end(),
                    KeyCode::Char('u' | 'w') if control => {
                        let start = if key.code == KeyCode::Char('u') {
                            self.line_start()
                        } else {
                            self.word(true)
                        };
                        self.text.drain(start..self.cursor);
                        self.cursor = start;
                    }
                    KeyCode::Char('k') if control => {
                        let end = self.line_end();
                        let drop_newline = end == self.cursor && end < self.text.len();
                        self.text
                            .drain(self.cursor..end + usize::from(drop_newline));
                    }
                    KeyCode::Backspace if self.cursor > 0 => {
                        let start = if control || alt {
                            self.word(true)
                        } else {
                            previous(&self.text, self.cursor)
                        };
                        self.text.drain(start..self.cursor);
                        self.cursor = start;
                    }
                    KeyCode::Delete if self.cursor < self.text.len() => {
                        let end = if control || alt {
                            self.word(false)
                        } else {
                            following(&self.text, self.cursor)
                        };
                        self.text.drain(self.cursor..end);
                    }
                    KeyCode::Char('p' | 'n') if control => {
                        self.history(key.code == KeyCode::Char('p'))
                    }
                    KeyCode::Up | KeyCode::Down => {
                        let up = key.code == KeyCode::Up;
                        if let Some(cursor) = self.view.vertical(&self.text, self.cursor, up) {
                            self.cursor = cursor;
                        } else {
                            self.history(up);
                        }
                    }
                    KeyCode::Char(ch) if !control && !ch.is_control() => {
                        self.text.insert(self.cursor, ch);
                        self.cursor += 1;
                    }
                    _ => {}
                }
                self.dirty = true;
            }
            _ => {}
        }
        Ok(Input::Waiting)
    }
}

impl Drop for Console {
    fn drop(&mut self) {
        if self.interactive {
            let mut output = io::stdout().lock();
            if self.home.is_some() || self.workspace.is_some() {
                let _ = execute!(output, crossterm::cursor::Show, LeaveAlternateScreen);
            } else {
                let _ = self.view.erase(&mut output);
            }
            let _ = execute!(output, DisableBracketedPaste);
            let _ = terminal::disable_raw_mode();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_recall_does_not_replace_the_draft_or_its_history_position() {
        let mut console = Console::default();
        console.history.push("/status".chars().collect());
        console.text = "原稿 draft".chars().collect();
        console.cursor = 2;
        for in_history in [false, true] {
            if in_history {
                console.history(true);
            }
            console.open_commands();
            console.history(true);
            assert_eq!(console.text.iter().collect::<String>(), "/status");
            console.restore_draft();
            assert_eq!(console.recall.is_some(), in_history);
            console.history(false);
            assert_eq!(console.text.iter().collect::<String>(), "原稿 draft");
            assert_eq!(console.cursor, 2);
        }
    }

    #[test]
    fn panel_focus_suspends_the_menu_without_resetting_its_selection() {
        let api = ResearchApi::new(
            &reqwest::blocking::Client::new(),
            &"http://localhost/".parse().unwrap(),
        );
        let mut console = Console::default();
        console.workspace = Some(Workspace::new(&api, &Value::Null, String::new()));
        console.open_commands();
        console.menu.index = 2;
        let choice = console.menu_options()[console.menu.index];
        assert!(console.panel("/study"));
        assert!(console.menu_options().is_empty());
        let escape = event::KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
        assert!(console.workspace.as_mut().unwrap().key(escape, false));
        assert_eq!(console.menu_options()[console.menu.index], choice);
    }

    #[test]
    fn a_newline_after_a_full_row_renders_the_same_across_chunks() {
        for tail in ["\n下一行", "\n\nnext"] {
            let mut whole = Vec::new();
            let end = write_chunk(&mut whole, "Spirit", &format!("回答ab{tail}"), None, 6).unwrap();
            let mut split = Vec::new();
            let col = write_chunk(&mut split, "Spirit", "回答ab", None, 6).unwrap();
            assert_eq!(
                write_chunk(&mut split, "Spirit", tail, Some(col), 6).unwrap(),
                end
            );
            assert_eq!(split, whole);
        }
    }

    #[test]
    fn shrinking_counts_only_reflow_above_the_caret() {
        let text: Vec<_> = "abc中文\n甲乙丙 more text\nlast".chars().collect();
        let cursor = text.iter().position(|&ch| ch == '丙').unwrap();
        let mut view = View::default();
        view.layout(&text, cursor, 30, 8);
        view.drawn = Some(Frame {
            indent: 2,
            above: 1,
        });
        view.resize(&text, cursor, 6);
        assert_eq!(view.drawn.as_ref().unwrap().above, 3);
        view.resize(&text, cursor, 40);
        assert_eq!(view.drawn.as_ref().unwrap().above, 1);
    }
}
