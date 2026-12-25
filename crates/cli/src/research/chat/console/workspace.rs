use super::super::{display, field, ResearchApi, Value};
use super::{browser::Browser, clip, paint, study::Study, transcript::Transcript, Tone};
use crossterm::{
    cursor::{Hide, MoveTo, Show},
    event::{KeyCode, KeyEvent, KeyModifiers},
    queue,
    terminal::{Clear, ClearType},
};
use std::io::{self, Write};
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Copy, PartialEq)]
enum Pane {
    Study,
    Files,
    Results,
}

/// The session owns one transcript and one composer. The side pane can take
/// focus, but never replaces either of them, even on a narrow terminal.
pub(super) struct Workspace {
    api: ResearchApi,
    roots: Value,
    title: String,
    pub transcript: Transcript,
    study: Study,
    offset: usize,
    page: usize,
    tab: Pane,
    pinned: bool,
    pub focused: bool,
    files: Option<Browser>,
    results: Option<Browser>,
    previous: Vec<String>,
    pub resume: String,
}

impl Workspace {
    pub(super) fn new(api: &ResearchApi, session: &Value, resume: String) -> Self {
        let roots = serde_json::json!({
            "id":session["id"], "working_directory":session["working_directory"],
            "session_directory":session["session_directory"]
        });
        Self {
            api: api.clone(),
            roots,
            title: display::subject(session),
            transcript: Transcript::open(session),
            study: Study::new(session),
            offset: 0,
            page: 1,
            tab: Pane::Study,
            pinned: true,
            focused: false,
            files: None,
            results: None,
            previous: Vec::new(),
            resume,
        }
    }

