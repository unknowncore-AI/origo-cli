//! Plot complete numeric tables in the file browser and the local optics study.
//! Navigation always indexes the input table, independently of display resolution.
use super::{clip, paint, Tone};
use crossterm::event::KeyCode;
use unicode_width::UnicodeWidthStr;

pub(super) struct Plot {
    x: String,
    labels: Vec<String>,
    coords: Vec<f64>,
    data: Vec<Vec<Option<f64>>>,
    min: f64,
    max: f64,
    cursor: usize,
    column: usize,
    header: bool,
    grid: bool,
}

fn number(value: f64) -> String {
    if value == 0.0 {
        return "0".into();
    }
    if !(0.001..100_000.0).contains(&value.abs()) {
        return format!("{value:.3e}");
    }
    format!("{value:.5}")
        .trim_end_matches('0')
        .trim_end_matches('.')
        .into()
}

fn numeric(s: &str) -> Option<f64> {
    s.parse::<f64>().ok().filter(|n| n.is_finite())
}

fn regular(axis: &[f64]) -> bool {
    let d = axis[1] - axis[0];
    d.is_finite()
        && d != 0.0
        && axis
            .windows(2)
            .all(|w| ((w[1] - w[0]) / d - 1.).abs() < 1e-6)
}

fn dim(text: impl std::fmt::Display) -> String {
    paint(Tone::Muted, text)
}

impl Plot {
    pub(super) fn parse(path: &str, text: &str) -> Option<Self> {
        let sep = match path.rsplit_once('.')?.1.to_ascii_lowercase().as_str() {
            "csv" => ',',
            "tsv" => '\t',
            _ => return None,
        };
        let mut lines = text.trim_start_matches('\u{feff}').lines().peekable();
        let first: Vec<_> = lines.peek()?.split(sep).map(str::trim).collect();
        let n = first.len().checked_sub(1)?;
        if n == 0 || first.contains(&"") {
            return None;
        }
        let grid = first[0] == "y/x";
        let header = first[0].parse::<f64>().is_err();
        if header {
            lines.next();
        }
        let (x, labels) = if header {
            (
                first[0].into(),
                first[1..].iter().map(|s| s.to_string()).collect(),
            )
        } else {
            (
                "x".into(),
                (1..=n)
                    .map(|i| if n == 1 { "y".into() } else { format!("y{i}") })
                    .collect(),
            )
        };
        let (mut coords, mut data) = (Vec::new(), Vec::new());
        let (mut min, mut max, mut cursor, mut column) = (f64::INFINITY, f64::NEG_INFINITY, 0, 0);
        for (i, line) in lines.enumerate() {
            let mut fields = line.split(sep).map(str::trim);
            let u = numeric(fields.next()?)?;
            if !grid && coords.last().is_some_and(|&prev| u <= prev) {
                return None;
            }
            coords.push(u);
            let mut row = Vec::new();
            for (j, field) in fields.enumerate() {
                if grid && field.is_empty() {
                    row.push(None);
                    continue;
                }
                let v = numeric(field)?;
                if v > max {
                    max = v;
                    cursor = i;
                    column = j;
                }
                min = min.min(v);
                row.push(Some(v));
            }
            if row.len() != n {
                return None;
            }
            data.push(row);
        }
        if coords.len() < 2
            || min >= max
            || !(max - min).is_finite()
            || !(coords.last()? - coords[0]).is_finite()
        {
            return None;
        }
        if grid {
            // A dedicated header and regular axes keep unrelated numeric tables out of the heatmap.
            if n < 2
                || !regular(&coords)
                || !regular(
                    &first[1..]
                        .iter()
                        .map(|s| numeric(s))
                        .collect::<Option<Vec<_>>>()?,
                )
            {
                return None;
            }
        } else {
            let margin = (max - min) / 10.;
            if min > 0. && min <= margin {
                min = 0.;
            } else if max < 0. && -max <= margin {
                max = 0.;
            }
        }
        Some(Self {
            x,
            labels,
            coords,
            data,
            min,
            max,
            cursor,
            column,
            header,
            grid,
        })
    }

