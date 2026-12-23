use super::super::{display, views::SessionFiles, ResearchApi, Result, Value};
use super::{clip, paint, plot::Plot, Tone, View};
use aros_protocol::{DirectoryEntry, DirectoryListing, EntryKind};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::{sync::mpsc, thread};
use unicode_width::UnicodeWidthStr;

pub(super) struct Browser {
    files: Option<SessionFiles>,
    parents: Vec<Page>,
    page: Page,
    pending: Option<mpsc::Receiver<Content>>,
    height: usize,
}

struct Page {
    path: String,
    file: bool,
    position: usize,
    raw: bool,
    plotting: bool,
    content: Content,
}

enum Content {
    Folder(DirectoryListing),
    Text {
        chars: Vec<char>,
        view: View,
        width: usize,
        truncated: bool,
        plot: Option<Plot>,
    },
    Notice(String),
}

fn name(entry: &DirectoryEntry) -> &str {
    entry.path.rsplit('/').next().unwrap_or_default()
}

fn size(bytes: u64) -> String {
    match bytes {
        0..=1023 => format!("{bytes} B"),
        1024..=1_048_575 => format!("{:.1} KiB", bytes as f64 / 1024.0),
        _ => format!("{:.1} MiB", bytes as f64 / 1_048_576.0),
    }
}

fn load(files: &SessionFiles, path: &str, file: bool) -> Result<Content> {
    if !file {
        let mut listing = files.list(path, 10_000)?;
        listing
            .entries
            .sort_by_key(|e| e.kind != EntryKind::Directory);
        return Ok(Content::Folder(listing));
    }
    let chunk = files.read(path)?;
    if chunk.data.is_empty() {
        return Ok(Content::Notice("Empty file".into()));
    }
    let text = match std::str::from_utf8(&chunk.data) {
        Ok(s) if !s.contains('\0') => s,
        Err(e) if e.error_len().is_none() && chunk.truncated && !chunk.data.contains(&0) => {
            std::str::from_utf8(&chunk.data[..e.valid_up_to()])?
        }
        _ => {
            return Ok(Content::Notice(format!(
                "Binary file · {}",
                size(chunk.total_bytes)
            )))
        }
    };
    Ok(Content::Text {
        chars: display::plain(text).replace('\t', "    ").chars().collect(),
        view: View::default(),
        width: 0,
        truncated: chunk.truncated,
        plot: if chunk.truncated {
            None
        } else {
            Plot::parse(path, text)
        },
    })
}

impl Page {
    fn new(path: String, file: bool) -> Self {
        Self {
            path,
            file,
            position: 0,
            raw: false,
            plotting: false,
            content: Content::Notice(String::new()),
        }
    }

    fn entry(&self) -> Option<&DirectoryEntry> {
        match &self.content {
            Content::Folder(listing) => listing.entries.get(self.position),
            _ => None,
        }
    }

    fn limit(&self, height: usize) -> usize {
        match &self.content {
            Content::Folder(listing) => listing.entries.len().saturating_sub(1),
            Content::Text { view, .. } => view.rows.len().saturating_sub(height),
            Content::Notice(_) => 0,
        }
    }
}

impl Browser {
    pub(super) fn new(
        api: ResearchApi,
        session: &Value,
        results: bool,
        initial: Option<&str>,
    ) -> Self {
        let area = if results { "deliverables" } else { "workspace" };
        let mut page = Page::new(String::new(), false);
        let files = match SessionFiles::new(api, session, area) {
            Ok(files) => Some(files),
            Err(error) => {
                page.content = Content::Notice(error.to_string());
                None
            }
        };
        let mut browser = Self {
            files,
            parents: Vec::new(),
            page,
            pending: None,
            height: 1,
        };
        if let Some(path) = initial.filter(|_| browser.files.is_some()) {
            browser.parents.push(browser.page);
            for (i, _) in path.match_indices('/') {
                browser.parents.push(Page::new(path[..i].into(), false));
            }
            browser.page = Page::new(path.into(), true);
        }
        browser.refresh();
        browser
    }

    pub(super) fn refresh(&mut self) {
        if self.pending.is_some() {
            return;
        }
        let Some(files) = self.files.clone() else {
            return;
        };
        let (send, receive) = mpsc::channel();
        let path = self.page.path.clone();
        let file = self.page.file;
        self.pending = Some(receive);
        thread::spawn(move || {
            let content =
                load(&files, &path, file).unwrap_or_else(|e| Content::Notice(e.to_string()));
            let _ = send.send(content);
        });
    }

    pub(super) fn poll(&mut self) -> bool {
        let Some(receiver) = &self.pending else {
            return false;
        };
        let content = match receiver.try_recv() {
            Ok(content) => content,
            Err(mpsc::TryRecvError::Empty) => return false,
            Err(mpsc::TryRecvError::Disconnected) => Content::Notice("Read interrupted".into()),
        };
        self.pending = None;
        if let (Some(selected), Content::Folder(listing)) = (self.page.entry(), &content) {
            if let Some(index) = listing.entries.iter().position(|e| e.path == selected.path) {
                self.page.position = index;
            }
        }
        self.page.content = content;
        true
    }

