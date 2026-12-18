//! Selected PDF pages use the installed research parser through the ordinary
//! execution supervisor. Rust owns paths, process receipts and media transport;
//! the Python module owns snapshotting, PDFium parsing and page coverage.
mod projection;

use crate::document_worker::ReadWorker;
use crate::{storage, ExecutionError, LocalExecutor, Result, Workspace};
use aros_protocol::{ErrorInfo, PdfReadRequest, PdfReadResult};
use serde_json::json;

pub type PdfRendererConfig = crate::ProductPythonConfig;

impl LocalExecutor {
    /// The instance's selected research interpreter, shared by document workers
    /// and explicitly declared package commands. Preserve its venv path.
    pub fn research_python(&self) -> Option<&std::path::Path> {
        self.pdf_renderer.get().map(|config| config.python.as_path())
    }

    pub fn bind_pdf_renderer(&self, config: PdfRendererConfig) -> Result<()> {
        self.bind_product_python(config)?;
        if self.policy().allows_backend("local") && self.research_environment.get().is_none() {
            let reference = self.register_research_python(self.pdf_renderer.get().unwrap())?;
            let _ = self.research_environment.set(reference);
        }
        self.refresh_research_python_view()?;
        self.refresh_software_view()?;
        Ok(())
    }

    pub fn read_pdf(&self, request: &PdfReadRequest) -> Result<PdfReadResult> {
        self.read_pdf_with_cancel(request, None, None, || false)
    }

    pub fn read_pdf_with_cancel(
        &self,
        request: &PdfReadRequest,
        run_id: Option<&str>,
        tool_call_id: Option<&str>,
        cancelled: impl Fn() -> bool,
    ) -> Result<PdfReadResult> {
        self.read_pdf_in_workspace_with_cancel(
            self.workspace(),
            request,
            run_id,
            tool_call_id,
            cancelled,
        )
    }

    /// The same supervised parser and receipts, scoped source/cache references.
    pub fn read_pdf_in_workspace_with_cancel(
        &self,
        workspace: &Workspace,
        request: &PdfReadRequest,
        run_id: Option<&str>,
        tool_call_id: Option<&str>,
        cancelled: impl Fn() -> bool,
    ) -> Result<PdfReadResult> {
        validate(request)?;
        let output = self.document_output(workspace, "pdf-previews")?;
        let source = request
            .path
            .as_deref()
            .map(|path| workspace.resolve_existing(path))
            .transpose()?;
        if let Some(path) = &source {
            storage::open_regular(path)?;
        }
        let mut input = json!({"output_dir":output,"start_page":request.start_page,"page_count":request.page_count,
            "dpi":request.dpi,"max_pixels":request.max_pixels,"max_edge":request.max_edge,"max_text_chars":request.max_text_chars,
            "max_png_bytes":request.max_png_bytes,"max_total_png_bytes":request.max_total_png_bytes,
            "timeout":request.timeout_ms as f64/1000.0,"expected_sha256":request.expected_sha256});
        if let Some(path) = source {
            input["source_path"] = json!(path);
        } else {
            input["source_id"] = json!(request.source_id);
        }
        let rendered = self.run_document_worker(
            ReadWorker {
                module: "pdf_document",
                input: input.clone(),
                output_directory: output.clone(),
                max_output: request.page_count * request.max_text_chars * 6 + 1024 * 1024,
                timeout_ms: request.timeout_ms,
                run_id,
                tool_call_id,
            },
            cancelled,
        )?;
        projection::project(
            workspace,
            &output,
            &rendered.execution_id,
            &rendered.value,
            &input,
        )
    }
}

fn validate(request: &PdfReadRequest) -> Result<()> {
    if request.path.is_some() == request.source_id.is_some() {
        return Err(invalid("provide exactly one of path or source_id"));
    }
    if let Some(id) = &request.source_id {
        if uuid::Uuid::parse_str(id)
            .map(|value| value.to_string() != *id)
            .unwrap_or(true)
        {
            return Err(invalid("invalid PDF source_id"));
        }
    }
    for (name, value, min, max) in [
        ("start_page", request.start_page, 1, 2147483647),
        ("page_count", request.page_count, 1, 16),
        ("dpi", request.dpi, 72, 600),
        ("max_pixels", request.max_pixels, 1, 64000000),
        ("max_edge", request.max_edge, 1, 16384),
        ("max_text_chars", request.max_text_chars, 1, 1000000),
        ("max_png_bytes", request.max_png_bytes, 128, 16777216),
        (
            "max_total_png_bytes",
            request.max_total_png_bytes,
            128,
            33554432,
        ),
        ("timeout_ms", request.timeout_ms, 1, 300000),
    ] {
        if !(min..=max).contains(&value) {
            return Err(invalid(&format!("{name} must be between {min} and {max}")));
        }
    }
    if request.expected_sha256.as_deref().is_some_and(|digest| {
        digest.len() != 64
            || !digest
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    }) {
        return Err(invalid(
            "expected_sha256 must be a lowercase SHA-256 digest",
        ));
    }
    Ok(())
}

fn invalid(message: &str) -> ExecutionError {
    std::io::Error::new(std::io::ErrorKind::InvalidInput, message).into()
}

fn failed(execution_id: &str, code: &str, message: &str) -> PdfReadResult {
    PdfReadResult {
        execution_id: execution_id.into(),
        status: code.into(),
        error: Some(ErrorInfo {
            code: code.into(),
            message: message.into(),
            ..Default::default()
        }),
        ..Default::default()
    }
}
