//! Supervised process transport shared by the PDF and ordinary document readers.
use crate::{
    backends::container_paths::ContainerPaths, product_worker::project_input_paths, storage,
    ExecutionError, LocalExecutor, OutputStream, Result, Workspace,
};
use aros_protocol::{ExecutionRequest, ExecutionStatus};
use serde_json::{json, Value};
use std::time::{Duration, Instant};

pub(crate) struct ReadWorker<'a> {
    pub module: &'static str,
    pub input: Value,
    pub output_directory: std::path::PathBuf,
    pub max_output: u64,
    pub timeout_ms: u64,
    pub run_id: Option<&'a str>,
    pub tool_call_id: Option<&'a str>,
}
pub(crate) struct WorkerOutput {
    pub execution_id: String,
    pub value: Value,
}

impl LocalExecutor {
    pub(crate) fn document_output(
        &self,
        workspace: &Workspace,
        kind: &str,
    ) -> Result<std::path::PathBuf> {
        let output = match self.workspace_scope(workspace)? {
            None => self.state_root.join(kind),
            Some(scope) => self
                .state_root
                .join("workspace-previews")
                .join(storage::sha256(scope.to_string_lossy().as_bytes()))
                .join(kind),
        };
        std::fs::create_dir_all(&output)?;
        Ok(output)
    }

    pub(crate) fn run_document_worker(
        &self,
        mut worker: ReadWorker<'_>,
        cancelled: impl Fn() -> bool,
    ) -> Result<WorkerOutput> {
        if cancelled() {
            return Err(invalid("document read cancelled before execution"));
        }
        let execution_id = format!("{}-{}", worker.module, uuid::Uuid::new_v4().simple());
        let executor = self.with_process_grants(&[], &[worker.output_directory])?;
        let mut request = executor.product_worker_request(
            &format!("aros_research.knowledge.{}", worker.module),
            ExecutionRequest {
                execution_id: execution_id.clone(),
                run_id: worker.run_id.map(str::to_owned),
                tool_call_id: worker.tool_call_id.map(str::to_owned),
                cwd: ".".into(),
                timeout_ms: Some(worker.timeout_ms + 5000),
                max_output_bytes: Some(worker.max_output),
                ..Default::default()
            },
        )?;
        let paths = executor.product_worker_paths(&request)?;
        if let Some(paths) = &paths {
            project_input_paths(paths, &mut worker.input, &["/source_path", "/output_dir"])?;
        }
        request.stdin = Some(serde_json::to_string(&worker.input)?);
        executor.start(request)?;
        let started = Instant::now();
        let failure = |code: &str, message: &str| WorkerOutput {
            execution_id: execution_id.clone(),
            value: json!({"status":code,"error":{"code":code,"message":message}}),
        };
        let receipt = loop {
            let receipt = self.wait(&execution_id, Duration::from_millis(50))?;
            if receipt.status.is_terminal() || receipt.status == ExecutionStatus::Unknown {
                break receipt;
            }
            if cancelled() || started.elapsed() >= Duration::from_millis(worker.timeout_ms + 10000)
            {
                self.cancel(&execution_id)?;
                let receipt = self.wait(&execution_id, Duration::from_secs(3))?;
                return Ok(failure(
                    if receipt.status == ExecutionStatus::Cancelled {
                        "cancelled"
                    } else {
                        "reader_timeout"
                    },
                    "Document read stopped before a complete result was available",
                ));
            }
        };
        if receipt.status != ExecutionStatus::Completed || receipt.stdout_truncated {
            return Ok(failure(
                "reader_failed",
                "Document reader did not complete; verify the configured interpreter's parser dependencies and inspect this execution's logs",
            ));
        }
        let stdout = self.read_output(
            &execution_id,
            OutputStream::Stdout,
            0,
            worker.max_output as usize,
        )?;
        match serde_json::from_slice(&stdout.data) {
            Ok(mut value) if !stdout.truncated => {
                if let Some(paths) = &paths {
                    restore_document_paths(paths, &mut value);
                }
                Ok(WorkerOutput { execution_id, value })
            }
            _ => Ok(failure(
                "reader_failed",
                "Document reader returned invalid or incomplete JSON; inspect this execution's logs",
            )),
        }
    }
}

fn restore_document_paths(paths: &ContainerPaths, value: &mut Value) {
    fn restore(paths: &ContainerPaths, value: &mut Value) {
        if let Some(path) = value.as_str().and_then(|path| paths.restore(path)) {
            *value = path.into();
        }
    }
    for field in [
        "/source/path",
        "/source/original_path",
        "/representation/path",
    ] {
        if let Some(value) = value.pointer_mut(field) {
            restore(paths, value);
        }
    }
    if let Some(pages) = value.get_mut("pages").and_then(Value::as_array_mut) {
        for page in pages {
            if let Some(value) = page.pointer_mut("/image/path") {
                restore(paths, value);
            }
        }
    }
}

fn invalid(message: &str) -> ExecutionError {
    std::io::Error::new(std::io::ErrorKind::InvalidInput, message).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn container_document_paths_round_trip_without_rewriting_content_or_cursor() {
        let mut paths = ContainerPaths::from_root(r"\\?\C:\Research").unwrap();
        let output = r"\\?\D:\State\previews";
        paths.register(output).unwrap();
        let source = r"\\?\C:\Research\Knowledge\paper.pdf";
        let mut input = json!({"source_path":source,"output_dir":output,
            "source_id":null,"cursor":"opaque-original-cursor"});
        project_input_paths(&paths, &mut input, &["/source_path", "/output_dir"]).unwrap();
        assert_eq!(input["source_path"], "/Knowledge/paper.pdf");
        assert_eq!(
            paths.restore("/workspace/Knowledge/paper.pdf").as_deref(),
            Some(source)
        );
        assert_eq!(input["output_dir"], "/host/d/State/previews");
        assert_eq!(input["cursor"], "opaque-original-cursor");
        assert_eq!(input["source_id"], Value::Null);

        let mut output = json!({
            "source":{"id":"retained-source","path":"/host/d/State/previews/.pdf-sources/source.pdf",
                "original_path":input["source_path"]},
            "representation":{"path":"/host/d/State/previews/text.txt","sha256":"retained-digest"},
            "pages":[{"image":{"path":"/host/d/State/previews/page.png"},"text":"/workspace/Knowledge/paper.pdf"},
                {"image":null}],
            "text":"Read /workspace/Knowledge/paper.pdf",
            "next_cursor":"opaque-original-cursor"});
        restore_document_paths(&paths, &mut output);
        assert_eq!(output["source"]["original_path"], source);
        assert_eq!(
            output["source"]["path"],
            r"\\?\D:\State\previews\.pdf-sources\source.pdf"
        );
        assert_eq!(
            output["representation"]["path"],
            r"\\?\D:\State\previews\text.txt"
        );
        assert_eq!(
            output["pages"][0]["image"]["path"],
            r"\\?\D:\State\previews\page.png"
        );
        assert_eq!(output["source"]["id"], "retained-source");
        assert_eq!(output["representation"]["sha256"], "retained-digest");
        assert_eq!(output["pages"][0]["text"], "/workspace/Knowledge/paper.pdf");
        assert_eq!(output["pages"][1]["image"], Value::Null);
        assert_eq!(output["text"], "Read /workspace/Knowledge/paper.pdf");
        assert_eq!(output["next_cursor"], "opaque-original-cursor");
    }
}