    fn openable(&self) -> Option<&DirectoryEntry> {
        if self.pending.is_some() {
            return None;
        }
        self.page
            .entry()
            .filter(|entry| matches!(entry.kind, EntryKind::Directory | EntryKind::File))
    }

    pub(super) fn plotting(&self) -> bool {
        self.page.plotting
    }

    pub(super) fn key(&mut self, key: KeyEvent) -> bool {
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return false;
        }
        if let Content::Text {
            plot: Some(plot), ..
        } = &mut self.page.content
        {
            if key.code == KeyCode::Char('p') {
                if self.page.plotting || self.page.raw {
                    self.page.raw = !self.page.raw;
                }
                return true;
            }
            if self.page.plotting && plot.navigate(key.code) {
                return true;
            }
        }
        let limit = self.page.limit(self.height);
        let at = self.page.position;
        self.page.position = match key.code {
            KeyCode::Home => 0,
            KeyCode::End => limit,
            KeyCode::Up => at.saturating_sub(1),
            KeyCode::Down => (at + 1).min(limit),
            KeyCode::PageUp => at.saturating_sub(self.height),
            KeyCode::PageDown => (at + self.height).min(limit),
            KeyCode::Backspace => {
                if let Some(page) = self.parents.pop() {
                    self.pending = None;
                    self.page = page;
                    self.refresh();
                }
                return true;
            }
            KeyCode::Enter => {
                if let Some(entry) = self.openable() {
                    let path = if self.page.path.is_empty() {
                        name(entry).to_owned()
                    } else {
                        format!("{}/{}", self.page.path, name(entry))
                    };
                    let child = Page::new(path, entry.kind == EntryKind::File);
                    self.parents.push(std::mem::replace(&mut self.page, child));
                    self.refresh();
                }
                return true;
            }
            KeyCode::Char('r') => {
                self.refresh();
                return true;
            }
            _ => return false,
        };
        true
    }

    pub(super) fn rows(&mut self, width: usize, height: usize) -> Vec<String> {
        let mut rows = Vec::new();
        if width == 0 || height == 0 {
            return rows;
        }
        let was_plotting = self.page.plotting;
        self.page.plotting = false;
        let path = &self.page.path;
        if height >= 3 && !path.is_empty() {
            let label = if path.width() > width {
                format!("…/{}", path.rsplit('/').next().unwrap_or_default())
            } else {
                path.clone()
            };
            rows.push(paint(Tone::Title, clip(&label, width)));
        }
        self.height = (height - rows.len()).saturating_sub(1).max(1);
        let mut toggle = "";
        if let Content::Text {
            plot: Some(plot), ..
        } = &self.page.content
        {
            if plot.fits(width, self.height) {
                self.page.plotting = !self.page.raw;
                if self.page.plotting {
                    rows.extend(plot.rows(width, self.height));
                    toggle = if plot.multiple() && width >= 44 {
                        "↑↓ point  [] column  p data  "
                    } else {
                        "↑↓ point  p data  "
                    };
                } else {
                    toggle = "p plot  ";
                }
            }
        }
        if let Content::Text {
            chars,
            view,
            width: old,
            plot,
            ..
        } = &mut self.page.content
        {
            if !self.page.plotting && *old != width {
                let anchor = view.rows.get(self.page.position).map_or(0, |r| r.start);
                view.layout(chars, anchor.min(chars.len()), width, self.height);
                if *old != 0 {
                    self.page.position = view.row;
                }
                *old = width;
            }
            if was_plotting && !self.page.plotting {
                // Show the row under the plot cursor even if earlier lines wrapped.
                if let Some(plot) = plot {
                    let start = (0..chars.len())
                        .filter(|&i| i == 0 || chars[i - 1] == '\n')
                        .nth(plot.source_line())
                        .unwrap_or(0);
                    self.page.position = view.rows.partition_point(|r| r.start < start);
                }
            }
        }
        if !self.page.plotting {
            self.page.position = self.page.position.min(self.page.limit(self.height));
        }
        let at = self.page.position;
        let counter = match &self.page.content {
            Content::Text { .. } if self.page.plotting => String::new(),
            Content::Notice(text) => {
                rows.push(paint(Tone::Muted, clip(text, width)));
                String::new()
            }
            Content::Folder(listing) => {
                let count = listing.entries.len();
                let first = at
                    .saturating_sub(self.height / 2)
                    .min(count.saturating_sub(self.height));
                for (i, entry) in listing
                    .entries
                    .iter()
                    .enumerate()
                    .skip(first)
                    .take(self.height)
                {
                    rows.push(entry_row(entry, width, i == at));
                }
                if count == 0 {
                    rows.push(paint(Tone::Muted, clip("No files yet", width)));
                    String::new()
                } else {
                    let more = if listing.truncated { "+" } else { "" };
                    format!("{}/{count}{more}", at + 1)
                }
            }
            Content::Text {
                chars,
                view,
                truncated,
                ..
            } => {
                for range in view.rows.iter().skip(at).take(self.height) {
                    let line: String = chars[range.clone()].iter().collect();
                    rows.push(clip(&line, width));
                }
                if *truncated {
                    "First 64 KiB".into()
                } else {
                    format!(
                        "{}/{}",
                        (at + self.height).min(view.rows.len()),
                        view.rows.len()
                    )
                }
            }
        };
        if height > 1 {
            let action = if self.pending.is_some() {
                "Loading…"
            } else {
                "r refresh"
            };
            let back = if self.parents.is_empty() {
                ""
            } else {
                "⌫ back  "
            };
            let open = if self.openable().is_some() {
                "Enter open  "
            } else {
                ""
            };
            let keys = if self.page.plotting && width < 36 {
                format!("p data  {back}{action}")
            } else {
                format!("{toggle}{open}{back}{action}")
            };
            let footer = if counter.is_empty() || counter.width() + keys.width() + 2 > width {
                keys
            } else {
                format!("{counter}  {keys}")
            };
            rows.resize(height - 1, String::new());
            rows.push(paint(Tone::Muted, clip(&footer, width)));
        }
        rows
    }
}

