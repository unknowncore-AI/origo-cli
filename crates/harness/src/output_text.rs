//! Text projections of retained execution bytes. Decoding never rewrites assets
//! or changes byte cursors, and a remote process never inherits this host's CP.
use aros_execution::{BackendConfig, LocalExecutor};
use aros_protocol::{ExecutionReceipt, ExecutionRequest, OutputChunk, OutputStream};
use encoding_rs::Encoding;

pub(crate) struct OutputText {
    pub text: String,
    pub consumed: usize,
    pub lossy: bool,
    pub encoding: String,
}

#[derive(Clone, Copy)]
enum Codec {
    Named(&'static Encoding),
    Ascii,
    Latin1,
    #[cfg(windows)]
    CodePage(u32),
}

impl Codec {
    fn name(self) -> String {
        match self {
            Self::Named(encoding) => encoding.name().into(),
            Self::Ascii => "ASCII".into(),
            Self::Latin1 => "ISO-8859-1".into(),
            #[cfg(windows)]
            Self::CodePage(page) => format!("CP{page}"),
        }
    }

    fn strict(self, bytes: &[u8]) -> Option<String> {
        match self {
            Self::Named(encoding) => encoding
                .decode_without_bom_handling_and_without_replacement(bytes)
                .map(|text| text.into_owned()),
            Self::Ascii => bytes
                .is_ascii()
                .then(|| String::from_utf8(bytes.to_vec()).expect("ASCII")),
            Self::Latin1 => Some(bytes.iter().map(|byte| char::from(*byte)).collect()),
            #[cfg(windows)]
            Self::CodePage(page) => windows_text(page, bytes),
        }
    }
}

pub(crate) fn output_text(
    executor: &LocalExecutor,
    receipt: &ExecutionReceipt,
    stream: OutputStream,
    chunk: &OutputChunk,
) -> OutputText {
    let closed_end = receipt.status.is_terminal() && chunk.next_offset == chunk.total_bytes;
    // A persisted JobResult remains readable after the execution ledger moves
    // or is removed. Metadata improves decoding; it never owns result delivery.
    let Ok(request) = executor.execution_request(&receipt.execution_id) else {
        return readable_utf8(&chunk.data, closed_end);
    };
    let local = matches!(
        executor.execution_backend(&receipt.execution_id),
        Ok(BackendConfig::Local { .. })
    );
    let declared = python_encoding(&request, local);
    let mut codec = declared.unwrap_or(Codec::Named(encoding_rs::UTF_8));
    if declared.is_none() && local {
        if let Some(native) = native_encoding(&request) {
            // Select from the start of the retained stream, not an arbitrary
            // page that might contain only ASCII or start inside a character.
            let sample = if chunk.offset == 0 {
                None
            } else {
                executor
                    .read_output(&receipt.execution_id, stream, 0, 8192)
                    .ok()
            };
            let sample_closed = sample.as_ref().map_or(closed_end, |sample| {
                receipt.status.is_terminal() && sample.next_offset == sample.total_bytes
            });
            let sample = sample
                .as_ref()
                .map_or(chunk.data.as_slice(), |sample| sample.data.as_slice());
            let utf8 = readable_utf8(sample, sample_closed);
            if (utf8.lossy && strict_prefix(native, sample, sample_closed).is_some())
                || (utf8.text.is_ascii() && textual(&utf8.text)
                    && readable_utf8(&chunk.data, closed_end).lossy
                    && strict_prefix(native, &chunk.data, closed_end).is_some())
            {
                codec = native;
            }
        }
    }
    decode_prefix(codec, &chunk.data, closed_end)
}

fn python_encoding(request: &ExecutionRequest, local: bool) -> Option<Codec> {
    let program = request
        .command
        .first()?
        .rsplit(['/', '\\'])
        .next()?
        .to_ascii_lowercase();
    let program = program.strip_suffix(".exe").unwrap_or(&program);
    let python = matches!(program, "py" | "py3" | "pypy" | "pypy3")
        || program
            .strip_prefix("python")
            .is_some_and(|version| version.chars().all(|c| c.is_ascii_digit() || c == '.'));
    if !python {
        return None;
    }
    for option in request.command.iter().skip(1) {
        if matches!(option.as_str(), "-c" | "-m" | "--") || !option.starts_with('-') {
            break;
        }
        if option == "-E" || option == "-I" {
            return None;
        }
    }
    if let Some(value) = environment(request, "PYTHONIOENCODING") {
        let label = value
            .split(':')
            .next()
            .unwrap_or("")
            .trim()
            .replace('_', "-")
            .to_ascii_lowercase();
        let label = match label.as_str() {
            "cp936" => "gbk",
            "cp65001" | "utf8" | "utf-8-sig" => "utf-8",
            other => other,
        };
        if !label.is_empty() {
            return Some(match label {
                "ascii" | "us-ascii" => Codec::Ascii,
                "latin1" | "latin-1" | "iso8859-1" | "iso-8859-1" => Codec::Latin1,
                _ => Codec::Named(
                    Encoding::for_label(label.as_bytes()).unwrap_or(encoding_rs::UTF_8),
                ),
            });
        }
    }
    if environment(request, "PYTHONUTF8") == Some("0") {
        return None;
    }
    // The Windows local executor provides UTF-8 Python stdio by default.
    // An explicitly selected interpreter and its env remain authoritative.
    (cfg!(windows) && local).then_some(Codec::Named(encoding_rs::UTF_8))
}

fn environment<'a>(request: &'a ExecutionRequest, name: &str) -> Option<&'a str> {
    request
        .env
        .iter()
        .find(|(key, _)| {
            if cfg!(windows) {
                key.eq_ignore_ascii_case(name)
            } else {
                key.as_str() == name
            }
        })
        .map(|(_, value)| value.as_str())
}

