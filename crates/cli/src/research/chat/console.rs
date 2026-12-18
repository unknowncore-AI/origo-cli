use super::super::{display, Result};
use crossterm::{
    cursor::{MoveToColumn, MoveUp},
    event::{
        self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEventKind,
        KeyModifiers,
    },
    execute, queue,
    style::{Attribute, SetAttribute},
    terminal::{self, Clear, ClearType},
};
use std::{
    io::{self, BufRead, IsTerminal, Write},
    sync::mpsc,
    thread,
    time::Duration,
};
use unicode_width::UnicodeWidthChar;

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

fn width(chars: &[char]) -> usize {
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
        for (i, &ch) in text.iter().enumerate() {
            if ch == '\n' {
                self.rows.push(start..i);
                start = i + 1;
                used = 0;
            } else if advance(&mut used, ch, cols) {
                self.rows.push(start..i);
                start = i;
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
            .get_or_insert_with(|| width(&text[start..cursor]));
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
            write!(out, "{}\r\n", display::plain(actor))?;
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

pub(super) struct Console {
    interactive: bool,
    pipe: Option<mpsc::Receiver<io::Result<String>>>,
    text: Vec<char>,
    cursor: usize,
    prompt: String,
    status: String,
    dirty: bool,
    history: Vec<Vec<char>>,
    history_index: Option<usize>,
    draft: (Vec<char>, usize),
    view: View,
    live: Option<(String, usize)>,
}

impl Console {
    pub(super) fn open() -> Result<Self> {
        let interactive = io::stdin().is_terminal() && io::stdout().is_terminal();
        let pipe = if interactive {
            terminal::enable_raw_mode()?;
            if let Err(error) = execute!(io::stdout(), EnableBracketedPaste) {
                let _ = terminal::disable_raw_mode();
                return Err(error.into());
            }
            None
        } else {
            let (send, receive) = mpsc::channel();
            thread::spawn(move || {
                for line in io::stdin().lock().lines() {
                    if send.send(line).is_err() {
                        break;
                    }
                }
            });
            Some(receive)
        };
        Ok(Self {
            interactive,
            pipe,
            text: Vec::new(),
            cursor: 0,
            prompt: String::new(),
            status: String::new(),
            dirty: true,
            history: Vec::new(),
            history_index: None,
            draft: Default::default(),
            view: View::default(),
            live: None,
        })
    }

    pub(super) fn status(&mut self, text: String) {
        self.status = text;
        self.dirty = true;
    }

    pub(super) fn write(&mut self, text: &str) -> Result<()> {
        let text = display::plain(text);
        let mut output = io::stdout().lock();
        let live = self.live.take().is_some();
        if self.interactive {
            self.view.erase(&mut output)?;
            write!(output, "{}\r\n\r\n", text.replace('\n', "\r\n"))?;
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

    fn redraw(&mut self) -> Result<()> {
        if !self.interactive || !self.dirty {
            return Ok(());
        }
        let (cols, lines) = display::terminal_size();
        let cols = usize::from(cols);
        let height = usize::from(lines.saturating_sub(2)).clamp(1, 8);
        let prompt = if self.prompt.chars().map(cells).sum::<usize>() + 3 < cols {
            &self.prompt
        } else if cols >= 5 {
            "> "
        } else {
            ""
        };
        let prefix = prompt.chars().map(cells).sum::<usize>();
        let mut frame = Vec::new();
        let view = &mut self.view;
        view.erase(&mut frame)?;
        view.layout(
            &self.text,
            self.cursor,
            cols.saturating_sub(prefix + 1).max(1),
            height,
        );
        let indent = " ".repeat(prefix);
        let end = (view.top + height).min(view.rows.len());
        for (i, row) in view.rows[view.top..end].iter().enumerate() {
            if i == 0 {
                write!(frame, "{prompt}")?;
            } else {
                write!(frame, "\r\n{indent}")?;
            }
            for &ch in &self.text[row.clone()] {
                write!(frame, "{}", if ch == '\t' { '⇥' } else { ch })?;
            }
        }
        let mut below = end - 1 - view.row;
        if lines >= 4 && cols >= 16 && !self.status.is_empty() {
            write!(frame, "\r\n")?;
            queue!(frame, SetAttribute(Attribute::Dim))?;
            let mut room = cols - 1;
            for ch in self.status.chars().filter(|ch| !ch.is_control()) {
                let Some(left) = room.checked_sub(cells(ch)) else {
                    break;
                };
                write!(frame, "{ch}")?;
                room = left;
            }
            queue!(frame, SetAttribute(Attribute::Reset))?;
            below += 1;
        }
        if below > 0 {
            queue!(frame, MoveUp(below as u16))?;
        }
        let column = prefix + width(&self.text[view.rows[view.row].start..self.cursor]);
        queue!(
            frame,
            MoveToColumn(column.min(cols.saturating_sub(1)) as u16)
        )?;
        let mut output = io::stdout().lock();
        output.write_all(&frame)?;
        output.flush()?;
        view.drawn = Some(Frame {
            indent: prefix,
            above: view.row - view.top,
        });
        self.dirty = false;
        Ok(())
    }

    fn history(&mut self, older: bool) {
        let index = self.history_index.unwrap_or(self.history.len());
        if older && index == 0 || !older && self.history_index.is_none() {
            return;
        }
        if self.history_index.is_none() {
            self.draft = (std::mem::take(&mut self.text), self.cursor);
        }
        let next = if older { index - 1 } else { index + 1 };
        self.history_index = self.history.get(next).map(|entry| {
            self.text.clone_from(entry);
            self.cursor = self.text.len();
            next
        });
        if self.history_index.is_none() {
            (self.text, self.cursor) = std::mem::take(&mut self.draft);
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

    fn complete(&mut self) -> Result<()> {
        let options = super::completions(&self.text);
        if let Some(first) = options.first() {
            let prefix: Vec<_> = first
                .chars()
                .enumerate()
                .take_while(|&(i, ch)| options.iter().all(|s| s.chars().nth(i) == Some(ch)))
                .map(|(_, ch)| ch)
                .collect();
            if prefix.len() > self.text.len() {
                self.text = prefix;
                self.cursor = self.text.len();
            } else if options.len() > 1 {
                self.write(&options.join("  "))?;
            }
        }
        Ok(())
    }

    pub(super) fn input(&mut self, prompt: &str) -> Result<Input> {
        self.read(prompt, false)
    }

    pub(super) fn chat_input(&mut self, prompt: &str) -> Result<Input> {
        self.read(prompt, true)
    }

    fn read(&mut self, prompt: &str, commands: bool) -> Result<Input> {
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
        if !event::poll(Duration::from_millis(50))? {
            return Ok(Input::Waiting);
        }
        match event::read()? {
            Event::Resize(_, _) => {
                self.view.resize(
                    &self.text,
                    self.cursor,
                    usize::from(display::terminal_size().0),
                );
                self.live = None;
                self.dirty = true;
            }
            Event::Paste(text) => {
                self.view.column = None;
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
                match key.code {
                    KeyCode::Char('c') if control => return Ok(Input::Exit),
                    KeyCode::Char('d') if control && self.text.is_empty() => {
                        return Ok(Input::Exit)
                    }
                    KeyCode::Tab if commands && self.cursor == self.text.len() => {
                        self.complete()?
                    }
                    KeyCode::Enter if alt => {
                        self.text.insert(self.cursor, '\n');
                        self.cursor += 1;
                    }
                    KeyCode::Enter => {
                        let line: String = self.text.iter().collect();
                        if !line.trim().is_empty() {
                            self.history.push(self.text.clone());
                            if self.history.len() > 100 {
                                self.history.remove(0);
                            }
                        }
                        self.text.clear();
                        self.cursor = 0;
                        self.history_index = None;
                        self.draft = Default::default();
                        self.dirty = true;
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
            let _ = self.view.erase(&mut output);
            let _ = execute!(output, DisableBracketedPaste);
            let _ = terminal::disable_raw_mode();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