fn entry_row(entry: &DirectoryEntry, width: usize, selected: bool) -> String {
    let marker = if selected { "›" } else { " " };
    let mut label = format!("{marker} {}", name(entry));
    let detail = match entry.kind {
        EntryKind::Directory => {
            label.push('/');
            String::new()
        }
        EntryKind::File if width >= 24 => size(entry.size_bytes),
        EntryKind::File => String::new(),
        _ => entry.kind.as_str().to_owned(),
    };
    let room = width.saturating_sub(detail.len());
    let label = clip(&label, room.saturating_sub(usize::from(!detail.is_empty())));
    let gap = " ".repeat(room.saturating_sub(label.width()));
    if selected {
        paint(
            Tone::Selected,
            clip(&format!("{label}{gap}{detail}"), width),
        )
    } else if entry.kind == EntryKind::Directory {
        paint(Tone::Accent, label)
    } else {
        format!("{label}{gap}{}", paint(Tone::Muted, clip(&detail, width)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(names: &[&str]) -> Content {
        Content::Folder(DirectoryListing {
            entries: names
                .iter()
                .map(|path| DirectoryEntry {
                    path: path.to_string(),
                    kind: EntryKind::File,
                    size_bytes: 1,
                })
                .collect(),
            ..Default::default()
        })
    }

    #[test]
    fn pressing_p_shows_the_selected_sample_even_after_a_wrapped_header() {
        let text = format!(
            "{},power\n{}",
            "wavelength".repeat(8),
            (0..32)
                .map(|n| format!("{n},{}", 32 - n))
                .collect::<Vec<_>>()
                .join("\n")
        );
        let mut page = Page::new("scan.csv".into(), true);
        page.content = Content::Text {
            chars: text.chars().collect(),
            view: View::default(),
            width: 0,
            truncated: false,
            plot: Plot::parse(&page.path, &text),
        };
        let mut browser = Browser {
            files: None,
            parents: vec![],
            page,
            pending: None,
            height: 1,
        };
        assert!(browser.rows(38, 16).last().unwrap().contains("p data"));
        assert!(browser.key(KeyCode::Down.into()));
        assert!(browser.key(KeyCode::Char('p').into()));
        assert_eq!(browser.rows(38, 16)[1], "1,31");
        assert!(browser.key(KeyCode::Char('p').into()));
        assert!(browser.rows(38, 16).join("").contains("2/32"));
        assert_eq!(browser.rows(24, 8)[1], "1,31");
        assert!(browser.rows(38, 16).join("").contains("2/32"));
    }

    #[test]
    fn refreshing_a_directory_keeps_the_selection_but_cannot_open_a_stale_row() {
        let (send, receive) = mpsc::channel();
        let mut browser = Browser {
            files: None,
            parents: Vec::new(),
            page: Page {
                content: folder(&["report.txt"]),
                ..Page::new(String::new(), false)
            },
            pending: Some(receive),
            height: 10,
        };
        assert!(browser.key(KeyCode::Enter.into()));
        assert!(browser.parents.is_empty());
        assert!(browser.openable().is_none());

        send.send(folder(&["new.txt", "report.txt"])).unwrap();
        assert!(browser.poll());
        assert_eq!(browser.page.position, 1);
        assert_eq!(browser.openable().unwrap().path, "report.txt");
    }
}
