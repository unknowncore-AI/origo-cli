//! Native document layout jobs share process supervision and the PDF source cache.
use crate::{
    backends::container_paths::ContainerPaths, product_worker::project_input_paths, storage,
    EnvironmentConfig, ExecutionError, LocalExecutor, Result, Workspace,
};
pub use aros_protocol::FileRenderRequest;
use aros_protocol::{
    ExecutionEnvironmentRef, ExecutionRequest, ExecutionStatus, ToolchainManifest,
};
use fs2::FileExt;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

impl LocalExecutor {
    pub fn render_file(&self, workspace: &Workspace, request: FileRenderRequest) -> Result<Value> {
        self.workspace_scope(workspace)?;
        if request.format != "pdf" {
            return Err(invalid("layout preview currently supports format 'pdf'"));
        }
        if request
            .command_id
            .as_ref()
            .is_some_and(|id| id.trim().is_empty())
        {
            return Err(invalid("command_id must not be empty"));
        }
        let id = match &request.command_id {
            Some(command) => format!(
                "render-{}",
                storage::sha256(&serde_json::to_vec(&(workspace.root(), command))?)
            ),
            None => format!("render-{}", uuid::Uuid::new_v4().simple()),
        };
        let directory = self
            .document_output(workspace, "layout-previews")?
            .join(&id);
        std::fs::create_dir_all(&directory)?;
        let lock = crate::process::open_lock(&directory.join("prepare.lock"))?;
        FileExt::lock_exclusive(&lock)?;
        let request_value = serde_json::to_value(&request)?;
        if directory.join("request.json").is_file() {
            let saved: Value = storage::read_json(&directory.join("request.json"))?;
            if saved["request"] != request_value {
                return Err(ExecutionError::ExecutionConflict(id));
            }
            if self.receipt(&id)?.is_some() {
                return self.file_render_status(workspace, &id);
            }
        }
        let source = workspace.resolve_existing(&request.path)?;
        storage::open_regular(&source)?;
        let extension = source
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let programs: &[&str] = match extension.as_str() {
            "ppt" | "pptx" | "odp" | "doc" | "docx" | "odt" | "rtf" | "xls" | "xlsx"
            | "ods" => &["libreoffice", "soffice"],
            "tex" => &["latexmk", "pdflatex", "xelatex", "lualatex"],
            _ => return Err(invalid("layout preview requires an Office, OpenDocument or TeX source")),
        };
        let (environment_ref, program_paths) =
            self.layout_environment(request.environment_ref, programs)?;
        let cwd = source
            .parent()
            .unwrap()
            .strip_prefix(self.workspace.root())
            .map_err(|_| invalid("source directory is outside this execution workspace"))?;
        let pdf_cache = self.document_output(workspace, "pdf-previews")?;
        let mut input = json!({"source_path": source, "source_name":request.path, "extension":extension,
            "directory": directory, "pdf_cache":pdf_cache,
            "program_paths":program_paths,"request":request_value});
        storage::write_json(&directory.join("request.json"), &input)?;
        let executor = self.with_process_grants(&[], &[directory.clone(), pdf_cache])?;
        let mut execution = executor.product_worker_request(
            "aros_research.knowledge.layout_render",
            ExecutionRequest {
                execution_id: id.clone(),
                cwd: if cwd.as_os_str().is_empty() {
                    ".".into()
                } else {
                    cwd.to_string_lossy().into()
                },
                timeout_ms: request.timeout_ms,
                resources: request.resources,
                environment_ref,
                ..Default::default()
            },
        )?;
        if let Some(paths) = executor.product_worker_paths(&execution)? {
            project_layout_paths(&paths, &mut input)?;
        }
        execution.stdin = Some(serde_json::to_string(&input)?);
        let receipt = executor.start_background(execution)?;
        Ok(json!({"execution_id":id, "state":receipt.status}))
    }

    fn layout_environment(
        &self,
        requested: Option<ExecutionEnvironmentRef>,
        names: &[&str],
    ) -> Result<(Option<ExecutionEnvironmentRef>, BTreeMap<String, String>)> {
        let explicit = requested.is_some();
        let backend = self
            .selected_backend(&ExecutionRequest {
                environment_ref: requested.clone(),
                ..Default::default()
            })?
            .id()
            .to_owned();
        let references = if let Some(reference) = requested {
            vec![reference]
        } else {
            self.execution_environments()?
                .into_iter()
                .filter(|e| {
                    e.available && e.enabled && e.backend_id == backend && e.kind == "toolchain"
                })
                .map(|e| e.reference)
                .collect()
        };
        for reference in references {
            let definition = self.configured_environment(&ExecutionRequest {
                environment_ref: Some(reference.clone()),
                ..Default::default()
            })?;
            let Some(EnvironmentConfig::Toolchain {
                root,
                manifest_path,
                backend_id,
                ..
            }) = definition
            else {
                if explicit {
                    return Err(invalid(
                        "layout rendering needs a toolchain environment on its selected backend",
                    ));
                }
                continue;
            };
            if backend_id != backend {
                return Err(invalid(
                    "layout environment differs from the selected execution backend",
                ));
            }
            let manifest: ToolchainManifest = storage::read_json(Path::new(&manifest_path))?;
            let paths: BTreeMap<_, _> = manifest
                .executables
                .iter()
                .filter(|(name, _)| names.contains(&name.as_str()))
                .map(|(name, executable)| {
                    (
                        name.clone(),
                        Path::new(&root)
                            .join(&executable.path)
                            .to_string_lossy()
                            .into_owned(),
                    )
                })
                .collect();
            if explicit || !paths.is_empty() {
                return Ok((Some(reference), paths));
            }
        }
        // The worker also resolves ordinary installed programs on its actual PATH.
        Ok((None, BTreeMap::new()))
    }

