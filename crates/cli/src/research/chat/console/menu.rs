use super::{clip, paint, Tone};

pub(super) type Entry = (&'static str, &'static str);

const HOME: &[Entry] = &[
    ("/resume", "Find and open a study"),
    ("/goal-file ", "Load a research objective from a file"),
    ("/reference ", "Link a server path, workspace URI or URL"),
    ("/briefing ", "Copy a local file or directory"),
    ("/sources-file ", "Attach Knowledge or Universe selections"),
    ("/status", "Check the latest study"),
    ("/remove ", "Remove an attached item by number"),
    ("/clear", "Remove materials added here"),
    ("/help", "Show examples"),
    ("/exit", "Return to the shell"),
];

const CHAT: &[Entry] = &[
    ("/status", "See progress and active tasks"),
    ("/study", "Open the live research overview"),
    ("/goal", "Read the full research objective"),
    ("/steps", "Review recent steps"),
    ("/decisions", "See questions awaiting your answer"),
    ("/results", "Open the results browser"),
    ("/files", "Open the workspace browser"),
    ("/budget", "Check steps and token use"),
    ("/history", "Read earlier messages"),
    ("/answer ", "Reply to a question by number"),
    ("/choose ", "Select options and add notes to a group of questions"),
    ("/to ", "Choose a recipient or send to all"),
    ("/pause", "Pause research"),
    ("/resume", "Continue paused research"),
    ("/start", "Start a research loop"),
    ("/cancel", "Stop research"),
    ("/retry", "Continue the current reply"),
    ("/retry-step", "Retry an interrupted step"),
    ("/pending", "List unconfirmed messages"),
    ("/retry-send", "Resend a saved message"),
    ("/discard-send ", "Remove a saved message by ID"),
    ("/help", "See commands and shortcuts"),
    ("/exit", "Detach from this study"),
];

#[derive(Default)]
pub(super) struct Menu {
    pub index: usize,
    pub hidden: bool,
}

impl Menu {
    pub fn options(&self, home: bool, text: &[char]) -> Vec<Entry> {
        if self.hidden
            || text.first() != Some(&'/')
            || text.len() > 16
            || text.iter().any(|c| c.is_whitespace())
        {
            return Vec::new();
        }
        let prefix: String = text.iter().collect();
        let commands = if home { HOME } else { CHAT };
        commands
            .iter()
            .copied()
            .filter(|(s, _)| s.starts_with(&prefix))
            .collect()
    }

    pub fn rows(&self, items: &[Entry], width: usize, count: usize) -> Vec<String> {
        if count == 0 || items.is_empty() {
            return vec![];
        }
        let first = (self.index + 1).saturating_sub(count);
        items
            .iter()
            .enumerate()
            .skip(first)
            .take(count)
            .map(|(i, (key, description))| {
                let active = i == self.index;
                let marker = if active { "›" } else { " " };
                let name = key.trim_end();
                let row = if width >= 32 {
                    format!(" {marker} {name:<16}{description}")
                } else {
                    format!(" {marker} {name}")
                };
                let label = clip(&row, width);
                if active {
                    let padding =
                        width.saturating_sub(unicode_width::UnicodeWidthStr::width(label.as_str()));
                    paint(Tone::Selected, format!("{label}{}", " ".repeat(padding)))
                } else {
                    label
                }
            })
            .collect()
    }
}

pub(super) fn changes_study(command: &str) -> bool {
    matches!(
        command,
        "/cancel" | "/pause" | "/resume" | "/start" | "/retry" | "/retry-step" | "/retry-send"
    )
}
