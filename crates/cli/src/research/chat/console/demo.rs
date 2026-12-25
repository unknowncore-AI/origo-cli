//! A local reference experiment. No session, synthetic messages or model calls.
use super::{clip, paint, plot::Plot, Console, Result, Tone, View};
use crossterm::{
    cursor::{Hide, MoveTo, Show},
    event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
    execute, queue,
    terminal::{self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen},
};
use serde::Deserialize;
use std::{
    fs,
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
};
use unicode_width::UnicodeWidthStr;

const GOAL: &str = include_str!("../../../../../../examples/cloaking.md");
const NOTES: &str = include_str!("../../../../../../examples/cloaking-notes.md");
const SOLVER: &str = include_str!("../../../../../../examples/cloaking.py");

#[derive(Deserialize)]
struct Results {
    width_bare: f64,
    width_cloaked: f64,
    reduction_db: f64,
    stretch_linear: f64,
    stretch_power: f64,
    epsilon_linear: f64,
    epsilon_power: f64,
}

pub(crate) fn demo(save: Option<PathBuf>, goal: bool, json: bool) -> Result<()> {
    if goal {
        print!("{GOAL}");
        return Ok(());
    }
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let data = root.join("baseline");
    fs::create_dir(&data)?;
    let script = data.join("cloaking.py");
    fs::write(&script, SOLVER)?;
    let client = std::env::current_exe()?;
    let python = client
        .ancestors()
        .nth(2)
        .map(|root| root.join("venv/bin/python"))
        .filter(|file| file.is_file())
        .unwrap_or_else(|| PathBuf::from("python3"));
    let output = std::process::Command::new(python)
        .arg("-I")
        .arg(script)
        .arg(&data)
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "Cloaking calculation failed. {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )
        .into());
    }
    let values: Results = serde_json::from_slice(&output.stdout)?;
    if let Some(dir) = &save {
        fs::write(data.join("summary.json"), &output.stdout)?;
        fs::write(data.join("notes.md"), NOTES)?;
        if let Err(e) = fs::create_dir(dir) {
            if e.kind() == io::ErrorKind::AlreadyExists {
                return Err(format!(
                    "{} already exists. Choose a new directory for --save.",
                    dir.display()
                )
                .into());
            }
            return Err(e.into());
        }
        fs::write(dir.join("cloaking.md"), GOAL)?;
        let dst = dir.join("baseline");
        fs::create_dir(&dst)?;
        for entry in fs::read_dir(&data)? {
            let file = entry?;
            fs::copy(file.path(), dst.join(file.file_name()))?;
        }
    }
    if json {
        io::stdout().write_all(&output.stdout)?;
    } else if save.is_none()
        && io::stdin().is_terminal()
        && io::stdout().is_terminal()
        && std::env::var("TERM").as_deref() != Ok("dumb")
    {
        let mut study = Study::load(&data, values)?;
        let _console = Console::open()?;
        let mut out = io::stdout().lock();
        execute!(out, EnterAlternateScreen, Hide)?;
        let result = study.run(&mut out);
        execute!(out, Show, LeaveAlternateScreen)?;
        result?;
    } else {
        let cmd = crate::command_name();
        println!("Cloaking a conducting cylinder  ·  2D reference calculation");
        println!(
            "Scattering width   {:.4}λ bare   {:.4}λ cloaked   (−{:.2} dB)",
            values.width_bare, values.width_cloaked, values.reduction_db
        );
        println!(
            "Peak μθ            {:.3} linear   {:.3} power",
            values.stretch_linear, values.stretch_power
        );
        if let Some(dir) = save {
            let path = dir.to_string_lossy().replace('\'', "'\\''");
            println!(
                "Saved the objective, notes, solver and tables in {}.",
                dir.display()
            );
            println!("Start with a connected model\n{cmd} --goal-file '{path}/cloaking.md' --briefing '{path}/baseline'");
        } else {
            println!(
                "Save the research objective and numerical data with `{cmd} demo --save study`."
            );
        }
    }
    Ok(())
}

