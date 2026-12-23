use super::super::{display, field, ResearchApi, Result};
use super::{clip, paint, Console, Input, Tone};
use crossterm::{execute, terminal::EnterAlternateScreen};
use std::{env, io, sync::mpsc, thread};
use unicode_width::UnicodeWidthStr;

pub(in crate::research) struct Home(Console);

type RecentStudies = std::result::Result<Vec<Recent>, String>;

struct Recent {
    id: String,
    title: String,
    state: String,
}

fn summary(status: &str) -> &str {
    match status.split(" · ").next().unwrap_or_default() {
        "Research complete" => "Complete",
        "Research in progress" => "Running",
        "Research is paused" => "Paused",
        "Research stopped" => "Stopped",
        "Waiting for your answer" => "Your turn",
        "Ready for your next message" => "Ready",
        status => status,
    }
}

pub(super) struct Attachment {
    number: Option<usize>,
    kind: &'static str,
    path: String,
}

pub(super) struct Welcome {
    host: String,
    directory: String,
    pub materials: Vec<Attachment>,
    pub note: String,
    recent: mpsc::Receiver<RecentStudies>,
    studies: RecentStudies,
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
            let rows = client
                .request(&["sessions"], &query, None)
                .map_err(|error| error.to_string())
                .and_then(|page| {
                    let items = page
                        .as_array()
                        .or_else(|| page["items"].as_array())
                        .ok_or("Invalid session list")?;
                    Ok(items
                        .iter()
                        .take(3)
                        .map(|s| Recent {
                            id: field(s, "id").into(),
                            title: display::subject(s),
                            state: summary(&display::progress(s)).to_owned(),
                        })
                        .collect())
                });
            let _ = send.send(rows);
        });
        console.home = Some(Welcome {
            host,
            directory: directory.display().to_string(),
            materials: Vec::new(),
            note: String::new(),
            recent,
            studies: Ok(Vec::new()),
        });
        execute!(io::stdout(), EnterAlternateScreen)?;
        Ok(Self(console))
    }

    pub fn note(&mut self, text: &str) {
        self.0.home.as_mut().unwrap().note = display::plain(text);
        self.0.dirty = true;
    }

    pub fn materials(
        &mut self,
        rows: impl Iterator<Item = (Option<usize>, (&'static str, String))>,
    ) {
        self.0.home.as_mut().unwrap().materials = rows
            .map(|(number, (kind, path))| Attachment { number, kind, path })
            .collect();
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

fn location(text: &str, width: usize) -> String {
    if text.width() > width {
        if let Some((prefix, last)) = text.trim_end_matches('/').rsplit_once('/') {
            if !last.is_empty() && width > 2 {
                let tail = clip(last, width - 2);
                return format!("{}/{}", clip(prefix, width - tail.width() - 1), tail);
            }
        }
    }
    clip(text, width)
}

impl Welcome {
    pub fn header(&self, width: usize, height: usize, input: &[char], menu: bool) -> Vec<String> {
        let mut rows = Vec::new();
        if height == 0 || width < 12 {
            return rows;
        }
        let name = paint(Tone::Title, crate::PRODUCT);
        let preview = paint(Tone::Muted, "Preview");
        let mark = |s: &str| paint(Tone::Accent, s);
        let faint = |s: &str| paint(Tone::Muted, s);
        let banner = if self.materials.is_empty() {
            height
        } else {
            height.saturating_sub(2)
        };
        if banner >= 3 && width >= 44 {
            let emblem = " ▄▀▀▀▄ ";
            let title = format!("  {}    {name}  {preview}", mark(emblem));
            let site = env!("CARGO_PKG_HOMEPAGE");
            let used = 2 + emblem.width() + 4 + crate::PRODUCT.width() + 2 + "Preview".width();
            rows.extend([
                if width >= used + 5 + site.width() {
                    format!("{title}     {}", faint(site))
                } else {
                    title
                },
                format!(
                    "  {} {} {}    {}  {}",
                    mark("▐ "),
                    paint(Tone::Star, "✦"),
                    mark(" ▌"),
                    faint("Dir "),
                    location(&self.directory, width - 19)
                ),
                format!(
                    "  {}    {}  {}",
                    mark(" ▀▄▄▀╲ "),
                    faint("Host"),
                    clip(&self.host, width - 19)
                ),
            ]);
        } else {
            let star = paint(Tone::Star, "✦");
            rows.push(if width >= crate::PRODUCT.width() + 14 {
                format!("  {star}  {name}  {preview}")
            } else if width >= crate::PRODUCT.width() + 3 {
                format!("{star}  {name}")
            } else if width >= crate::PRODUCT.width() {
                name
            } else {
                format!("{star}  {}", paint(Tone::Title, "Qiushi"))
            });
            if banner >= 2 {
                rows.push(format!("  {}", location(&self.directory, width - 2)));
            }
            if banner >= 3 {
                rows.push(format!("  {}", faint(&clip(&self.host, width - 2))));
            }
        }
        let room = height - rows.len();
        if room < 2 || width < 24 {
            return rows;
        }
        if !self.materials.is_empty() {
            rows.extend(self.attachments(input, width, room, menu));
        } else if input.is_empty() && !menu && self.note.is_empty() {
            rows.push(String::new());
            let studies = match &self.studies {
                Ok(studies) => studies,
                Err(reason) => {
                    let message = format!("Recent studies: {reason}");
                    rows.push(format!("  {}", clip(&message, width - 2)));
                    if room >= 3 {
                        rows.push(format!("  {}", faint("Ctrl+R to retry")));
                    }
                    return rows;
                }
            };
            if studies.is_empty() {
                for (key, hint) in [
                    ("/goal-file", "Edit a research brief"),
                    ("/reference", "Link shared data in place"),
                    ("/briefing", "Copy local files into the study"),
                ]
                .into_iter()
                .take(room - 1)
                {
                    rows.push(if width < 35 {
                        format!("  {}", mark(key))
                    } else {
                        format!(
                            "  {}{}",
                            mark(&format!("{key:<15}")),
                            clip(hint, width - 17)
                        )
                    });
                }
            } else if room >= 3 {
                rows.push(format!("  {}", paint(Tone::Title, "Recent studies")));
                let id_col = studies
                    .iter()
                    .map(|s| s.id.width())
                    .max()
                    .unwrap_or(0)
                    .min(14);
                let col = studies
                    .iter()
                    .map(|s| s.state.width())
                    .max()
                    .unwrap_or(0)
                    .min(width / 3);
                for study in studies.iter().take(room - 2) {
                    let mut left = width - col - 4;
                    let mut title = study.title.as_str();
                    let mut id = String::new();
                    if title.is_empty() {
                        title = &study.id;
                    } else if width >= 74 {
                        let name = clip(&study.id, id_col);
                        id = format!(
                            "{}{}  ",
                            faint(&name),
                            " ".repeat(id_col.saturating_sub(name.width()))
                        );
                        left -= id_col + 2;
                    }
                    let status = clip(&study.state, col);
                    let pad = col.saturating_sub(status.width());
                    rows.push(format!(
                        "  {id}{}{}  {}",
                        mark(&status),
                        " ".repeat(pad),
                        clip(title, left)
                    ));
                }
            }
        }
        rows
    }

    fn attachments(&self, input: &[char], width: usize, room: usize, menu: bool) -> Vec<String> {
        let mut rows = vec![String::new()];
        let total = self.materials.len();
        if room >= 4 {
            let count = (room - 2).min(total);
            let hint = if count < total {
                format!("  {count} of {total}")
            } else if !menu && self.materials.last().is_some_and(|m| m.number.is_some()) {
                "  /remove N".into()
            } else {
                String::new()
            };
            rows.push(format!(
                "  {}{}",
                paint(Tone::Title, "Materials"),
                paint(Tone::Muted, clip(&hint, width - 11))
            ));
        }
        let count = room - rows.len();
        let mut start = total.saturating_sub(count);
        if let ['/', 'r', 'e', 'm', 'o', 'v', 'e', ' ', number @ ..] = input {
            if let Ok(n) = number.iter().collect::<String>().trim().parse::<usize>() {
                if let Some(i) = self.materials.iter().position(|m| m.number == Some(n)) {
                    start = start.min(i);
                }
            }
        }
        let visible = &self.materials[start..(start + count).min(total)];
        for item in visible {
            let tag = item.number.map_or_else(|| "·".into(), |n| n.to_string());
            let label = format!("{tag:>2}  {:<7}", item.kind);
            let col = label.len().min(width / 2);
            rows.push(format!(
                " {}  {}",
                paint(Tone::Accent, clip(&label, col)),
                location(&item.path, width - col - 3)
            ));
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
