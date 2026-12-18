use super::super::{display, field, ResearchApi, Result};
use super::{clip, paint, Console, Input, Tone};
use crossterm::{execute, terminal::EnterAlternateScreen};
use std::{env, io, sync::mpsc, thread};

pub(in crate::research) struct Home(Console);

pub(super) struct Welcome {
    host: String,
    directory: String,
    pub materials: usize,
    pub note: String,
    recent: mpsc::Receiver<Vec<(String, String)>>,
    studies: Vec<(String, String)>,
}

impl Home {
    pub fn open(api: &ResearchApi) -> Result<Self> {
        let mut console = Console::open()?;
        let directory = env::current_dir()?;
        let directory = env::var_os("HOME")
            .and_then(|home| {
                directory
                    .strip_prefix(home)
                    .ok()
                    .map(|tail| std::path::Path::new("~").join(tail))
            })
            .unwrap_or(directory);
        let mut host = api.base.origin().ascii_serialization();
        if let Some(project) = &api.shared {
            host.push_str(&format!("  ·  {}/{}", project.owner, project.project));
        }
        let (send, recent) = mpsc::channel();
        let client = api.clone();
        thread::spawn(move || {
            let query = [
                ("life", "active".into()),
                ("archive", "active".into()),
                ("page", "1".into()),
                ("limit", "3".into()),
            ];
            if let Ok(page) = client.request(&["sessions"], &query, None) {
                let items = page.as_array().or_else(|| page["items"].as_array());
                let rows = items
                    .into_iter()
                    .flatten()
                    .take(3)
                    .map(|s| {
                        let mut title = display::subject(s);
                        if title.is_empty() {
                            title = field(s, "id").to_owned();
                        }
                        (
                            title,
                            display::progress(s)
                                .split(" · ")
                                .next()
                                .unwrap_or_default()
                                .to_string(),
                        )
                    })
                    .collect();
                let _ = send.send(rows);
            }
        });
        console.home = Some(Welcome {
            host,
            directory: directory.display().to_string(),
            materials: 0,
            note: String::new(),
            recent,
            studies: Vec::new(),
        });
        execute!(io::stdout(), EnterAlternateScreen)?;
        Ok(Self(console))
    }

    pub fn note(&mut self, text: &str) {
        self.0.home.as_mut().unwrap().note = display::plain(text);
        self.0.dirty = true;
    }

    pub fn materials(&mut self, count: usize) {
        self.0.home.as_mut().unwrap().materials = count;
        self.0.dirty = true;
    }

    pub fn draft(&mut self, text: Vec<char>, cursor: usize) {
        self.0.text = text;
        self.0.cursor = cursor;
        self.0.menu.hidden = true;
        self.0.dirty = true;
    }

    pub fn take_draft(&mut self) -> (Vec<char>, usize) {
        (std::mem::take(&mut self.0.text), self.0.cursor)
    }

    pub fn read(&mut self) -> Result<Option<String>> {
        loop {
            let home = self.0.home.as_mut().unwrap();
            if let Ok(rows) = home.recent.try_recv() {
                home.studies = rows;
                self.0.dirty = true;
            }
            match self.0.read(" › ")? {
                Input::Waiting => (),
                Input::Exit => return Ok(None),
                Input::Line(line) => return Ok(Some(line)),
            }
        }
    }
}

impl Welcome {
    pub fn header(&self, width: usize, height: usize) -> Vec<String> {
        let mut rows = Vec::new();
        if height == 0 || width < 15 {
            return rows;
        }
        let name = paint(Tone::Title, "Origo CLI");
        let preview = paint(Tone::Muted, "Preview");
        if height < 4 || width < 36 {
            rows.push(if width >= 23 {
                format!("  {name}  {preview}")
            } else {
                name
            });
            return rows;
        }
        let host = clip(&self.host, width - 19);
        let dir = clip(&self.directory, width - 19);
        let mark = |s: &str| paint(Tone::Accent, s);
        let faint = |s: &str| paint(Tone::Muted, s);
        rows.extend([
            format!("  {}    {name}  {preview}", mark(" ▄▀▀▀▄ ")),
            format!(
                "  {} {} {}    {}  {dir}",
                mark("▐ "),
                paint(Tone::Star, "✦"),
                mark(" ▌"),
                faint("Dir ")
            ),
            format!("  {}    {}  {host}", mark(" ▀▄▄▄▀ "), faint("Host")),
        ]);
        if height >= 7 && width >= 44 {
            rows.push(String::new());
            if self.studies.is_empty() {
                for (key, hint) in [
                    ("/goal-file", "Open a research brief"),
                    ("/reference", "Link data or a shared resource"),
                    ("/resume", "Return to a study"),
                ] {
                    if rows.len() == height {
                        break;
                    }
                    rows.push(format!(
                        "  {}{}",
                        mark(&format!("{key:<15}")),
                        clip(hint, width - 17)
                    ));
                }
            } else {
                rows.push(format!(
                    "  {}   {}",
                    paint(Tone::Title, "Recent studies"),
                    faint("/resume to open")
                ));
                let w = (width / 3).min(
                    self.studies
                        .iter()
                        .map(|(_, label)| unicode_width::UnicodeWidthStr::width(label.as_str()))
                        .max()
                        .unwrap_or(0),
                );
                for (title, state) in &self.studies {
                    if rows.len() == height {
                        break;
                    }
                    let status = clip(state, w);
                    let pad =
                        w.saturating_sub(unicode_width::UnicodeWidthStr::width(status.as_str()));
                    rows.push(format!(
                        "  {}{}  {}",
                        mark(&status),
                        " ".repeat(pad),
                        clip(title, width - w - 4)
                    ));
                }
            }
        }
        rows
    }

    pub fn notes(&self, width: usize, height: usize) -> Vec<String> {
        self.note
            .lines()
            .take(height)
            .map(|s| format!("  {}", clip(s, width.saturating_sub(2))))
            .collect()
    }
}
