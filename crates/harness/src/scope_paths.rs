//! File tools and processes share the Run's working directory. Model-facing
//! paths are ordinary filesystem paths; old workspace URIs remain readable.
use crate::{HarnessError, Result};
use aros_execution::LocalExecutor;
use aros_protocol::{ContentBlock, ExecutionRequest, ToolCall, ToolResult};
use serde_json::{json, Value};
use std::path::Path;

pub(crate) fn directory(value: &str) -> Result<String> {
    normalize(value)
}
fn normalize(value: &str) -> Result<String> {
    validate_relative(value)?;
    let mut parts = Vec::new();
    for part in value.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if parts.pop().is_none() {
                    return Err(HarnessError::InvalidRequest(
                        "relative path escapes the research root".into(),
                    ));
                }
            }
            other => parts.push(other),
        }
    }
    Ok(if parts.is_empty() {
        ".".into()
    } else {
        parts.join("/")
    })
}
fn validate_relative(value: &str) -> Result<()> {
    if value.starts_with('/')
        || value.starts_with('\\')
        || value.contains('\0')
        || value.contains('\\')
        || value
            .split('/')
            .next()
            .is_some_and(|part| part.contains(':'))
    {
        return Err(HarnessError::InvalidRequest(
            "use a path relative to the current directory or an absolute path within the research root".into(),
        ));
    }
    Ok(())
}
pub(crate) fn resolve(directory: &str, value: &str) -> Result<String> {
    if let Some(value) = value.strip_prefix("workspace:///") {
        let decoded = percent_encoding::percent_decode_str(value)
            .decode_utf8()
            .map_err(|_| {
                HarnessError::InvalidRequest("workspace URI must contain valid UTF-8".into())
            })?;
        return normalize(&decoded);
    }
    // Check the supplied form before joining so an absolute/drive path cannot
    // become an apparently relative child. Parent segments resolve against the
    // recorded cwd; the user workspace, not that cwd, is the access boundary.
    validate_relative(value)?;
    let directory = normalize(directory)?;
    normalize(&format!("{directory}/{value}"))
}

pub(crate) fn resolve_path(root: &Path, directory: &str, value: &str) -> Result<String> {
    #[cfg(windows)]
    let value = windows_path(value);
    #[cfg(windows)]
    let value = value.as_str();
    if Path::new(value).is_absolute() {
        let root = root
            .to_string_lossy()
            .replace(std::path::MAIN_SEPARATOR, "/");
        #[cfg(windows)]
        let root = windows_path(&root);
        let root = root.trim_end_matches('/');
        let prefix = value.get(..root.len()).unwrap_or_default();
        #[cfg(windows)]
        let matches = prefix.eq_ignore_ascii_case(root);
        #[cfg(not(windows))]
        let matches = prefix == root;
        if matches {
            let suffix = &value[root.len()..];
            if suffix.is_empty() || suffix.starts_with('/') {
                return normalize(suffix.trim_start_matches('/'));
            }
        }
        return Err(HarnessError::InvalidRequest(
            "path is outside the research root".into(),
        ));
    }
    resolve(directory, value)
}

#[cfg(windows)]
fn windows_path(value: &str) -> String {
    let value = value.replace('\\', "/");
    if let Some(path) = value.strip_prefix("//?/UNC/") {
        format!("//{path}")
    } else {
        value.strip_prefix("//?/").unwrap_or(&value).to_owned()
    }
}

pub(crate) fn resolve_execution_path(
    executor: &LocalExecutor,
    request: &ExecutionRequest,
    directory: &str,
    value: &str,
) -> Result<String> {
    let root = executor.workspace().root();
    match resolve_path(root, directory, value) {
        Ok(path) => Ok(path),
        Err(_) if value.starts_with('/') || Path::new(value).is_absolute() => {
            let path = executor
                .execution_host_path(request, value)
                .map_err(|error| HarnessError::Execution(error.to_string()))?;
            resolve_path(root, directory, &path.to_string_lossy())
        }
        Err(error) => Err(error),
    }
}