    pub(super) fn fits(&self, width: usize, height: usize) -> bool {
        let (a, b) = (number(self.coords[0]), number(*self.coords.last().unwrap()));
        let (lo, hi) = (number(self.min), number(self.max));
        a != b
            && lo != hi
            && height >= 10
            && width >= 30.max(lo.len().max(hi.len()) + a.len() + b.len() + 7)
    }

    pub(super) fn select(&mut self, coordinate: f64, column: f64) {
        if let Some(row) = self.coords.iter().position(|&n| n == coordinate) {
            self.cursor = row;
        }
        if let Some(col) = self.labels.iter().position(|s| numeric(s) == Some(column)) {
            self.column = col;
        }
    }

    pub(super) fn point(&self) -> (&str, f64, Option<f64>) {
        (
            &self.labels[self.column],
            self.coords[self.cursor],
            self.data[self.cursor][self.column],
        )
    }

    pub(super) fn multiple(&self) -> bool {
        self.labels.len() > 1
    }

    pub(super) fn source_line(&self) -> usize {
        self.cursor + usize::from(self.header)
    }

    pub(super) fn navigate(&mut self, key: KeyCode) -> bool {
        let last = self.data.len() - 1;
        let n = self.labels.len();
        let page = last.div_ceil(10);
        match key {
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = last,
            KeyCode::Up => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Down => self.cursor = (self.cursor + 1).min(last),
            KeyCode::PageUp => self.cursor = self.cursor.saturating_sub(page),
            KeyCode::PageDown => self.cursor = (self.cursor + page).min(last),
            KeyCode::Char('[') => self.column = (self.column + n - 1) % n,
            KeyCode::Char(']') => self.column = (self.column + 1) % n,
            _ => return false,
        }
        true
    }

    pub(super) fn rows(&self, width: usize, height: usize) -> Vec<String> {
        let mut rows = vec![String::new()];
        let title = if self.grid {
            format!("Field   {} … {}", number(self.min), number(self.max))
        } else if self.labels.len() == 1 {
            self.labels[0].clone()
        } else {
            format!(
                "{}   ·   {} of {}",
                self.labels[self.column],
                self.column + 1,
                self.labels.len()
            )
        };
        rows.push(paint(Tone::Accent, clip(&title, width)));
        rows.extend(self.chart(width, height - 4));
        rows.push(String::new());
        let count = format!("{}/{}", self.cursor + 1, self.coords.len());
        let point = self.readout(width - count.len() - 1);
        rows.push(format!(
            "{}{}{}",
            paint(Tone::Star, &point),
            " ".repeat(width - count.len() - point.width()),
            dim(count)
        ));
        rows
    }

    pub(super) fn readout(&self, width: usize) -> String {
        let (label, coord, value) = self.point();
        let u = number(coord);
        let value = value.map(number).unwrap_or_else(|| "—".into());
        let text = if self.grid {
            let full = format!("x {label}   y {u}   value {value}");
            if full.width() <= width {
                full
            } else {
                format!("x {label} y {u} → {value}")
            }
        } else {
            format!("{} {u}    {} {value}", clip(&self.x, 12), clip(label, 12))
        };
        clip(&text, width)
    }

