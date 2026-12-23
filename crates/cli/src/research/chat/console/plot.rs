//! Inline plots for complete, two-column tables. The x coordinate is the
//! measured value, so a nonuniform scan retains its actual sample spacing.
use super::{clip, paint, Tone};
use crossterm::event::KeyCode;
use unicode_width::UnicodeWidthStr;

pub(super) struct Plot {
    x: String,
    y: String,
    points: Vec<(f64, f64)>,
    min: f64,
    max: f64,
    cursor: usize,
    header: bool,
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

impl Plot {
    pub(super) fn parse(path: &str, text: &str) -> Option<Self> {
        let sep = match path.rsplit_once('.')?.1.to_ascii_lowercase().as_str() {
            "csv" => ',',
            "tsv" => '\t',
            _ => return None,
        };
        let mut points = Vec::new();
        let (mut x, mut y) = ("x", "y");
        let mut header = false;
        let (mut min, mut max, mut cursor) = (f64::INFINITY, f64::NEG_INFINITY, 0);
        for (i, line) in text.trim_start_matches('\u{feff}').lines().enumerate() {
            let (a, b) = line.split_once(sep)?;
            if b.contains(sep) {
                return None;
            }
            let (a, b) = (a.trim(), b.trim());
            let (u, v) = match (a.parse::<f64>(), b.parse::<f64>()) {
                (Ok(u), Ok(v)) if u.is_finite() && v.is_finite() => (u, v),
                (Err(_), Err(_)) if i == 0 && !a.is_empty() && !b.is_empty() => {
                    (x, y) = (a, b);
                    header = true;
                    continue;
                }
                _ => return None,
            };
            if points.last().is_some_and(|&(prev, _)| u <= prev) {
                return None;
            }
            if v > max {
                max = v;
                cursor = points.len();
            }
            min = min.min(v);
            points.push((u, v));
        }
        if points.len() < 2
            || min == max
            || !(max - min).is_finite()
            || !(points.last()?.0 - points[0].0).is_finite()
        {
            return None;
        }
        // Keep a nearby zero on the axis without flattening distant offsets.
        let margin = (max - min) / 10.0;
        if min > 0.0 && min <= margin {
            min = 0.0;
        } else if max < 0.0 && -max <= margin {
            max = 0.0;
        }
        Some(Self {
            header,
            x: x.into(),
            y: y.into(),
            points,
            min,
            max,
            cursor,
        })
    }

    pub(super) fn fits(&self, width: usize, height: usize) -> bool {
        let (a, b) = (
            number(self.points[0].0),
            number(self.points.last().unwrap().0),
        );
        let (lo, hi) = (number(self.min), number(self.max));
        a != b
            && lo != hi
            && height >= 10
            && width >= 30.max(lo.len().max(hi.len()) + a.len() + b.len() + 7)
    }

    pub(super) fn source_line(&self) -> usize {
        self.cursor + usize::from(self.header)
    }

    pub(super) fn navigate(&mut self, key: KeyCode) -> bool {
        let last = self.points.len() - 1;
        let page = last.div_ceil(10);
        self.cursor = match key {
            KeyCode::Home => 0,
            KeyCode::End => last,
            KeyCode::Up => self.cursor.saturating_sub(1),
            KeyCode::Down => (self.cursor + 1).min(last),
            KeyCode::PageUp => self.cursor.saturating_sub(page),
            KeyCode::PageDown => (self.cursor + page).min(last),
            _ => return false,
        };
        true
    }

    pub(super) fn rows(&self, width: usize, height: usize) -> Vec<String> {
        let left = self.points[0].0;
        let right = self.points.last().unwrap().0;
        let (low, high) = (number(self.min), number(self.max));
        let axis = low.len().max(high.len());
        let w = (width - axis - 2).min(120);
        let h = (height - 5).min(24);
        let map = |(x, y): (f64, f64)| {
            let u = (x - left) / (right - left);
            let v = (self.max - y) / (self.max - self.min);
            (
                (u * (w * 2 - 1) as f64).round() as usize,
                (v * (h * 4 - 1) as f64).round() as usize,
            )
        };
        let mut cells = vec![vec![0u8; w]; h];
        let mut prev = map(self.points[0]);
        for &point in self.points.iter().skip(1) {
            let next = map(point);
            segment(&mut cells, prev, next);
            prev = next;
        }
        let (u, v) = self.points[self.cursor];
        let (cx, cy) = map((u, v));
        let dim = |s: &str| paint(Tone::Muted, s);
        let mut rows = vec![String::new(), paint(Tone::Accent, clip(&self.y, width))];
        for (i, row) in cells.iter().enumerate() {
            let tick = if i == 0 {
                &high[..]
            } else if i + 1 == h {
                &low[..]
            } else {
                ""
            };
            let mut line = dim(&format!("{tick:>axis$} │"));
            let trace = |bits: &[u8]| {
                paint(
                    Tone::Accent,
                    bits.iter()
                        .map(|&b| char::from_u32(0x2800 + u32::from(b)).unwrap())
                        .collect::<String>(),
                )
            };
            if i == cy / 4 {
                line += &trace(&row[..cx / 2]);
                line += &paint(Tone::Star, "●");
                line += &trace(&row[cx / 2 + 1..]);
            } else {
                line += &trace(row);
            }
            rows.push(line);
        }
        let (a, b) = (number(left), number(right));
        let gap = w.saturating_sub(a.len() + b.len());
        let label = clip(&self.x, gap.saturating_sub(2));
        let pad = gap - label.width();
        rows.push(dim(&format!(
            "{}{}{}{}{}{}",
            " ".repeat(axis + 2),
            a,
            " ".repeat(pad / 2),
            label,
            " ".repeat(pad - pad / 2),
            b
        )));
        rows.push(String::new());
        let point = format!("x {}    y {}", number(u), number(v));
        let count = format!("{}/{}", self.cursor + 1, self.points.len());
        let space = width.saturating_sub(point.len() + count.len());
        let mut readout = paint(Tone::Star, clip(&point, width));
        if space > 1 {
            readout += &" ".repeat(space);
            readout += &dim(&count);
        }
        rows.push(readout);
        rows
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