#[cfg(windows)]
fn native_encoding(request: &ExecutionRequest) -> Option<Codec> {
    use windows_sys::Win32::Globalization::{GetACP, GetOEMCP};
    let program = request.command.first()?.rsplit(['/', '\\']).next()?;
    let page = unsafe {
        if program.eq_ignore_ascii_case("cmd") || program.eq_ignore_ascii_case("cmd.exe") {
            GetOEMCP()
        } else {
            GetACP()
        }
    };
    (page != 0 && page != 65001).then_some(Codec::CodePage(page))
}

#[cfg(not(windows))]
fn native_encoding(_: &ExecutionRequest) -> Option<Codec> {
    None
}

#[cfg(windows)]
fn windows_text(page: u32, bytes: &[u8]) -> Option<String> {
    use windows_sys::Win32::Globalization::{MultiByteToWideChar, MB_ERR_INVALID_CHARS};
    if bytes.is_empty() {
        return Some(String::new());
    }
    let length = i32::try_from(bytes.len()).ok()?;
    let size = unsafe {
        MultiByteToWideChar(
            page,
            MB_ERR_INVALID_CHARS,
            bytes.as_ptr(),
            length,
            std::ptr::null_mut(),
            0,
        )
    };
    if size == 0 {
        return None;
    }
    let mut wide = vec![0; size as usize];
    let written = unsafe {
        MultiByteToWideChar(
            page,
            MB_ERR_INVALID_CHARS,
            bytes.as_ptr(),
            length,
            wide.as_mut_ptr(),
            size,
        )
    };
    if written != size {
        return None;
    }
    String::from_utf16(&wide).ok()
}

fn textual(text: &str) -> bool {
    text.chars()
        .all(|c| !c.is_control() || matches!(c, '\t' | '\r' | '\n' | '\x08' | '\x0c' | '\x1b'))
}

fn strict_prefix(codec: Codec, bytes: &[u8], closed_end: bool) -> Option<OutputText> {
    let max_tail = if closed_end { 0 } else { 3.min(bytes.len()) };
    for tail in 0..=max_tail {
        let end = bytes.len() - tail;
        if let Some(text) = codec.strict(&bytes[..end]).filter(|text| textual(text)) {
            if tail > 0 {
                // Do not hold invalid bytes just because a shorter prefix is
                // decodable. A non-final decoder must actually need more input.
                match codec {
                    Codec::Named(encoding) => {
                        let mut decoder = encoding.new_decoder_without_bom_handling();
                        let mut buffer = String::with_capacity(bytes.len() * 3 + 4);
                        let (result, _) =
                            decoder.decode_to_string_without_replacement(bytes, &mut buffer, false);
                        if !matches!(result, encoding_rs::DecoderResult::InputEmpty) {
                            return None;
                        }
                    }
                    Codec::Ascii | Codec::Latin1 => return None,
                    #[cfg(windows)]
                    Codec::CodePage(page) => {
                        use windows_sys::Win32::Globalization::IsDBCSLeadByteEx;
                        if tail != 1 || unsafe { IsDBCSLeadByteEx(page, bytes[end]) } == 0 {
                            return None;
                        }
                    }
                }
            }
            return Some(OutputText {
                text,
                consumed: end,
                lossy: false,
                encoding: codec.name(),
            });
        }
    }
    None
}