fn path_request(executor: &LocalExecutor, call: &ToolCall) -> Result<ExecutionRequest> {
    let prefix = if crate::tools::builtin_name(&call.name) == "job" {
        "job"
    } else {
        "exec"
    };
    let mut request = ExecutionRequest {
        execution_id: format!("{prefix}-{}", call.tool_call_id),
        ..ExecutionRequest::default()
    };
    if matches!(crate::tools::builtin_name(&call.name), "shell" | "job") {
        request.backend_id = call
            .arguments
            .get("backend_id")
            .cloned()
            .map(serde_json::from_value)
            .transpose()
            .map_err(|_| HarnessError::InvalidRequest("backend_id must be a string".into()))?;
        request.command = call
            .arguments
            .get("command")
            .cloned()
            .map(crate::job_tools::command_arguments)
            .transpose()
            .map_err(|_| {
                HarnessError::InvalidRequest("command must be a nonempty array of strings".into())
            })?
            .unwrap_or_default();
        let environment = call
            .arguments
            .get("environment_ref")
            .cloned()
            .map(serde_json::from_value)
            .transpose()
            .map_err(|error| {
                HarnessError::InvalidRequest(format!("invalid execution environment: {error}"))
            })?;
        request = crate::environment_tools::execution_request(executor, request, environment)?;
    }
    Ok(request)
}

pub(crate) fn remote_execution(executor: &LocalExecutor, call: &ToolCall) -> Result<bool> {
    let request = match crate::tools::builtin_name(&call.name) {
        "shell" => path_request(executor, call)?,
        "job" if call.arguments["action"] == "start" => path_request(executor, call)?,
        "job" => match call.arguments.get("execution_id").and_then(Value::as_str) {
            Some(id) => ExecutionRequest { execution_id: id.into(), ..Default::default() },
            None => return Ok(false),
        },
        _ => return Ok(false),
    };
    executor.execution_uses_remote_workspace(&request)
        .map_err(|error| HarnessError::Execution(error.to_string()))
}

pub(crate) fn call(executor: &LocalExecutor, directory: &str, original: &ToolCall) -> Result<ToolCall> {
    let directory = normalize(directory)?;
    let mut call = original.clone();
    if remote_execution(executor, original)? || (call.name == "files"
        && matches!(call.arguments["action"].as_str(), Some("upload" | "download"))) {
        return Ok(call);
    }
    let keys: &[(&str, bool)] = match crate::tools::builtin_name(&call.name) {
        "shell" => &[("cwd", true), ("environment_scope", false)],
        "git" => &[("cwd", true)],
        "job" if call.arguments.get("action").and_then(Value::as_str) == Some("start") => {
            &[("cwd", true), ("environment_scope", false)]
        }
        "read_file" | "read_image" | "write_file" | "edit_file" => &[("path", false)],
        "files" if call.arguments.get("action").and_then(Value::as_str) == Some("move") => {
            &[("source", false), ("destination", false)]
        }
        "files" if call.arguments["action"] == "find" => &[("path", true)],
        "files" => &[("path", false)],
        "list_files" | "search" => &[("path", true)],
        _ => return Ok(call),
    };
    let mut request = None;
    let mut resolve = |value: &str| -> Result<String> {
        if let Ok(path) = resolve_path(executor.workspace().root(), &directory, value) {
            return Ok(path);
        }
        if request.is_none() {
            request = Some(path_request(executor, original)?);
        }
        resolve_execution_path(executor, request.as_ref().unwrap(), &directory, value)
    };
    for (key, default) in keys {
        let value = match call.arguments.get(*key) {
            Some(value) => value
                .as_str()
                .ok_or_else(|| HarnessError::InvalidRequest(format!("{key} must be a string")))?,
            None if *default => ".",
            None => continue,
        };
        call.arguments[*key] = json!(resolve(value)?);
    }
    if call.name == "git" {
        if let Some(value) = call.arguments.get("path") {
            let value = value
                .as_str()
                .ok_or_else(|| HarnessError::InvalidRequest("path must be a string".into()))?;
            call.arguments["path"] = json!(resolve(value)?);
        }
    }
    Ok(call)
}
pub(crate) fn display(directory: &str, value: &str) -> String {
    let Ok(path) = resolve(".", value) else {
        return value.into();
    };
    let base: Vec<_> = directory
        .split('/')
        .filter(|part| !matches!(*part, "" | "."))
        .collect();
    let target: Vec<_> = path
        .split('/')
        .filter(|part| !matches!(*part, "" | "."))
        .collect();
    let shared = base.iter().zip(&target).take_while(|(a, b)| a == b).count();
    let relative = std::iter::repeat_n("..", base.len() - shared)
        .chain(target[shared..].iter().copied())
        .collect::<Vec<_>>()
        .join("/");
    if relative.is_empty() {
        ".".into()
    } else {
        relative
    }
}
pub(crate) fn result(root: &Path, directory: &str, tool: &str, result: &mut ToolResult, remote: bool) {
    if !matches!(
        crate::tools::builtin_name(tool),
        "read_file"
            | "read_image"
            | "files"
            | "write_file"
            | "edit_file"
            | "list_files"
            | "search"
            | "git"
            | "shell"
            | "job"
    ) {
        return;
    }
    fn paths(value: &mut Value, directory: &str, remote: bool, transfer: bool) {
        match value {
            Value::Object(object) => {
                for (key, value) in object {
                    if (remote && key == "cwd") || (transfer && key == "path") { continue; }
                    if matches!(
                        key.as_str(),
                        "path"
                            | "source_path"
                            | "original_path"
                            | "repository_root"
                            | "cwd"
                            | "environment_file"
                    ) && value.is_string()
                    {
                        *value = json!(display(directory, value.as_str().unwrap()));
                    } else {
                        paths(value, directory, remote, transfer);
                    }
                }
            }
            Value::Array(values) => {
                for value in values {
                    paths(value, directory, remote, transfer);
                }
            }
            _ => {}
        }
    }
    for block in &mut result.content {
        if let ContentBlock::Text { text } = block {
            if let Ok(mut value) = serde_json::from_str::<Value>(text) {
                let transfer = tool == "files" && value.get("backend_id").is_some()
                    && value["result"].get("local_path").is_some();
                paths(&mut value, directory, remote, transfer);
                if matches!(crate::tools::builtin_name(tool), "shell" | "job") {
                    if let Some(environment) = value.get_mut("environment") {
                        crate::environment_tools::relative_working_paths(environment, root, directory);
                    }
                    if let Some(environments) = value.get_mut("environments").and_then(Value::as_array_mut) {
                        for environment in environments {
                            crate::environment_tools::relative_working_paths(environment, root, directory);
                        }
                    }
                }
                *text = value.to_string();
            }
        }
    }
    // AssetRef.uri is deliberately untouched: it already addresses the real
    // user-root file and remains valid outside this Run or after a fork.
}