    fn layout_directory(&self, workspace: &Workspace, id: &str) -> Result<PathBuf> {
        self.execution_dir(id)?; // Reuse execution identity validation before joining.
        let directory = self.document_output(workspace, "layout-previews")?.join(id);
        if !directory.join("request.json").is_file() {
            return Err(ExecutionError::NotFound(id.into()));
        }
        Ok(directory)
    }

    pub fn file_render_status(&self, workspace: &Workspace, id: &str) -> Result<Value> {
        let directory = self.layout_directory(workspace, id)?;
        let receipt = self
            .receipt(id)?
            .ok_or_else(|| ExecutionError::NotFound(id.into()))?;
        let mut result = json!({"execution_id": id, "state": receipt.status});
        if receipt.status.is_terminal() {
            if matches!(
                receipt.status,
                ExecutionStatus::Cancelled | ExecutionStatus::TimedOut
            ) {
                result["error"] = json!({"code":receipt.status,"message":"Layout rendering stopped before completion"});
            } else if directory.join("result.json").is_file() {
                let value: Value = storage::read_json(&directory.join("result.json"))?;
                for key in [
                    "state",
                    "pdf_source_id",
                    "source_revision",
                    "source_path",
                    "renderer",
                    "error",
                    "missing_dependencies",
                ] {
                    if let Some(value) = value.get(key) {
                        result[key] = value.clone();
                    }
                }
            } else {
                result["state"] = json!("failed");
                result["error"] = json!({"code":"render_failed", "message":receipt.error.unwrap_or_else(|| "Renderer did not publish a PDF; inspect this execution's output".into())});
            }
        }
        Ok(result)
    }

    pub fn cancel_file_render(&self, workspace: &Workspace, id: &str) -> Result<Value> {
        self.layout_directory(workspace, id)?;
        self.cancel(id)?;
        self.file_render_status(workspace, id)
    }
}

fn project_layout_paths(paths: &ContainerPaths, input: &mut Value) -> Result<()> {
    project_input_paths(paths, input, &["/source_path", "/directory", "/pdf_cache"])?;
    if let Some(programs) = input
        .get_mut("program_paths")
        .and_then(Value::as_object_mut)
    {
        for value in programs.values_mut() {
            let path = value
                .as_str()
                .ok_or_else(|| invalid("renderer path must be a string"))?;
            *value = paths.mount_target(Path::new(path))?.into();
        }
    }
    Ok(())
}

fn invalid(message: &str) -> ExecutionError {
    std::io::Error::new(std::io::ErrorKind::InvalidInput, message).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn container_layout_paths_preserve_saved_request_and_logical_source() {
        let mut paths = ContainerPaths::from_root(r"\\?\C:\Research").unwrap();
        paths.register(r"\\?\D:\State\layout-previews").unwrap();
        paths.register(r"\\?\D:\State\pdf-previews").unwrap();
        paths.register(r"\\?\E:\Shared tools\tex").unwrap();
        let original = json!({"source_path":r"\\?\C:\Research\Sessions\s\paper.tex",
            "source_name":"Sessions/s/paper.tex","directory":r"\\?\D:\State\layout-previews\job",
            "pdf_cache":r"\\?\D:\State\pdf-previews","extension":"tex",
            "program_paths":{"pdflatex":r"\\?\E:\Shared tools\tex\bin\pdflatex"},
            "request":{"path":"Sessions/s/paper.tex","command_id":"original-command"}});
        let mut input = original.clone();
        project_layout_paths(&paths, &mut input).unwrap();
        assert_eq!(input["source_path"], "/Sessions/s/paper.tex");
        for path in [
            input["source_path"].as_str().unwrap(),
            "/workspace/Sessions/s/paper.tex",
        ] {
            assert_eq!(
                paths.restore(path).as_deref(),
                original["source_path"].as_str()
            );
        }
        assert_eq!(input["directory"], "/host/d/State/layout-previews/job");
        assert_eq!(input["pdf_cache"], "/host/d/State/pdf-previews");
        assert_eq!(
            input["program_paths"]["pdflatex"],
            "/host/e/Shared tools/tex/bin/pdflatex"
        );
        assert_eq!(input["source_name"], original["source_name"]);
        assert_eq!(input["request"], original["request"]);
        assert_ne!(input["source_path"], original["source_path"]);
    }
}
