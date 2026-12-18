use super::super::{display, Result};
use crossterm::{
    cursor::{MoveToColumn, MoveUp},
    event::{
        self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEventKind,
        KeyModifiers,
    },
    execute, queue,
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

// A soft wrap shares a text offset with the next row. The caret at that
// offset belongs to the next row. An explicit newline owns its own offset.
#[derive(Default)]
struct View {
    rows: Vec<std::ops::Range<usize>>,
    top: usize,
    row: usize,
    column: Option<usize>,
    drawn: usize,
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
            } else {
                let size = cells(ch);
                if used > 0 && used + size > cols {
                    self.rows.push(start..i);
                    start = i;
                    used = 0;
                }
                used += size;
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

    // Streaming output always starts above the entire editor, even when
    // the caret sits several lines into an unfinished message.
    fn erase(&mut self, out: &mut impl Write) -> io::Result<()> {
        if self.drawn == 0 {
            return queue!(out, MoveToColumn(0));
        }
        let above = self.row - self.top;
        if above > 0 {
            queue!(out, MoveUp(above as u16))?;
        }
        let clear = if self.drawn > 1 {
            ClearType::FromCursorDown
        } else {
            ClearType::CurrentLine
        };
        queue!(out, MoveToColumn(0), Clear(clear))?;
        self.drawn = 0;
        Ok(())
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

pub(super) struct Console {
    interactive: bool,
    pipe: Option<mpsc::Receiver<io::Result<String>>>,
    text: Vec<char>,
    cursor: usize,
    prompt: String,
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
            dirty: true,
            history: Vec::new(),
            history_index: None,
            draft: Default::default(),
            view: View::default(),
            live: None,
        })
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
        let same = self.live.as_ref().is_some_and(|(run, _)| run == id);
        let mut column = if same {
            self.live.as_ref().unwrap().1
        } else {
            0
        };
        let mut output = io::stdout().lock();
        let cols = terminal::size()
            .map(|size| usize::from(size.0))
            .unwrap_or(80)
            .max(1);
        if self.interactive {
            self.view.erase(&mut output)?;
            if same {
                // The input line lives below the last stream line. A full-width
                // line continues on the input row, without overwriting its tail.
                if column < cols {
                    queue!(output, MoveUp(1), MoveToColumn(column as u16))?;
                } else {
                    column = 0;
                }
            } else {
                write!(output, "{}\r\n", display::plain(actor))?;
            }
            write!(output, "{}\r\n", text.replace('\n', "\r\n"))?;
        } else {
            if !same {
                if self.live.is_some() {
                    writeln!(output)?;
                }
                writeln!(output, "{}", display::plain(actor))?;
            }
            write!(output, "{text}")?;
        }
        for ch in text.chars() {
            if ch == '\n' {
                column = 0;
                continue;
            }
            let width = if ch == '\t' {
                8 - column % 8
            } else {
                ch.width().unwrap_or(0)
            };
            if column + width > cols {
                column = 0;
            }
            column += width;
        }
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
        let (cols, lines) = terminal::size().unwrap_or((80, 24));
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
        for row in view.rows.iter().skip(view.top).take(height) {
            if view.drawn == 0 {
                write!(frame, "{prompt}")?;
            } else {
                write!(frame, "\r\n{indent}")?;
            }
            for &ch in &self.text[row.clone()] {
                write!(frame, "{}", if ch == '\t' { '⇥' } else { ch })?;
            }
            view.drawn += 1;
        }
        let below = view.top + view.drawn - 1 - view.row;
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
                self.view.column = None;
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