    pub(super) fn chart(&self, width: usize, height: usize) -> Vec<String> {
        if self.grid {
            return self.field(width, height);
        }
        let left = self.coords[0];
        let right = *self.coords.last().unwrap();
        let (low, high) = (number(self.min), number(self.max));
        let axis = low.len().max(high.len());
        let w = (width - axis - 2).min(160);
        let h = (height - 1).min(48);
        let map = |i: usize, j: usize| {
            let u = (self.coords[i] - left) / (right - left);
            let v = (self.max - self.data[i][j].unwrap()) / (self.max - self.min);
            (
                (u * (w * 2 - 1) as f64).round() as usize,
                (v * (h * 4 - 1) as f64).round() as usize,
            )
        };
        let mut cells = vec![vec![0u8; w]; h];
        let mut selected = cells.clone();
        for j in 0..self.labels.len() {
            let layer = if j == self.column && self.labels.len() > 1 {
                &mut selected
            } else {
                &mut cells
            };
            let mut prev = map(0, j);
            for i in 1..self.coords.len() {
                let next = map(i, j);
                segment(layer, prev, next);
                prev = next;
            }
        }
        let (cx, cy) = map(self.cursor, self.column);
        let mut rows = Vec::new();
        for (i, row) in cells.iter().enumerate() {
            let tick = if i == 0 {
                &high[..]
            } else if i + 1 == h {
                &low[..]
            } else {
                ""
            };
            let mut line = dim(format!("{tick:>axis$} │"));
            let highlighted = |j: usize| selected[i][j] != 0 || (i == cy / 4 && j == cx / 2);
            let mut start = 0;
            while start < w {
                let active = highlighted(start);
                let end = (start + 1..w)
                    .find(|&j| highlighted(j) != active)
                    .unwrap_or(w);
                let run = (start..end)
                    .map(|j| {
                        if i == cy / 4 && j == cx / 2 {
                            '●'
                        } else {
                            let bits = if active { selected[i][j] } else { row[j] };
                            char::from_u32(0x2800 + u32::from(bits)).unwrap()
                        }
                    })
                    .collect::<String>();
                line += &paint(if active { Tone::Star } else { Tone::Accent }, run);
                start = end;
            }
            rows.push(line);
        }
        let (a, b) = (number(left), number(right));
        // Center the first tick over the start of the axis, using the empty left margin.
        let shift = (a.len() / 2).min(axis + 2);
        let gap = (w + shift).saturating_sub(a.len() + b.len());
        let label = clip(&self.x, gap.saturating_sub(2));
        let pad = gap - label.width();
        rows.push(dim(format!(
            "{}{}{}{}{}{}",
            " ".repeat(axis + 2 - shift),
            a,
            " ".repeat(pad / 2),
            label,
            " ".repeat(pad - pad / 2),
            b
        )));
        rows
    }

    fn field(&self, width: usize, height: usize) -> Vec<String> {
        let colors = std::env::var_os("NO_COLOR").is_none()
            && std::env::var("TERM").as_deref() != Ok("dumb");
        let rgb = matches!(
            std::env::var("COLORTERM").as_deref(),
            Ok("truecolor" | "24bit")
        );
        let peak = self.min.abs().max(self.max.abs());
        let cols = self.labels.len();
        let rows = self.coords.len();
        // Two square samples per text cell. Preserve the matrix aspect ratio.
        let scale = (width as f64 / cols as f64).min(2. * height as f64 / rows as f64);
        let w = ((cols as f64 * scale).round() as usize).clamp(1, width);
        let h = ((rows as f64 * scale / 2.).round() as usize).clamp(1, height);
        let sample = |i: usize, j: usize| {
            self.data[(2 * i + 1) * rows / (4 * h)][(2 * j + 1) * cols / (2 * w)].map(|z| z / peak)
        };
        let mut lines = Vec::new();
        for i in 0..h {
            let mut line = " ".repeat((width - w) / 2);
            for j in 0..w {
                let a = sample(2 * i, j);
                let b = sample(2 * i + 1, j);
                if (2 * self.cursor + 1) * h / (rows * 2) == i
                    && (2 * self.column + 1) * w / (cols * 2) == j
                {
                    if colors {
                        line += "\x1b[0m";
                    }
                    line.push('+');
                    continue;
                }
                if colors {
                    match (a, b) {
                        (None, None) => line += "\x1b[0m ",
                        (None, Some(_)) => line += &format!("\x1b[{};49m▄", shade(38, b, rgb)),
                        _ => line += &format!("\x1b[{};{}m▀", shade(38, a, rgb), shade(48, b, rgb)),
                    }
                } else {
                    line += match a.or(b) {
                        None => " ",
                        Some(x) if x < -0.5 => "░",
                        Some(x) if x < 0. => "▒",
                        Some(x) if x < 0.5 => "▓",
                        Some(_) => "█",
                    };
                }
            }
            if colors {
                line += "\x1b[0m";
            }
            lines.push(line);
        }
        lines
    }
}

