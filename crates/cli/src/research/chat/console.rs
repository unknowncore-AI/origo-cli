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
pub(super) struct Console {
    interactive: bool,
    pipe: Option<mpsc::Receiver<io::Result<String>>>,
    text: Vec<char>,
    cursor: usize,
    prompt: String,
    dirty: bool,
    history: Vec<Vec<char>>,
    history_index: Option<usize>,
    draft: Vec<char>,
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
            draft: Vec::new(),
            live: None,
        })
    }

    pub(super) fn write(&mut self, text: &str) -> Result<()> {
        let text = display::plain(text);
        let mut output = io::stdout().lock();
        let live = self.live.take().is_some();
        if self.interactive {
            queue!(output, MoveToColumn(0), Clear(ClearType::CurrentLine))?;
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
            queue!(output, MoveToColumn(0), Clear(ClearType::CurrentLine))?;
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
                execute!(io::stdout(), MoveToColumn(0), Clear(ClearType::CurrentLine))?;
                write!(io::stdout(), "\r\n")?;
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
        let cols = terminal::size().map(|size| size.0 as usize).unwrap_or(80);
        let width = |ch: &char| {
            if matches!(*ch, '\n' | '\t') {
                1
            } else {
                ch.width().unwrap_or(0)
            }
        };
        let full_width: usize = self.prompt.chars().map(|ch| ch.width().unwrap_or(0)).sum();
        let prompt = if full_width + 3 >= cols {
            "> "
        } else {
            &self.prompt
        };
        let prompt_width: usize = prompt.chars().map(|ch| ch.width().unwrap_or(0)).sum();
        let available = cols.saturating_sub(prompt_width + 1).max(1);
        let mut start = self.cursor;
        let mut preceding_width = 0;
        while start > 0 {
            let next = width(&self.text[start - 1]);
            if preceding_width + next >= available {
                break;
            }
            preceding_width += next;
            start -= 1;
        }
        let mut end = start;
        let mut used = 0;
        while end < self.text.len() && used + width(&self.text[end]) <= available {
            used += width(&self.text[end]);
            end += 1;
        }
        let visible: String = self.text[start..end]
            .iter()
            .map(|ch| match *ch {
                '\n' => '↵',
                '\t' => '⇥',
                other => other,
            })
            .collect();
        let column = prompt_width + preceding_width;
        let mut output = io::stdout().lock();
        queue!(output, MoveToColumn(0), Clear(ClearType::CurrentLine))?;
        write!(output, "{prompt}{visible}")?;
        queue!(output, MoveToColumn(column.min(u16::MAX as usize) as u16))?;
        output.flush()?;
        self.dirty = false;
        Ok(())
    }

    pub(super) fn input(&mut self, prompt: &str) -> Result<Input> {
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
                self.live = None;
                self.dirty = true;
            }
            Event::Paste(text) => {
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
                match key.code {
                    KeyCode::Char('c') if control => return Ok(Input::Exit),
                    KeyCode::Char('d') if control && self.text.is_empty() => {
                        return Ok(Input::Exit)
                    }
                    KeyCode::Enter if key.modifiers.contains(KeyModifiers::ALT) => {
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
                        self.draft.clear();
                        self.dirty = true;
                        execute!(io::stdout(), MoveToColumn(0), Clear(ClearType::CurrentLine))?;
                        return Ok(Input::Line(line));
                    }
                    KeyCode::Left => self.cursor = self.cursor.saturating_sub(1),
                    KeyCode::Right => self.cursor = (self.cursor + 1).min(self.text.len()),
                    KeyCode::Home => self.cursor = 0,
                    KeyCode::End => self.cursor = self.text.len(),
                    KeyCode::Char('a') if control => self.cursor = 0,
                    KeyCode::Char('e') if control => self.cursor = self.text.len(),
                    KeyCode::Backspace if self.cursor > 0 => {
                        self.cursor -= 1;
                        self.text.remove(self.cursor);
                    }
                    KeyCode::Delete if self.cursor < self.text.len() => {
                        self.text.remove(self.cursor);
                    }
                    KeyCode::Up if !self.history.is_empty() => {
                        if self.history_index.is_none() {
                            self.draft = self.text.clone();
                        }
                        let index = self
                            .history_index
                            .unwrap_or(self.history.len())
                            .saturating_sub(1);
                        self.history_index = Some(index);
                        self.text = self.history[index].clone();
                        self.cursor = self.text.len();
                    }
                    KeyCode::Down => {
                        if let Some(index) = self.history_index {
                            if index + 1 < self.history.len() {
                                self.history_index = Some(index + 1);
                                self.text = self.history[index + 1].clone();
                            } else {
                                self.history_index = None;
                                self.text = self.draft.clone();
                            }
                            self.cursor = self.text.len();
                        }
                    }
                    KeyCode::Char(ch) if !control => {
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
            let _ = execute!(
                io::stdout(),
                MoveToColumn(0),
                Clear(ClearType::CurrentLine),
                DisableBracketedPaste
            );
            let _ = terminal::disable_raw_mode();
        }
    }
}