#[cfg(test)]
mod tests {
    use super::{display, resolve, resolve_path};

    #[test]
    fn container_absolute_paths_keep_file_and_process_ownership() {
        use aros_execution::{BackendConfig, ExecutionPolicy, ExecutorOptions, LocalExecutor};
        use aros_protocol::ToolCall;
        use serde_json::json;
        let temporary = tempfile::tempdir().unwrap();
        let executor = LocalExecutor::open_with_options(
            temporary.path().join("Research"),
            temporary.path().join("state"),
            ExecutorOptions {
                policy: ExecutionPolicy {
                    default_backend: "research".into(),
                    ..Default::default()
                },
                backends: vec![BackendConfig::Container {
                    backend_id: "research".into(),
                    image: "unused".into(),
                    network: None,
                    engine: "docker".into(),
                    endpoint: "unix:///unused".into(),
                    max_concurrent: 1,
                }],
                ..Default::default()
            },
        )
        .unwrap();
        executor
            .workspace()
            .initialize_user_research_space()
            .unwrap();
        let directory = "Sessions/research/workspace";
        for path in [
            "/Universe/topics/method.md",
            "/workspace/Universe/topics/method.md",
        ] {
            let original = ToolCall {
                name: "write_file".into(),
                tool_call_id: "save".into(),
                arguments: json!({"path":path,"text":"Keep the source conditions."}),
                provider_call_id: None,
            };
            let call = super::call(&executor, directory, &original).unwrap();
            assert_eq!(call.arguments["path"], "Universe/topics/method.md");
            assert_eq!(original.arguments["path"], path);
        }
        for name in ["shell", "job"] {
            for command in [json!(["python"]), json!("[\"python\"]")] {
                let original = ToolCall {
                    name: name.into(),
                    tool_call_id: "execute".into(),
                    arguments: json!({"action":"start","command":command,
                        "cwd":"/Sessions/research/workspace", "environment_scope":"/System/env"}),
                    provider_call_id: None,
                };
                let call = super::call(&executor, directory, &original).unwrap();
                assert_eq!(call.arguments["cwd"], directory);
                assert_eq!(call.arguments["environment_scope"], "System/env");
                let mut local = original.clone();
                local.arguments["backend_id"] = json!("local");
                assert!(super::call(&executor, directory, &local).is_err());
            }
        }
        for path in ["/etc/passwd", "/tmp/private", "/Universe/../../outside"] {
            let call = ToolCall {
                name: "read_file".into(),
                tool_call_id: "outside".into(),
                arguments: json!({"path":path}),
                provider_call_id: None,
            };
            assert!(super::call(&executor, directory, &call).is_err(), "{path}");
        }
    }