// Negative excursions are blue, positive excursions orange. A blank cell is masked.
fn shade(channel: u8, value: Option<f64>, rgb: bool) -> String {
    let Some(v) = value else {
        return (channel + 1).to_string();
    };
    if rgb {
        let target = if v < 0. {
            [56., 195., 255.]
        } else {
            [255., 163., 74.]
        };
        let [r, g, b] = [0, 1, 2].map(|i| {
            let base = [16., 27., 48.][i];
            (base + (target[i] - base) * v.abs()) as u8
        });
        format!("{channel};2;{r};{g};{b}")
    } else {
        let color = [45, 39, 33, 25, 24, 17, 234, 52, 88, 130, 166, 208, 215]
            [((v + 1.) * 6.).round() as usize];
        format!("{channel};5;{color}")
    }
}
// Unicode Braille numbers its dots down each column, with dots 7 and 8 last.
fn segment(grid: &mut [Vec<u8>], (x, y): (usize, usize), (u, v): (usize, usize)) {
    const DOT: [[u8; 2]; 4] = [[1, 8], [2, 16], [4, 32], [64, 128]];
    let n = x.abs_diff(u).max(y.abs_diff(v)).max(1);
    for i in 0..=n {
        let a = (x * (n - i) + u * i + n / 2) / n;
        let b = (y * (n - i) + v * i + n / 2) / n;
        grid[b / 4][a / 2] |= DOT[b % 4][a % 2];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn narrow_plot_uses_the_left_margin_and_keeps_the_selected_value() {
        let plot = Plot::parse("angle.csv", "Angle (deg),I\n-180,-11.68967\n180,16.2").unwrap();
        assert!(plot.chart(30, 10).last().unwrap().contains("Angle (deg)"));
        let mut grid = Plot::parse("grid.csv", "y/x,-5.875,0\n-4.125,-0.224,0\n0,0,1").unwrap();
        grid.select(-4.125, -5.875);
        assert_eq!(grid.readout(30), "x -5.875 y -4.125 → -0.224");
    }

    #[test]
    fn selected_series_and_grid_cells_refer_to_the_source() {
        let mut p =
            Plot::parse("angular.csv", "θ,Bare,Shell\n-4,2,0.19\n-1,1,0.3\n2,3,0.1").unwrap();
        p.navigate(KeyCode::Char(']'));
        p.navigate(KeyCode::Up);
        assert_eq!(p.point(), ("Shell", -1., Some(0.3)));
        assert_eq!(p.source_line(), 2);
        let mut g = Plot::parse("field.csv", "y/x,-1,0,1\n1,-1,0,1\n0,2,,0\n-1,-3,0,2").unwrap();
        g.select(0., 0.);
        assert_eq!(g.point(), ("0", 0., None));
        g.navigate(KeyCode::Char('['));
        assert_eq!(g.point(), ("-1", 0., Some(2.)));
        assert_eq!(g.source_line(), 2);
        assert_eq!(g.rows(40, 15).join("").matches('+').count(), 1);
        assert!(Plot::parse("field.csv", "y/x,1,2,4\n2,3,4,5\n1,2,,1").is_none());
    }

    #[test]
    fn plot_unambiguous_tables_only() {
        for text in [
            "0,1\n1,NaN",
            "0,2\n0,3",
            "0,1\n1,2,3",
            "0,1\n2,",
            "0,1\n1,1",
            "0,1\n1,2\n0,3",
            "0,-1e308\n1,1e308",
        ] {
            assert!(Plot::parse("scan.csv", text).is_none());
        }
        assert!(Plot::parse("notes.txt", "0,1\n1,2").is_none());
        assert!(Plot::parse("data.CSV", "0,1\n2,3").is_some());
    }

    #[test]
    fn cursor_reads_samples_and_stays_inside_the_plot() {
        let mut p = Plot::parse("scan.tsv", "θ\tI\r\n-2\t3\r\n0\t5\r\n7\t1\r\n").unwrap();
        assert_eq!(p.cursor, 1);
        assert_eq!(p.source_line(), 2);
        for key in [
            KeyCode::Home,
            KeyCode::Up,
            KeyCode::End,
            KeyCode::Down,
            KeyCode::PageUp,
        ] {
            assert!(p.navigate(key));
            for (w, h) in [(30, 10), (40, 19), (99, 35)] {
                let lines = p.rows(w, h);
                assert!(lines.len() <= h);
                assert_eq!(lines.join("").matches('●').count(), 1);
            }
        }
        assert_eq!(p.cursor, 1);
        assert!(!p.navigate(KeyCode::Backspace));
    }
}