fn decode_prefix(codec: Codec, bytes: &[u8], closed_end: bool) -> OutputText {
    if matches!(codec, Codec::Named(encoding) if encoding == encoding_rs::UTF_8) {
        return readable_utf8(bytes, closed_end);
    }
    strict_prefix(codec, bytes, closed_end).unwrap_or_else(|| {
        let mut projection = readable_utf8(bytes, closed_end);
        projection.lossy = true;
        projection
    })
}

fn readable_utf8(bytes: &[u8], closed_end: bool) -> OutputText {
    let mut result = OutputText {
        text: String::new(),
        consumed: 0,
        lossy: false,
        encoding: "UTF-8".into(),
    };
    while result.consumed < bytes.len() {
        match std::str::from_utf8(&bytes[result.consumed..]) {
            Ok(valid) => {
                result.text.push_str(valid);
                result.consumed = bytes.len();
            }
            Err(error) => {
                let end = result.consumed + error.valid_up_to();
                result.text.push_str(
                    std::str::from_utf8(&bytes[result.consumed..end]).expect("validated prefix"),
                );
                result.consumed = end;
                if let Some(length) = error.error_len() {
                    result.text.push('\u{fffd}');
                    result.lossy = true;
                    result.consumed += length;
                } else if closed_end {
                    result.text.push('\u{fffd}');
                    result.lossy = true;
                    result.consumed = bytes.len();
                } else {
                    break;
                }
            }
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn declared_gbk_preserves_multibyte_pages_and_rejects_binary() {
        let (bytes, _, failed) = encoding_rs::GBK.encode("研究输出\n");
        assert!(!failed);
        let mut cursor = 0;
        let mut text = String::new();
        while cursor < bytes.len() {
            let end = (cursor + 3).min(bytes.len());
            let page = decode_prefix(
                Codec::Named(encoding_rs::GBK),
                &bytes[cursor..end],
                end == bytes.len(),
            );
            assert!(page.consumed > 0);
            assert!(!page.lossy);
            assert_eq!(page.encoding, "GBK");
            text.push_str(&page.text);
            cursor += page.consumed;
        }
        assert_eq!(text, "研究输出\n");
        let binary = [0, 0x91, 0x81, 1, 0xff];
        let page = decode_prefix(Codec::Named(encoding_rs::GBK), &binary, true);
        assert!(page.lossy);
        assert_eq!(page.consumed, binary.len());
        assert_eq!(binary, [0, 0x91, 0x81, 1, 0xff]);
    }

    #[test]
    fn python_encoding_does_not_reinterpret_other_programs_or_incomplete_utf8() {
        let mut request = ExecutionRequest {
            command: vec![r"C:\Python\python.exe".into(), "-c".into()],
            ..Default::default()
        };
        request
            .env
            .insert("PYTHONIOENCODING".into(), "cp936:strict".into());
        assert_eq!(python_encoding(&request, true).unwrap().name(), "GBK");
        assert_eq!(python_encoding(&request, false).unwrap().name(), "GBK");
        request.command.insert(1, "-E".into());
        assert!(python_encoding(&request, true).is_none());
        request.command.remove(1);
        request.command[0] = "native-data-writer.exe".into();
        assert!(python_encoding(&request, true).is_none());
        request.command[0] = "python".into();
        request.env.clear();
        assert!(python_encoding(&request, false).is_none());
        let page = decode_prefix(Codec::Named(encoding_rs::UTF_8), &[b'x', 0xf0, 0x9f], false);
        assert_eq!(page.text, "x");
        assert_eq!(page.consumed, 1);
        assert!(!page.lossy);
        let page = decode_prefix(Codec::Named(encoding_rs::UTF_8), &[b'x', 0xf0, 0x9f], true);
        assert_eq!(page.text, "x\u{fffd}");
        assert_eq!(page.consumed, 3);
        assert!(page.lossy);
    }

    #[cfg(windows)]
    #[test]
    fn native_codepages_decode_strictly_and_keep_dbcs_page_boundaries() {
        for (page, bytes, expected) in [
            (936, vec![0xd1, 0xd0, 0xbe, 0xbf], "研究"),
            (1252, vec![0x63, 0x61, 0x66, 0xe9], "café"),
            (437, vec![0x82], "é"),
        ] {
            let text = decode_prefix(Codec::CodePage(page), &bytes, true);
            assert_eq!(text.text, expected, "CP{page}");
            assert!(!text.lossy);
            assert_eq!(text.consumed, bytes.len());
        }
        let text = decode_prefix(Codec::CodePage(936), &[0xd1, 0xd0, 0xbe], false);
        assert_eq!(text.text, "研");
        assert_eq!(text.consumed, 2);
        assert!(!text.lossy);
        assert!(decode_prefix(Codec::CodePage(936), &[0, 1, 0xff], true).lossy);
    }

    #[cfg(windows)]
    #[test]
    fn native_cmd_text_and_pages_use_the_local_codepage_without_changing_bytes() {
        use std::{path::PathBuf, time::Duration};
        use windows_sys::Win32::Globalization::{GetACP, GetOEMCP};
        let page = unsafe { GetOEMCP() };
        let character = [vec![0x82], vec![0x82, 0xa0], vec![0xd1, 0xd0]]
            .iter()
            .find_map(|bytes| {
                Codec::CodePage(page)
                    .strict(bytes)
                    .filter(|text| textual(text))
            })
            .unwrap_or_else(|| "é".into());
        let temporary = tempfile::tempdir().unwrap();
        let executor = LocalExecutor::open(
            temporary.path().join("Research"),
            temporary.path().join("execution"),
        )
        .unwrap();
        let cmd = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32/cmd.exe");
        executor
            .start(ExecutionRequest {
                execution_id: "native-codepage".into(),
                command: vec![
                    cmd.to_string_lossy().into(),
                    "/d".into(),
                    "/c".into(),
                    format!("echo probe-{character}-end"),
                ],
                timeout_ms: Some(15000),
                ..Default::default()
            })
            .unwrap();
        let receipt = executor
            .wait("native-codepage", Duration::from_secs(20))
            .unwrap();
        assert_eq!(receipt.exit_code, Some(0), "{receipt:?}");
        let raw = executor
            .read_output("native-codepage", OutputStream::Stdout, 0, 8192)
            .unwrap();
        let mut cursor = 0;
        let mut text = String::new();
        loop {
            let chunk = executor
                .read_output("native-codepage", OutputStream::Stdout, cursor, 4)
                .unwrap();
            let decoded = output_text(&executor, &receipt, OutputStream::Stdout, &chunk);
            assert!(!decoded.lossy, "CP{page} bytes {:?}", chunk.data);
            text.push_str(&decoded.text);
            assert!(decoded.consumed > 0 || cursor == raw.total_bytes);
            cursor += decoded.consumed as u64;
            if cursor == raw.total_bytes {
                break;
            }
        }
        assert_eq!(
            text.trim_end(),
            format!("probe-{character}-end"),
            "OEM CP{page}; ANSI CP{}; bytes {:?}",
            unsafe { GetACP() },
            raw.data
        );
        assert_eq!(
            executor
                .read_output("native-codepage", OutputStream::Stdout, 0, 8192)
                .unwrap()
                .data,
            raw.data
        );
        println!(
            "Native cmd OEM CP{page}; ANSI CP{}; exact bytes/pages passed",
            unsafe { GetACP() }
        );
    }

    #[cfg(windows)]
    #[test]
    fn native_text_after_a_long_ascii_prefix_and_without_a_newline_is_readable() {
        use std::{path::PathBuf, time::Duration};
        use windows_sys::Win32::Globalization::GetOEMCP;
        let page = unsafe { GetOEMCP() };
        let character = [vec![0x82], vec![0x82, 0xa0], vec![0xd1, 0xd0]].iter()
            .find_map(|bytes| Codec::CodePage(page).strict(bytes).filter(|text| textual(text)))
            .unwrap_or_else(|| "é".into());
        let temporary = tempfile::tempdir().unwrap();
        let executor = LocalExecutor::open(temporary.path().join("Research"), temporary.path().join("execution")).unwrap();
        let cmd = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32/cmd.exe");
        let prefix = "a".repeat(9000);
        executor.start(ExecutionRequest {
            execution_id: "late-native-text".into(),
            command: vec![cmd.to_string_lossy().into(), "/d".into(), "/c".into(),
                format!("(for /l %i in (1,1,90) do @(<nul set /p ={})) & (<nul set /p ={character}) & exit /b 0", "a".repeat(100))],
            timeout_ms: Some(15000), ..Default::default()
        }).unwrap();
        let receipt = executor.wait("late-native-text", Duration::from_secs(20)).unwrap();
        assert_eq!(receipt.exit_code, Some(0), "{receipt:?}");
        let whole = executor.read_output("late-native-text", OutputStream::Stdout, 0, 32768).unwrap();
        let text = output_text(&executor, &receipt, OutputStream::Stdout, &whole);
        assert_eq!(text.text, format!("{prefix}{character}"));
        assert!(!text.lossy);
        let tail = executor.read_output("late-native-text", OutputStream::Stdout, prefix.len() as u64, 128).unwrap();
        let text = output_text(&executor, &receipt, OutputStream::Stdout, &tail);
        assert_eq!(text.text, character);
        assert!(!text.lossy);
        assert_eq!(executor.read_output("late-native-text", OutputStream::Stdout, 0, 32768).unwrap().data, whole.data);
    }
}