    #[test]
    fn relative_execution_locations_cover_bindings_without_rewriting_programs_or_task_output() {
        use aros_protocol::{ContentBlock, ToolResult};
        use serde_json::{json, Value};
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().join("Research 资料");
        let directory = "Sessions/demo/workspace";
        let scope = root.join(directory);
        let writable = root.join("System/state/environment");
        let program = root.join("System/software/python");
        let outside = temporary.path().join("External tools");
        let binding = json!({"backend_id":"local","scope_root":scope,"writable_root":writable,
            "resolved_program":program,"python":program});
        let source = json!({"environment":binding,"stdout":scope.to_string_lossy()});
        for tool in ["shell", "job"] {
            let mut result = ToolResult { content:vec![ContentBlock::Text { text:source.to_string() }], ..Default::default() };
            super::result(&root, directory, tool, &mut result, false);
            let ContentBlock::Text { text } = &result.content[0] else { panic!("text result") };
            let value: Value = serde_json::from_str(text).unwrap();
            assert_eq!(value["environment"]["scope_root"], ".");
            assert_eq!(value["environment"]["writable_root"], "../../../System/state/environment");
            assert_eq!(value["environment"]["resolved_program"], source["environment"]["resolved_program"]);
            assert_eq!(value["environment"]["python"], source["environment"]["python"]);
            assert_eq!(value["stdout"], source["stdout"]);
            assert_eq!(resolve_path(&root, directory, value["environment"]["writable_root"].as_str().unwrap()).unwrap(),
                "System/state/environment");
        }
        let mut descriptor = json!({"environments":[
            {"backend_id":"local","binding":binding},
            {"backend_id":"ssh","binding":binding},
            {"backend_id":"local","binding":{"scope_root":outside,"writable_root":outside}}
        ]});
        let original = descriptor.clone();
        let mut result = ToolResult { content:vec![ContentBlock::Text { text:descriptor.to_string() }], ..Default::default() };
        super::result(&root, directory, "job", &mut result, false);
        let ContentBlock::Text { text } = &result.content[0] else { panic!("text result") };
        descriptor = serde_json::from_str(text).unwrap();
        assert_eq!(descriptor["environments"][0]["binding"]["scope_root"], ".");
        assert_eq!(descriptor["environments"][1], original["environments"][1]);
        assert_eq!(descriptor["environments"][2], original["environments"][2]);
    }

    #[test]
    fn returned_paths_are_reusable_by_files_and_processes() {
        let cwd = "Sessions/research/workspace";
        for (stored, expected) in [
            ("Sessions/research/workspace/notes.txt", "notes.txt"),
            (
                "Sessions/research/deliverables/paper.md",
                "../deliverables/paper.md",
            ),
            (
                "Knowledge/paper notes.txt",
                "../../../Knowledge/paper notes.txt",
            ),
            ("System/env/IOP", "../../../System/env/IOP"),
            (".", "../../.."),
        ] {
            let path = display(cwd, stored);
            assert_eq!(path, expected);
            assert_eq!(resolve(cwd, &path).unwrap(), stored);
        }
        assert_eq!(
            display(cwd, "workspace:///Knowledge/paper%20notes.txt"),
            "../../../Knowledge/paper notes.txt"
        );
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("Knowledge/new.txt");
        assert_eq!(
            resolve_path(root.path(), cwd, target.to_str().unwrap()).unwrap(),
            "Knowledge/new.txt"
        );
        assert!(resolve_path(
            root.path(),
            cwd,
            root.path()
                .parent()
                .unwrap()
                .join("elsewhere.txt")
                .to_str()
                .unwrap()
        )
        .is_err());
    }

    #[cfg(windows)]
    #[test]
    fn windows_native_paths_accept_ordinary_and_verbatim_forms() {
        let root = std::path::Path::new(r"\\?\E:\ARos\Research");
        for path in [
            r"E:\ARos\Research\Knowledge\paper.txt",
            "e:/aros/research/Knowledge/paper.txt",
            r"\\?\E:\ARos\Research\Knowledge\paper.txt",
        ] {
            assert_eq!(
                resolve_path(root, "Sessions/s/workspace", path).unwrap(),
                "Knowledge/paper.txt"
            );
        }
    }

    #[test]
    fn path_forms_cannot_bypass_the_user_root() {
        let cwd = "Sessions/research/workspace";
        for path in [
            "/tmp/file",
            "C:/file",
            "C:file",
            "\\\\server\\file",
            "nested\\file",
            "https://example.test/file",
            "bad\0file",
            "../../../../file",
            "workspace:///../file",
            "workspace:///%2e%2e/file",
            "workspace:///%2Ftmp/file",
        ] {
            assert!(resolve(cwd, path).is_err(), "accepted {path:?}");
        }
        assert_eq!(resolve(cwd, "../../..").unwrap(), ".");
        assert_eq!(
            resolve(cwd, "workspace:///Knowledge/paper%20notes.txt").unwrap(),
            "Knowledge/paper notes.txt"
        );
    }
}
