//! Incremental SSE framing, independent of network chunk and UTF-8 boundaries.
use super::failure::interrupted;
use crate::Result;

const MAX_EVENT_BYTES: usize = 16 * 1024 * 1024;

pub(super) struct Event {
    pub kind: String,
    pub data: String,
}

#[derive(Default)]
pub(super) struct Decoder {
    line: Vec<u8>,
    kind: String,
    data: String,
    skip_lf: bool,
    first_line: bool,
    started: bool,
}

impl Decoder {
    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<Event>> {
        let mut events = Vec::new();
        for byte in bytes {
            if self.skip_lf && *byte == b'\n' {
                self.skip_lf = false;
                continue;
            }
            self.skip_lf = *byte == b'\r';
            if matches!(byte, b'\r' | b'\n') {
                self.end_line(&mut events)?;
            } else {
                self.line.push(*byte);
                if self.line.len() + self.data.len() > MAX_EVENT_BYTES {
                    return Err(interrupted(
                        "model SSE event exceeds the 16 MiB frame limit",
                    ));
                }
            }
        }
        Ok(events)
    }

    fn end_line(&mut self, events: &mut Vec<Event>) -> Result<()> {
        let bytes = std::mem::take(&mut self.line);
        let mut line = std::str::from_utf8(&bytes)
            .map_err(|_| interrupted("model SSE stream contains invalid UTF-8"))?;
        if !self.started {
            self.started = true;
            self.first_line = true;
        }
        if self.first_line {
            line = line.trim_start_matches('\u{feff}');
            self.first_line = false;
        }
        if line.is_empty() {
            if !self.data.is_empty() {
                self.data.pop(); // final SSE newline, not model content
                events.push(Event {
                    kind: std::mem::take(&mut self.kind),
                    data: std::mem::take(&mut self.data),
                });
            } else {
                self.kind.clear();
            }
        } else if !line.starts_with(':') {
            let (field, value) = line.split_once(':').unwrap_or((line, ""));
            let value = value.strip_prefix(' ').unwrap_or(value);
            match field {
                "event" => self.kind = value.into(),
                "data" => {
                    self.data.push_str(value);
                    self.data.push('\n');
                }
                _ => {} // id and retry are reconnection hints, never model data
            }
        }
        Ok(())
    }

    pub fn has_partial_event(&self) -> bool {
        !self.line.is_empty() || !self.data.is_empty()
    }
}