struct Study {
    values: Results,
    plots: Vec<Plot>,
    tab: usize,
    power: bool,
    goal: bool,
    scroll: usize,
}

const TABS: [&str; 4] = ["Rays", "Total field", "Scattered field", "Scattering"];

fn chart_title(tab: usize, width: usize) -> String {
    let (name, quantity) = match tab {
        0 => ("Ray paths", "y/λ"),
        1 => ("Total field", "Re(Ez/E₀)"),
        2 => ("Scattered field", "Re(Es/E₀)"),
        _ => ("Differential width", "dB re 1 λ/rad"),
    };
    let full = format!("{name}   ·   {quantity}");
    if full.width() <= width {
        full
    } else {
        quantity.to_owned()
    }
}

fn wrap(text: &str, w: usize) -> Vec<String> {
    let chars: Vec<_> = text.chars().collect();
    let mut view = View::default();
    view.layout(&chars, 0, w, 1);
    view.rows
        .iter()
        .map(|range| {
            chars[range.clone()]
                .iter()
                .collect::<String>()
                .trim()
                .into()
        })
        .collect()
}

impl Study {
    fn load(root: &Path, values: Results) -> Result<Self> {
        let mut plots = Vec::new();
        for name in [
            "rays-linear",
            "rays-power",
            "total-linear",
            "total-power",
            "scattered-linear",
            "scattered-power",
            "scattering-db",
        ] {
            let file = format!("{name}.csv");
            let text = fs::read_to_string(root.join(&file))?;
            plots.push(Plot::parse(&file, &text).ok_or_else(|| format!("Cannot plot {file}"))?);
        }
        // Start at closest approach on the same ray in both designs.
        for plot in &mut plots[..2] {
            plot.select(0., 0.75);
        }
        // Show the shell field at the same coordinate.
        for plot in &mut plots[2..6] {
            plot.select(0., 5.);
        }
        Ok(Self {
            values,
            plots,
            tab: 0,
            power: false,
            goal: false,
            scroll: 0,
        })
    }

    fn index(&self) -> usize {
        (self.tab * 2 + usize::from(self.power)).min(6)
    }

