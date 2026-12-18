use crate::{storage, Result, Workspace};
use aros_protocol::{AssetRef, ErrorInfo, PdfPage, PdfReadResult};
use base64::Engine;
use serde_json::{json, Value};
use std::{collections::BTreeMap, io::Read, path::Path};

pub(super) fn project(
    workspace: &Workspace,
    output: &Path,
    execution_id: &str,
    value: &Value,
    request: &Value,
) -> Result<PdfReadResult> {
    let mut result = PdfReadResult {
        execution_id: execution_id.into(),
        status: value["status"].as_str().unwrap_or("renderer_failed").into(),
        source_id: value["source"]["id"].as_str().map(str::to_owned),
        source_reused: value["source_reused"].as_bool().unwrap_or(false),
        total_pages: value["total_pages"].as_u64(),
        next_page: value["next_page"].as_u64(),
        coverage: object(&value["coverage"]),
        reader: object(&value["reader"]),
        missing_dependencies: value["missing_dependencies"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect(),
        error: value.get("error").filter(|v| !v.is_null()).map(error),
        ..Default::default()
    };
    if let Some(id) = &result.source_id {
        // A source-hash conflict can report observed bytes before a snapshot
        // was installed. Do not advertise that uninstalled ID for pagination.
        let expected = output.join(".pdf-sources").join(format!("{id}.pdf"));
        if value["source"]["path"].as_str().map(Path::new) != Some(expected.as_path()) {
            result.source_id = None;
        }
    }
    if let Some(original) = value["source"]["original_path"].as_str() {
        let relative = Path::new(original)
            .strip_prefix(workspace.root())
            .map_err(|_| super::invalid("PDF source does not belong to this workspace"))?;
        let relative = crate::filesystem::checked_relative(&relative.to_string_lossy())?;
        let path = relative.to_string_lossy().replace('\\', "/");
        if let Some(digest) = value["source"]["sha256"].as_str() {
            result.original = Some(AssetRef {
                asset_id: format!("workspace:{digest}"),
                uri: crate::workspace_uri(&path),
                media_type: "application/pdf".into(),
                sha256: Some(digest.into()),
                size_bytes: value["source"]["size_bytes"].as_u64(),
            });
        }
        result.path = Some(path);
    }
    let source_pages = value["pages"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    if source_pages.len() as u64 > request["page_count"].as_u64().unwrap() {
        return Ok(super::failed(
            execution_id,
            "renderer_failed",
            "PDF renderer returned more pages than requested",
        ));
    }
    let mut remaining = request["max_total_png_bytes"].as_u64().unwrap();
    for item in source_pages {
        let number = item["page_number"]
            .as_u64()
            .ok_or_else(|| super::invalid("PDF renderer omitted page_number"))?;
        let mut page = PdfPage {
            page_number: number,
            name: item["image"]["name"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| format!("page-{number}.png")),
            status: item["status"].as_str().unwrap_or("failed").into(),
            text: item["text"].as_str().unwrap_or("").into(),
            text_status: item["text_status"].as_str().unwrap_or("failed").into(),
            text_coverage: object(&item["text_coverage"]),
            errors: item["errors"]
                .as_array()
                .into_iter()
                .flatten()
                .map(error)
                .collect(),
            ..Default::default()
        };
        if !item["image"].is_null() {
            let limit = request["max_png_bytes"].as_u64().unwrap().min(remaining);
            match image(output, &item["image"], limit, request) {
                Ok(asset) => {
                    remaining -= asset.size_bytes.unwrap();
                    page.image = Some(asset);
                    page.width = item["image"]["width"].as_u64();
                    page.height = item["image"]["height"].as_u64();
                    page.dpi = item["image"]["dpi"].as_f64();
                }
                Err(_) => {
                    page.errors.push(ErrorInfo {code:"invalid_page_asset".into(),message:"Rendered image exceeded the selected limits, changed, or was unavailable".into(),..Default::default()});
                    page.status = if page.text.is_empty() {
                        "failed"
                    } else {
                        "partial"
                    }
                    .into();
                    result.status = "partial".into();
                    result
                        .coverage
                        .insert("requested_complete".into(), json!(false));
                    result
                        .coverage
                        .insert("document_complete".into(), json!(false));
                    if let Some(Value::Array(pages)) = result.coverage.get_mut("rendered_pages") {
                        pages.retain(|page| page.as_u64() != Some(number));
                    }
                    let failed = result
                        .coverage
                        .entry("failed_pages".into())
                        .or_insert_with(|| json!([]));
                    if let Some(pages) = failed.as_array_mut() {
                        if !pages.contains(&json!(number)) {
                            pages.push(json!(number));
                        }
                    }
                }
            }
        }
        result.pages.push(page);
    }
    Ok(result)
}

fn image(output: &Path, value: &Value, limit: u64, request: &Value) -> Result<AssetRef> {
    let path = Path::new(
        value["path"]
            .as_str()
            .ok_or_else(|| super::invalid("missing PDF image path"))?,
    )
    .canonicalize()?;
    if !path.starts_with(output) {
        return Err(super::invalid(
            "PDF page is outside its renderer output directory",
        ));
    }
    let file = storage::open_regular(&path)?;
    if file.metadata()?.len() > limit {
        return Err(super::invalid("PDF page exceeds image byte limit"));
    }
    let mut data = Vec::new();
    file.take(limit + 1).read_to_end(&mut data)?;
    if data.len() as u64 > limit || value["size_bytes"].as_u64() != Some(data.len() as u64) {
        return Err(super::invalid("PDF page size changed"));
    }
    if data.len() < 24 || &data[..8] != b"\x89PNG\r\n\x1a\n" || &data[12..16] != b"IHDR" {
        return Err(super::invalid("PDF page is not a PNG"));
    }
    let width = u32::from_be_bytes(data[16..20].try_into().unwrap()) as u64;
    let height = u32::from_be_bytes(data[20..24].try_into().unwrap()) as u64;
    if width == 0
        || height == 0
        || width * height > request["max_pixels"].as_u64().unwrap()
        || width.max(height) > request["max_edge"].as_u64().unwrap()
        || value["width"].as_u64() != Some(width)
        || value["height"].as_u64() != Some(height)
    {
        return Err(super::invalid(
            "PDF page dimensions exceed requested limits",
        ));
    }
    let digest = storage::sha256(&data);
    if value["sha256"].as_str() != Some(&digest) {
        return Err(super::invalid("PDF page digest changed"));
    }
    Ok(AssetRef {
        asset_id: format!("pdf-page:{digest}"),
        uri: format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&data)
        ),
        media_type: "image/png".into(),
        sha256: Some(digest),
        size_bytes: Some(data.len() as u64),
    })
}

fn object(value: &Value) -> BTreeMap<String, Value> {
    value
        .as_object()
        .map(|v| v.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default()
}
fn error(value: &Value) -> ErrorInfo {
    let code = value["code"].as_str().unwrap_or("pdf_read_failed");
    ErrorInfo {
        code: code.into(),
        message: value["message"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| code.replace('_', " ")),
        details: object(value),
        ..Default::default()
    }
}