    pub(super) fn update(&mut self, session: &Value) {
        if self.roots["working_directory"] != session["working_directory"]
            || self.roots["session_directory"] != session["session_directory"]
        {
            self.roots["working_directory"] = session["working_directory"].clone();
            self.roots["session_directory"] = session["session_directory"].clone();
            self.files = None;
            self.results = None;
            if self.tab != Pane::Study {
                let (focused, pinned) = (self.focused, self.pinned);
                self.select(self.tab);
                (self.focused, self.pinned) = (focused, pinned);
            }
        }
        self.title = display::subject(session);
        self.study.update(session);
    }
    pub(super) fn answer_id(&self) -> Option<&str> {
        self.study.answer_id.as_deref()
    }
    fn browser(&mut self) -> Option<&mut Browser> {
        match self.tab {
            Pane::Study => None,
            Pane::Files => self.files.as_mut(),
            Pane::Results => self.results.as_mut(),
        }
    }
    pub(super) fn poll(&mut self) -> bool {
        self.browser().is_some_and(Browser::poll)
    }
    fn select(&mut self, tab: Pane) {
        self.tab = tab;
        self.focused = true;
        self.pinned = true;
        let browser = match self.tab {
            Pane::Study => return,
            Pane::Files => &mut self.files,
            Pane::Results => &mut self.results,
        };
        if let Some(browser) = browser {
            browser.refresh();
        } else {
            *browser = Some(Browser::new(
                self.api.clone(),
                &self.roots,
                tab == Pane::Results,
                None,
            ));
        }
    }
    pub(super) fn open_result(&mut self, path: &str) {
        self.tab = Pane::Results;
        self.focused = true;
        self.results = Some(Browser::new(
            self.api.clone(),
            &self.roots,
            true,
            Some(path),
        ));
    }
    pub(super) fn command(&mut self, line: &str) -> bool {
        match line {
            "/study" => self.select(Pane::Study),
            "/files" => self.select(Pane::Files),
            "/results" => self.select(Pane::Results),
            _ => return false,
        }
        true
    }
    pub(super) fn resize(&mut self) {
        self.previous.clear();
    }
    pub(super) fn key(&mut self, key: KeyEvent, menu: bool) -> bool {
        use KeyCode::*;
        match key.code {
            F(2) => self.select(Pane::Study),
            F(3) => self.select(Pane::Files),
            F(4) => self.select(Pane::Results),
            Char('b') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                if self.focused || self.pinned && display::terminal_size().0 >= 100 {
                    self.pinned = false;
                    self.focused = false;
                } else {
                    self.select(self.tab);
                }
            }
            Tab if !menu && !self.focused && self.pinned && display::terminal_size().0 >= 100 => {
                self.focused = true;
            }
            Tab if !menu && !self.focused => self.select(self.tab),
            Tab | Esc if self.focused => self.focused = false,
            Left | Right if self.focused => {
                let next = match (self.tab, key.code == Right) {
                    (Pane::Study, true) | (Pane::Results, false) => Pane::Files,
                    (Pane::Files, true) | (Pane::Study, false) => Pane::Results,
                    _ => Pane::Study,
                };
                self.select(next);
            }
            _ if self.focused => {
                if let Some(browser) = self.browser() {
                    if browser.key(key) {
                        return true;
                    }
                } else {
                    match key.code {
                        Up => self.offset = self.offset.saturating_sub(1),
                        Down => self.offset = self.offset.saturating_add(1),
                        PageUp => self.offset = self.offset.saturating_sub(self.page),
                        PageDown => self.offset = self.offset.saturating_add(self.page),
                        Home => self.offset = 0,
                        End => self.offset = usize::MAX,
                        Enter => self.focused = false,
                        _ => {
                            self.focused = false;
                            return false;
                        }
                    }
                    return true;
                }
                self.focused = false;
                return false;
            }
            PageUp | PageDown => self.transcript.page(key.code == PageUp),
            End | Esc if self.transcript.scrolled() && !menu => self.transcript.latest(),
            _ => return false,
        }
        true
    }

    fn side(&mut self, width: usize, height: usize) -> Vec<String> {
        if height == 0 {
            return vec![];
        }
        let label = if width < 32 {
            paint(
                Tone::Accent,
                clip(
                    match self.tab {
                        Pane::Study => "Study",
                        Pane::Files => "Files",
                        Pane::Results => "Results",
                    },
                    width,
                ),
            )
        } else {
            [
                (Pane::Study, "F2 Study"),
                (Pane::Files, "F3 Files"),
                (Pane::Results, "F4 Results"),
            ]
            .into_iter()
            .map(|(tab, label)| {
                if self.tab != tab {
                    paint(Tone::Muted, label)
                } else if self.focused {
                    paint(Tone::Selected, format!("› {label}"))
                } else {
                    paint(Tone::Accent, format!("› {label}"))
                }
            })
            .collect::<Vec<_>>()
            .join("  ")
        };
        let mut rows = vec![label];
        if height >= 7 {
            rows.push(String::new());
        }
        let available = height - rows.len();
        if let Some(browser) = self.browser() {
            rows.extend(browser.rows(width, available));
        } else {
            let total = self.study.height(width);
            let span = available.saturating_sub(usize::from(available >= 5 && total > available));
            self.page = span.saturating_sub(1).max(1);
            self.offset = self.offset.min(total.saturating_sub(span));
            rows.extend(self.study.rows(width, span, self.offset));
            if span < available {
                let hint = if self.focused {
                    "↑↓ scroll"
                } else {
                    "Tab to scroll"
                };
                rows.push(paint(
                    Tone::Muted,
                    clip(
                        &format!(
                            "{hint}   {}–{} / {total}",
                            self.offset + 1,
                            self.offset + span
                        ),
                        width,
                    ),
                ));
            }
        }
        rows
    }

    fn header(&self, width: usize, status: &str) -> String {
        let id = clip(field(&self.roots, "id"), 16);
        let status = status
            .strip_suffix(" · Ready for your next message")
            .unwrap_or(status);
        let tone = if status.starts_with("Waiting for your") || status.starts_with("Reconnecting") {
            Tone::Star
        } else if status == "Research complete" {
            Tone::Success
        } else {
            Tone::Accent
        };
        let full = width
            >= crate::PRODUCT.width()
                + id.width()
                + status.width()
                + self.title.width().min(36)
                + 11;
        let badge_width = if full {
            crate::PRODUCT.width() + 5 + id.width()
        } else {
            id.width()
        };
        if width < badge_width + 22 {
            return paint(tone, clip(status, width));
        }
        let badge = if full {
            format!(
                "{} {}  {}",
                paint(Tone::Brand, "Q↗"),
                paint(Tone::Title, crate::PRODUCT),
                paint(Tone::Muted, id)
            )
        } else {
            paint(Tone::Title, id)
        };
        let room = width - badge_width - 3;
        let status = clip(status, room);
        let title = if room > status.width() + 15 {
            clip(&self.title, room - status.width() - 2)
        } else {
            String::new()
        };
        let gap = " ".repeat(room.saturating_sub(title.width() + status.width()));
        format!("{badge}   {title}{gap}{}", paint(tone, status))
    }

    pub(super) fn hint(&self, width: usize) -> &'static str {
        if self.focused {
            let plot = match self.tab {
                Pane::Study => false,
                Pane::Files => self.files.as_ref().is_some_and(Browser::plotting),
                Pane::Results => self.results.as_ref().is_some_and(Browser::plotting),
            };
            if plot && width >= 62 {
                "← → pane   PgUp PgDn jump   Home End limits   Esc message"
            } else if width >= 62 {
                "← → switch pane   ↑ ↓ scroll   Esc return to message"
            } else {
                "← → pane   Esc back"
            }
        } else if self.transcript.scrolled() {
            "PgUp / PgDn scroll    End follow latest"
        } else if self.pinned && width >= 99 {
            "Tab focus panel    Ctrl+B hide panel    PgUp history    /exit detach"
        } else if width >= 63 {
            "F2 study   F3 files   F4 results   PgUp scroll   /exit to detach"
        } else if width >= 36 {
            "F2 study   F3 files   F4 results"
        } else {
            "Tab panel  / commands"
        }
    }
    /// Rows use absolute positions. Editing one character writes only its row,
    /// without erasing the transcript or reprinting the file preview over SSH.
    pub(super) fn draw(
        &mut self,
        width: usize,
        height: usize,
        status: &str,
        bottom: Vec<String>,
        cursor: (usize, usize),
    ) -> io::Result<()> {
        let w = width.saturating_sub(1).max(1);
        let h = height.saturating_sub(bottom.len());
        let mut frame = Vec::with_capacity(height);
        let pad = usize::from(w >= 12);
        let inner = w - 2 * pad;
        let margin = " ".repeat(pad);
        if h > 0 {
            frame.push(format!("{margin}{}", self.header(inner, status)));
        }
        if h > 4 {
            let rule = if let Some(route) = &self.api.shared {
                let scope = clip(&format!("─ Shared: {}/{} ", route.owner, route.project), w);
                let remaining = w.saturating_sub(scope.width());
                scope + &"─".repeat(remaining)
            } else {
                "─".repeat(w)
            };
            frame.push(paint(Tone::Muted, rule));
        }
        let body = h.saturating_sub(frame.len());
        if body > 0 {
            let split = self.pinned && width >= 100;
            let single = self.focused && !split;
            let sidebar = if split {
                if self.tab == Pane::Study {
                    (inner / 3).clamp(32, 60)
                } else {
                    (inner * 2 / 5).clamp(36, 72)
                }
            } else {
                inner
            };
            let left = if split { inner - sidebar - 3 } else { inner };
            let history = if single {
                vec![]
            } else {
                self.transcript.rows(left, body)
            };
            let side = if split || single {
                self.side(sidebar, body)
            } else {
                vec![]
            };
            let rail = paint(
                if self.focused {
                    Tone::Accent
                } else {
                    Tone::Muted
                },
                "│",
            );
            for i in 0..body {
                let mut row = margin.clone();
                if let Some(line) = history.get(i) {
                    row.push_str(line);
                }
                if split {
                    row.push_str(&format!("\x1b[{}G{rail} ", pad + left + 2));
                }
                if let Some(line) = side.get(i) {
                    row.push_str(line);
                }
                frame.push(row);
            }
        }
        frame.extend(bottom);
        let mut out = Vec::new();
        queue!(out, Hide)?;
        if self.previous.is_empty() {
            queue!(out, Clear(ClearType::All))?;
        }
        for (i, row) in frame.iter().enumerate() {
            if self.previous.get(i) == Some(row) {
                continue;
            }
            queue!(out, MoveTo(0, i as u16), Clear(ClearType::CurrentLine))?;
            out.extend_from_slice(row.as_bytes());
        }
        if !self.focused {
            queue!(out, MoveTo(cursor.0 as u16, (h + cursor.1) as u16), Show)?;
        }
        let mut stdout = io::stdout().lock();
        stdout.write_all(&out)?;
        stdout.flush()?;
        self.previous = frame;
        Ok(())
    }
}
