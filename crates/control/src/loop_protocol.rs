//! CLI-specific argv and native completion observations. The input journal and
//! process supervision stay shared; provider conversation IDs never identify a
//! local execution. Unknown events remain available in the raw output stream.
use crate::{ControlError, LoopProfile, LoopProtocol, Result};
use serde::Deserialize;
use serde_json::Value;
use std::io::Read;

pub(crate) fn validate_args(profile: &LoopProfile) -> Result<()> {
    for arg in &profile.args {
        let flag = arg.split('=').next().unwrap_or(arg);
        let conflict = arg.contains('\0')
            || arg == "--"
            || match profile.protocol {
                LoopProtocol::CodexExec => matches!(flag, "--ephemeral" | "--last"),
                LoopProtocol::ClaudeCodeStream | LoopProtocol::ClaudeCodeJson => {
                    matches!(
                        flag,
                        "--continue"
                            | "-c"
                            | "--resume"
                            | "-r"
                            | "--fork-session"
                            | "--no-session-persistence"
                            | "--session-id"
                            | "--output-format"
                            | "--input-format"
                            | "--print"
                            | "-p"
                    ) || (profile.protocol == LoopProtocol::ClaudeCodeJson && flag == "--verbose")
                }
            };
        if conflict {
            return Err(ControlError::Invalid(format!("profile argument {flag:?} conflicts with persistent CLI conversation framing; the loop adapter supplies turn, output and resume flags")));
        }
    }
    Ok(())
}

pub(crate) fn command(profile: &LoopProfile, thread: Option<&str>) -> Vec<String> {
    let mut args = vec![profile.program.clone()];
    args.extend(profile.args.clone());
    match profile.protocol {
        LoopProtocol::CodexExec => {
            args.push("exec".into());
            if thread.is_some() {
                args.push("resume".into());
            }
            args.extend(["--json".into(), "--skip-git-repo-check".into()]);
            if let Some(id) = thread {
                args.push(id.into());
            }
            args.extend(["--".into(), "-".into()]);
        }
        LoopProtocol::ClaudeCodeStream | LoopProtocol::ClaudeCodeJson => {
            args.extend(["--print".into(), "--output-format".into()]);
            if profile.protocol == LoopProtocol::ClaudeCodeStream {
                args.extend([
                    "stream-json".into(),
                    "--verbose".into(),
                    "--include-partial-messages".into(),
                ]);
            } else {
                args.push("json".into());
            }
            if let Some(id) = thread {
                args.extend(["--resume".into(), id.into()]);
            }
            args.extend(["--input-format".into(), "text".into()]);
        }
    }
    // The original text is persisted as ExecutionRequest.stdin. It never enters
    // argv, so both initial and resumed turns are independent of OS argv size.
    args
}

#[derive(Default)]
pub(crate) struct NativeEvent {
    pub thread_id: Option<String>,
    pub outcome: Option<std::result::Result<(), String>>,
}

/// Project control fields while serde skips unneeded payload strings/arrays
/// directly from the reader. The complete event remains in execution output.
pub(crate) fn observe_reader(
    protocol: &LoopProtocol,
    reader: impl Read,
) -> serde_json::Result<NativeEvent> {
    #[derive(Deserialize)]
    struct Header {
        #[serde(rename = "type")]
        kind: Option<String>,
        subtype: Option<String>,
        thread_id: Option<String>,
        session_id: Option<String>,
        is_error: Option<bool>,
    }
    let header: Header = serde_json::from_reader(reader)?;
    let value = serde_json::json!({
        "type": header.kind, "subtype": header.subtype,
        "thread_id": header.thread_id, "session_id": header.session_id,
        "is_error": header.is_error,
    });
    let mut event = observe(protocol, &value);
    if let Some(Err(error)) = &mut event.outcome {
        *error = "native turn failed; full error details remain in this input's stdout".into();
    }
    Ok(event)
}

pub(crate) fn observe(protocol: &LoopProtocol, value: &Value) -> NativeEvent {
    let kind = value.get("type").and_then(Value::as_str);
    match protocol {
        LoopProtocol::CodexExec => match kind {
            Some("thread.started") => NativeEvent {
                thread_id: value
                    .get("thread_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                ..Default::default()
            },
            Some("turn.completed") => NativeEvent {
                outcome: Some(Ok(())),
                ..Default::default()
            },
            Some("turn.failed") => NativeEvent {
                outcome: Some(Err(value
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .unwrap_or("native turn failed")
                    .into())),
                ..Default::default()
            },
            _ => NativeEvent::default(),
        },
        LoopProtocol::ClaudeCodeStream | LoopProtocol::ClaudeCodeJson => {
            let init = kind == Some("system")
                && value.get("subtype").and_then(Value::as_str) == Some("init");
            let result = kind == Some("result");
            if !init && !result {
                return NativeEvent::default();
            }
            let thread_id = value
                .get("session_id")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let outcome = if result {
                let success = value.get("is_error").and_then(Value::as_bool) == Some(false)
                    && value.get("subtype").and_then(Value::as_str) == Some("success");
                Some(if thread_id.is_none() {
                    Err("Claude Code result is missing session_id".into())
                } else if success {
                    Ok(())
                } else {
                    // is_error can be true even with subtype='success'. A zero
                    // exit or a misleading subtype alone is not completion.
                    let message = value
                        .get("errors")
                        .and_then(Value::as_array)
                        .and_then(|errors| errors.iter().find_map(Value::as_str))
                        .or_else(|| value.get("result").and_then(Value::as_str))
                        .or_else(|| value.get("subtype").and_then(Value::as_str))
                        .unwrap_or("Claude Code result has no successful completion");
                    Err(message.into())
                })
            } else {
                None
            };
            NativeEvent { thread_id, outcome }
        }
    }
}
