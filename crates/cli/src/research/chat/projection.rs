//! Incremental display of the research response's authored `message`.
//! The full response, Meta-Trace and native blocks stay in the existing ledger.
#[derive(Default)]
pub(super) struct Projection {
    mode: Mode,
    prefix: String,
    object: Object,
    delivered: usize,
}

#[derive(Default)]
enum Mode {
    #[default]
    Prefix,
    Text,
    Object,
}

impl Projection {
    pub fn append(&mut self, delta: &str) -> String {
        match self.mode {
            Mode::Text => return delta.into(),
            Mode::Object => self.object.append(delta),
            Mode::Prefix => {
                self.prefix.push_str(delta);
                let trimmed = self.prefix.trim_start();
                if trimmed.is_empty() {
                    return String::new();
                }
                let object = if trimmed.starts_with('{') {
                    Some(trimmed)
                } else if trimmed.starts_with('`') {
                    if !trimmed.contains('\n')
                        && ["```", "```json"]
                            .iter()
                            .any(|start| start.starts_with(&trimmed.to_ascii_lowercase()))
                    {
                        return String::new();
                    }
                    trimmed
                        .strip_prefix("```")
                        .and_then(|rest| rest.split_once('\n'))
                        .filter(|(language, _)| {
                            language.trim().is_empty()
                                || language.trim().eq_ignore_ascii_case("json")
                        })
                        .and_then(|(_, text)| {
                            let text = text.trim_start();
                            if text.is_empty() {
                                Some(text)
                            } else {
                                text.starts_with('{').then_some(text)
                            }
                        })
                } else {
                    None
                };
                if let Some(object) = object {
                    if object.is_empty() {
                        return String::new();
                    }
                    self.object.append(object);
                    self.mode = Mode::Object;
                    self.prefix.clear();
                } else {
                    self.mode = Mode::Text;
                    return std::mem::take(&mut self.prefix);
                }
            }
        }
        if !self.object.recognized {
            return String::new();
        }
        let text = self.object.message[self.delivered..].to_owned();
        self.delivered = self.object.message.len();
        text
    }
}

#[derive(Default)]
struct Object {
    depth: usize,
    key: String,
    key_expected: bool,
    string: Option<StringRole>,
    escaped: bool,
    token: String,
    decoder: Decoder,
    recognized: bool,
    message: String,
}

#[derive(Clone, Copy)]
enum StringRole {
    Key,
    Method,
    Message,
    Ignored,
}

impl Object {
    fn append(&mut self, text: &str) {
        for ch in text.chars() {
            if let Some(role) = self.string {
                if ch == '"' && !self.escaped {
                    match role {
                        StringRole::Key => {
                            self.key = std::mem::take(&mut self.token);
                            if matches!(self.key.as_str(), "Deep-Reasoning" | "Research-Relay") {
                                self.recognized = true;
                            }
                        }
                        StringRole::Method => {
                            self.recognized = matches!(
                                self.token.as_str(),
                                "Meta-Trace"
                                    | "Spirit-Response"
                                    | "Main-Response"
                                    | "Research-Decision"
                            );
                            self.token.clear();
                        }
                        _ => {}
                    }
                    self.string = None;
                } else {
                    if !matches!(role, StringRole::Ignored) {
                        if let Some(value) = self.decoder.push(ch) {
                            match role {
                                StringRole::Message => self.message.push(value),
                                _ => self.token.push(value),
                            }
                        }
                    }
                    self.escaped = ch == '\\' && !self.escaped;
                }
                continue;
            }
            match ch {
                '{' | '[' => {
                    self.depth += 1;
                    if self.depth == 1 {
                        self.key_expected = true;
                    }
                }
                '}' | ']' => self.depth = self.depth.saturating_sub(1),
                ':' if self.depth == 1 => self.key_expected = false,
                ',' if self.depth == 1 => {
                    self.key_expected = true;
                    self.key.clear();
                }
                '"' => {
                    self.string = Some(if self.depth == 1 {
                        if self.key_expected {
                            StringRole::Key
                        } else if self.key == "Method" {
                            StringRole::Method
                        } else if self.key == "message" {
                            StringRole::Message
                        } else {
                            StringRole::Ignored
                        }
                    } else {
                        StringRole::Ignored
                    });
                    self.token.clear();
                    self.decoder = Decoder::default();
                    self.escaped = false;
                }
                _ => {}
            }
        }
    }
}

#[derive(Default)]
struct Decoder {
    escape: bool,
    hex: Option<(u16, u8)>,
    high: Option<u16>,
}

impl Decoder {
    fn push(&mut self, ch: char) -> Option<char> {
        if let Some((value, digits)) = self.hex {
            let digit = ch.to_digit(16)? as u16;
            let value = value * 16 + digit;
            if digits < 3 {
                self.hex = Some((value, digits + 1));
                return None;
            }
            self.hex = None;
            if (0xD800..=0xDBFF).contains(&value) {
                self.high = Some(value);
                return None;
            }
            let value = if let Some(high) = self.high.take() {
                if !(0xDC00..=0xDFFF).contains(&value) {
                    return None;
                }
                0x10000 + ((u32::from(high) - 0xD800) << 10) + u32::from(value) - 0xDC00
            } else {
                u32::from(value)
            };
            return char::from_u32(value);
        }
        if self.escape {
            self.escape = false;
            return match ch {
                'u' => {
                    self.hex = Some((0, 0));
                    None
                }
                'n' => Some('\n'),
                'r' => Some('\r'),
                't' => Some('\t'),
                'b' => Some('\u{8}'),
                'f' => Some('\u{c}'),
                '"' | '\\' | '/' => Some(ch),
                _ => None,
            };
        }
        if ch == '\\' {
            self.escape = true;
            None
        } else {
            Some(ch)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Projection;

    #[test]
    fn new_core_record_without_method_is_retained_outside_chat_text() {
        let source = r#"{"Deep-Reasoning":"A missing condition","Research-Relay":{"state":"Continue","tx_task":"Found it","rx_task":"Check the bound"}}"#;
        let mut projection = Projection::default();
        let output: String = source
            .chars()
            .map(|ch| projection.append(&ch.to_string()))
            .collect();
        assert!(output.is_empty());
    }

    #[test]
    fn split_structured_unicode_and_nested_fields_preserve_only_authored_message() {
        let source = r#"{"Method":"Meta-Trace","Deep-Reasoning":"ignored \" message \"","nested":{"message":"not root"},"message":"研究\n\uD83D\uDE80 \\\"ok","other":true}"#;
        let mut projection = Projection::default();
        let result: String = source
            .chars()
            .map(|ch| projection.append(&ch.to_string()))
            .collect();
        assert_eq!(result, "研究\n🚀 \\\"ok");
    }

    #[test]
    fn method_after_message_and_markdown_fence_are_not_printed_as_protocol() {
        let mut projection = Projection::default();
        assert_eq!(
            projection.append("```json\n{\"message\":\"Early answer"),
            ""
        );
        assert_eq!(
            projection.append("\",\"Method\":\"Main-Response\"}"),
            "Early answer"
        );
        assert_eq!(projection.append("\n```"), "");
        let mut plain = Projection::default();
        assert_eq!(plain.append("A normal answer."), "A normal answer.");
        assert_eq!(plain.append(" More text."), " More text.");
    }
}