    fn run(&mut self, output: &mut impl Write) -> Result<()> {
        let mut previous = Vec::new();
        let mut size = (0, 0);
        loop {
            let (w, h) = terminal::size()?;
            let mut lines = self.frame(w as usize, h as usize);
            lines.resize(h as usize, String::new());
            for (i, row) in lines.iter().enumerate() {
                if size == (w, h) && previous.get(i) == Some(row) {
                    continue;
                }
                queue!(output, MoveTo(0, i as u16), Clear(ClearType::CurrentLine))?;
                write!(output, "{row}")?;
            }
            size = (w, h);
            previous = lines;
            output.flush()?;
            let Event::Key(key) = event::read()? else {
                continue;
            };
            if key.kind == KeyEventKind::Release {
                continue;
            }
            if key.code == KeyCode::Char('q')
                || (key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL))
            {
                break;
            }
            let page = (h as usize).saturating_sub(5).max(1);
            if self.goal {
                match key.code {
                    KeyCode::Esc | KeyCode::Char('g') => self.goal = false,
                    KeyCode::Down => self.scroll += 1,
                    KeyCode::Up => self.scroll = self.scroll.saturating_sub(1),
                    KeyCode::PageDown => self.scroll += page,
                    KeyCode::PageUp => self.scroll = self.scroll.saturating_sub(page),
                    KeyCode::End => self.scroll = usize::MAX,
                    KeyCode::Home => self.scroll = 0,
                    _ => (),
                }
                continue;
            }
            match key.code {
                KeyCode::Esc => break,
                KeyCode::Right | KeyCode::Tab => self.tab = (self.tab + 1) % 4,
                KeyCode::Left | KeyCode::BackTab => self.tab = (self.tab + 3) % 4,
                KeyCode::Char(c @ '1'..='4') => self.tab = c as usize - '1' as usize,
                KeyCode::Char('g') => self.goal = true,
                KeyCode::Char(' ') => self.power = !self.power,
                code => {
                    // Both maps use the same sampling grid. Preserve the selected coordinate.
                    let start = self.tab * 2;
                    for plot in self.plots.iter_mut().skip(start).take(2) {
                        plot.navigate(code);
                    }
                }
            }
        }
        Ok(())
    }

    fn summary(&self, w: usize, h: usize) -> Vec<(Tone, String)> {
        let mut rows = Vec::new();
        let mut push = |tone, text: &str| {
            if text.width() <= w {
                rows.push((tone, text.to_owned()));
            } else {
                rows.extend(wrap(text, w).into_iter().map(|s| (tone, s)));
            }
        };
        let v = &self.values;
        push(Tone::Title, "Research objective");
        push(
            Tone::Normal,
            "Find a new physical principle for cloaking objects larger than 5λ.",
        );
        push(Tone::Normal, "");
        push(Tone::Title, "Scattering width");
        for (label, width) in [
            ("Bare cylinder", v.width_bare),
            ("With shell", v.width_cloaked),
        ] {
            push(Tone::Normal, &format!("{label:<17}{:>8.4}λ", width));
        }
        push(
            Tone::Success,
            &format!("Reduction        {:>8.2} dB", v.reduction_db),
        );
        push(Tone::Normal, "");
        push(Tone::Title, "Material response");
        push(Tone::Muted, "          Peak μθ    Inner εz");
        for (i, (profile, peak, epsilon)) in [
            ("Linear", v.stretch_linear, v.epsilon_linear),
            ("Power", v.stretch_power, v.epsilon_power),
        ]
        .into_iter()
        .enumerate()
        {
            let active = usize::from(self.power) == i;
            push(
                if active { Tone::Accent } else { Tone::Normal },
                &format!(
                    "{} {profile:<7} {:>7.3}    {:>8.5}",
                    if active { "›" } else { " " },
                    peak,
                    epsilon
                ),
            );
        }
        if h >= 19 {
            push(Tone::Normal, "");
            push(Tone::Star, "Open question");
            push(
                Tone::Normal,
                "Can we keep scattering low without near-zero permittivity?",
            );
        }
        rows
    }

    fn frame(&mut self, width: usize, h: usize) -> Vec<String> {
        if width < 33 || h < 13 {
            return vec![clip("q quit · Enlarge terminal", width)];
        }
        let w = width - 4;
        let mut rows = Vec::new();
        let line = |tone, text: &str| format!("  {}", paint(tone, clip(text, w)));
        if self.goal {
            rows.push(line(Tone::Accent, "Research objective"));
            rows.push(String::new());
            let mut goal = Vec::new();
            for s in GOAL.lines() {
                let (tone, text) = if let Some(t) = s.strip_prefix("## ") {
                    (Tone::Title, t)
                } else {
                    (Tone::Normal, s)
                };
                goal.extend(wrap(text, w.min(84)).iter().map(|row| line(tone, row)));
            }
            let page = h - 4;
            self.scroll = self.scroll.min(goal.len().saturating_sub(page));
            rows.extend(goal.into_iter().skip(self.scroll).take(page));
            rows.resize(h - 1, String::new());
            rows.push(line(Tone::Muted, "Esc back   ↑↓ scroll   q quit"));
            return rows;
        }
        let wide = w >= 76 && h >= 20;
        let split = if wide { (w * 2 / 5).clamp(34, 43) } else { 0 };
        let cw = w - split;
        let header = if w >= 62 {
            "Cloaking a cylinder six wavelengths across"
        } else {
            "Cloaking a 6λ cylinder"
        };
        let subtitle = if w >= 70 {
            "2D reference calculation"
        } else {
            ""
        };
        rows.push(format!(
            "  {}{}{}",
            paint(Tone::Title, header),
            " ".repeat(w - header.width() - subtitle.width()),
            paint(Tone::Muted, subtitle)
        ));
        let tabs = if w >= 62 {
            TABS
        } else {
            ["Rays", "Total", "Scatter", "Width"]
        };
        let mut menu = String::new();
        for (i, t) in tabs.iter().enumerate() {
            let active = i == self.tab;
            if i > 0 {
                menu += if w >= 62 { "    " } else { " " };
            }
            menu += &paint(
                if active { Tone::Accent } else { Tone::Muted },
                if w >= 34 {
                    format!("{} {t}", i + 1)
                } else {
                    t.to_string()
                },
            );
        }
        rows.push(format!("  {menu}"));
        rows.push(line(Tone::Muted, &"─".repeat(w)));
        let available = h - 5;
        let summary = if wide {
            self.summary(split - 3, available)
        } else {
            Vec::new()
        };
        let chart = &self.plots[self.index()];
        let mut right = Vec::new();
        let profile = if self.power {
            "Power map"
        } else {
            "Linear map"
        };
        let suffix = if self.tab == 3 { "Both maps" } else { profile };
        let title = chart_title(self.tab, cw - suffix.width() - 2);
        right.push(format!(
            "{}{}{}",
            paint(Tone::Title, &title),
            " ".repeat(cw - title.width() - suffix.width()),
            paint(Tone::Accent, suffix)
        ));
        if chart.fits(cw, available - 1) {
            if available >= 16 {
                right.push(if self.tab == 1 || self.tab == 2 {
                    paint(Tone::Muted, "Blue −  Orange +  ·  x,y in λ")
                } else {
                    String::new()
                });
            }
            right.extend(chart.chart(cw, available - 2 - right.len()));
            right.resize(available - 1, String::new());
            let readout = if self.tab == 0 {
                let (offset, x, y) = chart.point();
                let y = y.unwrap();
                let text = format!("Offset {offset}λ    x {x}λ    y {y:.4}λ");
                if text.width() <= cw {
                    paint(Tone::Star, text)
                } else {
                    paint(Tone::Star, format!("Δ{offset}λ x={x}λ y={y:.4}λ"))
                }
            } else if self.tab == 3 {
                let (series, theta, val) = chart.point();
                let other = if series.starts_with("Bare") {
                    "Cloaked"
                } else {
                    "Bare"
                };
                let selected = format!("{} {:.2}   θ {}°", series, val.unwrap(), theta);
                if cw >= 44 {
                    format!(
                        "{}   {}",
                        paint(Tone::Star, selected),
                        paint(Tone::Accent, other)
                    )
                } else {
                    paint(Tone::Star, clip(&selected, cw))
                }
            } else {
                paint(Tone::Star, chart.readout(cw))
            };
            right.push(readout);
        } else {
            right.push(clip("Enlarge terminal for plot", cw));
        }
        for i in 0..available {
            let mut row = "  ".to_string();
            if wide {
                let (tone, text) = summary
                    .get(i)
                    .map(|(t, s)| (*t, s.as_str()))
                    .unwrap_or((Tone::Normal, ""));
                row += &paint(tone, text);
                row += &" ".repeat(split - 3 - text.width());
                row += &paint(Tone::Muted, " │ ");
            }
            if let Some(content) = right.get(i) {
                row += content;
            }
            rows.push(row);
        }
        rows.push(line(Tone::Muted, &"─".repeat(w)));
        rows.push(line(
            Tone::Muted,
            if w >= 73 {
                "Space change map    ↑↓ sample    [ ] column    g objective    q quit"
            } else if w >= 52 {
                "Space map   ↑↓ sample   [] column   g goal   q quit"
            } else {
                "←→ view  Space map  g  q quit"
            },
        ));
        rows
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn narrow_chart_titles_keep_the_quantity_and_reference_unit() {
        for (tab, unit) in ["y/λ", "Re(Ez/E₀)", "Re(Es/E₀)", "dB re 1 λ/rad"]
            .into_iter()
            .enumerate()
        {
            assert_eq!(chart_title(tab, 17), unit);
            assert!(chart_title(tab, 64).ends_with(unit));
        }
        assert!(chart_title(3, 64).contains("Differential width"));
    }
}
