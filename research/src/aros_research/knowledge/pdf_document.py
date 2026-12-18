"""Selected PDF pages as immutable PNG files and bounded native text.

PDFium runs in a per-call child process, not in concurrent Host threads. This
module never creates ToolResult blocks, performs OCR, or calls a model.
"""
from __future__ import annotations

import argparse
import hashlib
import importlib
import importlib.metadata
import json
import math
import os
from pathlib import Path
import stat
import subprocess
import sys
import tempfile

from ._pdf_source import _signature
from ._storage import atomic_json, exclusive, identity
from ..worker_command import module_command

BUFFER_BYTES = 64 * 1024
READER_VERSION = "1"


def read_pdf_document(
    source_path: str | Path | None = None, output_dir: str | Path | None = None, *, source_id: str | None = None, start_page: int = 1,
    page_count: int = 4, dpi: int = 144, max_pixels: int = 4_000_000,
    max_edge: int = 2048, max_text_chars: int = 20_000,
    max_png_bytes: int = 4 * 1024**2, max_total_png_bytes: int = 12 * 1024**2, timeout: float = 60,
    expected_sha256: str | None = None,
) -> dict:
    """Read a 1-based page interval; return image paths, text and continuation.

    This synchronous library call (also a JSON CLI) belongs on a Host executor,
    not its HTTP event loop. Missing backends and failed pages remain explicit.
    """
    from ._pdf_source import validate_id
    if (source_path is None) == (source_id is None) or output_dir is None:
        raise ValueError("provide output_dir and exactly one of source_path or source_id")
    if source_id is not None:
        validate_id(source_id)
    limits = ((start_page, 1, sys.maxsize), (page_count, 1, 16), (dpi, 72, 600),
              (max_pixels, 1, 64_000_000), (max_edge, 1, 16384), (max_text_chars, 1, 1_000_000),
              (max_png_bytes, 1, 64 * 1024**2), (max_total_png_bytes, 1, 256 * 1024**2))
    if any(type(value) is not int or not low <= value <= high for value, low, high in limits):
        raise ValueError("invalid PDF page range or rendering/text limit")
    if not math.isfinite(timeout) or timeout <= 0:
        raise ValueError("PDF timeout must be positive and finite")
    if expected_sha256 is not None and (len(expected_sha256) != 64 or any(c not in "0123456789abcdef" for c in expected_sha256)):
        raise ValueError("expected_sha256 must be a lowercase SHA-256 digest")
    source_path = str(Path(source_path).absolute()) if source_path is not None else None
    output_dir = Path(output_dir).absolute()
    request = {"source_path": source_path, "source_id": source_id, "output_dir": str(output_dir),
               "start_page": start_page, "page_count": page_count, "dpi": dpi,
               "max_pixels": max_pixels, "max_edge": max_edge, "max_text_chars": max_text_chars,
               "max_png_bytes": max_png_bytes, "max_total_png_bytes": max_total_png_bytes,
               "expected_sha256": expected_sha256}
    result = _empty(request)
    try:
        output_dir.mkdir(parents=True, exist_ok=True)
        # Parent owns cleanup even when the native parser crashes or times out.
        with tempfile.TemporaryDirectory(prefix=".pdf-read-", dir=output_dir) as staging:
            request["staging"] = staging
            process = subprocess.run(
                module_command("aros_research.knowledge.pdf_document", "--worker"),
                input=json.dumps(request), capture_output=True, text=True, encoding="utf-8", timeout=timeout,
            )
        if process.returncode:
            return _failure(result, "parse_failed", "pdf_worker_failed")
        return json.loads(process.stdout)
    except subprocess.TimeoutExpired:
        return _failure(result, "parse_failed", "pdf_timeout")
    except (OSError, ValueError):
        return _failure(result, "read_failed", "pdf_read_failed")


def render_pdf_page(page, destination, *, dpi, max_pixels, max_edge=None):
    """Shared PDFium/Pillow rasterization for selected reads and local OCR."""
    width, height = page.get_size()
    if not all(math.isfinite(value) and value > 0 for value in (width, height)):
        raise ValueError("invalid PDF page dimensions")
    scale = min(dpi / 72, math.sqrt(max_pixels / (width * height)))
    if max_edge is not None:
        scale = min(scale, max_edge / max(width, height))
    # PDFium rounds dimensions up; account for that before allocating a bitmap.
    while True:
        pixel_width, pixel_height = math.ceil(width * scale), math.ceil(height * scale)
        ratio = min(1, math.sqrt(max_pixels / (pixel_width * pixel_height)))
        if max_edge is not None:
            ratio = min(ratio, max_edge / max(pixel_width, pixel_height))
        if ratio == 1:
            break
        scale *= ratio * 0.999999
    bitmap = image = None
    try:
        bitmap = page.render(scale=scale)
        image = bitmap.to_pil()
        image.save(destination, format="PNG")
        return {"dpi": round(72 * scale, 2), "width": image.width, "height": image.height,
                "resolution_limited": scale < dpi / 72}
    finally:
        if image is not None:
            image.close()
        if bitmap is not None:
            bitmap.close()


def _empty(request):
    return {"status": "pending", "source_reused": False, "source": {"id": request.get("source_id"), "name": Path(request["source_path"]).name if request["source_path"] else None,
            "path": request["source_path"], "original_path": request["source_path"], "media_type": "application/pdf",
            "sha256": None, "size_bytes": None}, "total_pages": None, "pages": [], "next_page": None,
            "reader": {"implementation": READER_VERSION, "backend": "pypdfium2", "packages": {}},
            "limits": {key: request[key] for key in ("dpi", "max_pixels", "max_edge", "max_text_chars", "max_png_bytes", "max_total_png_bytes")},
            "coverage": {"requested_start": request["start_page"], "requested_count": request["page_count"],
                         "returned_pages": [], "rendered_pages": [], "text_pages": [], "empty_text_pages": [],
                         "truncated_text_pages": [], "failed_pages": [], "requested_complete": False,
                         "document_complete": False, "text_layer_complete": False, "png_bytes": 0}}


def _failure(result, status, code):
    result["status"] = status
    result["error"] = {"code": code}
    return result


def _hash_file(path):
    digest, size = hashlib.sha256(), 0
    with Path(path).open("rb") as source:
        while chunk := source.read(BUFFER_BYTES):
            digest.update(chunk)
            size += len(chunk)
    return digest.hexdigest(), size


def _install_image(staged, output_dir, rendering, name):
    sha256, size = _hash_file(staged)
    target = Path(output_dir) / (sha256 + ".png")
    with staged.open("r+b") as source:
        os.fsync(source.fileno())
    with exclusive(Path(output_dir) / ".pdf-pages" / f"image-{sha256}.lock"):
        if target.exists() or target.is_symlink():
            if target.is_symlink() or not target.is_file() or _hash_file(target) != (sha256, size):
                raise FileExistsError("existing image does not match its content hash")
            staged.unlink()
        else:
            staged.replace(target)
        if os.name == "posix":
            descriptor = os.open(output_dir, os.O_RDONLY | os.O_DIRECTORY)
            try:
                os.fsync(descriptor)
            finally:
                os.close(descriptor)
    return {"path": str(target), "name": name, "media_type": "image/png", "sha256": sha256, "size_bytes": size, **rendering}


def _render_bounded(page, staged, request, budget):
    if budget <= 0:
        return None
    dpi = request["dpi"]
    for _ in range(4):
        rendering = render_pdf_page(page, staged, dpi=dpi, max_pixels=request["max_pixels"], max_edge=request["max_edge"])
        size = staged.stat().st_size
        rendering["resolution_limited"] |= dpi < request["dpi"]
        if size <= budget:
            return rendering
        dpi = max(0.01, rendering["dpi"] * min(0.8, math.sqrt(budget / size) * 0.9))
    return None


def _text(page, limit):
    textpage = page.get_textpage()
    try:
        count = textpage.count_chars()
        if count <= limit:
            text = textpage.get_text_bounded()
            method = "pdfium_text_bounded"
        else:
            text = textpage.get_text_range(index=0, count=limit)
            method = "pdfium_text_range"
        truncated = count > limit or len(text) > limit
        text = text[:limit]
        return text, "truncated" if truncated else "ready" if text.strip() else "no_text_layer", {
            "method": method, "native_characters": count, "returned_characters": len(text), "truncated": truncated,
            "note": "Native text only; large-page range extraction has PDFium UCS-2 limits" if count > limit else "Native text only; no OCR",
        }
    finally:
        textpage.close()


def _cached_page(path):
    try:
        metadata = json.loads(path.read_text(encoding="utf-8"))
        item = metadata["page"]
        image_stat = Path(item["image"]["path"]).lstat()
    except FileNotFoundError:
        return None
    if not stat.S_ISREG(image_stat.st_mode) or _signature(image_stat) != metadata["image_stat"]:
        item["image"] = None
        item["errors"] = [{"code": "image_conflict"}]
    return item


def _read_page(document, number, request, source, missing, budget):
    item = {"page_number": number, "image": None, "text": "", "text_status": "failed", "errors": []}
    page = None
    try:
        page = document[number - 1]
        try:
            item["text"], item["text_status"], item["text_coverage"] = _text(page, request["max_text_chars"])
        except Exception:
            item["errors"].append({"code": "text_layer_failed"})
        if "Pillow" in missing:
            item["errors"].append({"code": "dependency_missing", "dependency": "Pillow"})
        else:
            staged = Path(request["staging"]) / f"page-{number}.png"
            try:
                rendered = _render_bounded(page, staged, request, budget)
                if rendered is None:
                    item["errors"].append({"code": "png_budget_exceeded"})
                else:
                    name = f"{Path(source['name']).stem}-page-{number}.png"
                    item["image"] = _install_image(staged, request["output_dir"], rendered, name)
            except FileExistsError:
                item["errors"].append({"code": "image_conflict"})
            except Exception:
                item["errors"].append({"code": "page_render_failed"})
    except Exception:
        item["errors"].append({"code": "page_open_failed"})
    finally:
        if page is not None:
            page.close()
    return item


def _read_worker(request):
    from ._pdf_source import SourceConflict, prepare_source
    result = _empty(request)
    try:
        result["source"], result["source_reused"] = prepare_source(request)
    except SourceConflict as error:
        return _failure(result, "source_conflict", str(error))
    except (ValueError, KeyError):
        return _failure(result, "source_conflict", "source_manifest_conflict")
    except OSError:
        return _failure(result, "read_failed", "source_unavailable")
    if request["expected_sha256"] is not None and result["source"]["sha256"] != request["expected_sha256"]:
        return _failure(result, "source_conflict", "source_hash_mismatch")
    missing = []
    modules = {}
    for package, module in (("pypdfium2", "pypdfium2"), ("Pillow", "PIL.Image")):
        try:
            modules[package] = importlib.import_module(module)
            result["reader"]["packages"][package] = importlib.metadata.version(package)
        except (ImportError, OSError, importlib.metadata.PackageNotFoundError):
            missing.append(package)
    if missing:
        result["missing_dependencies"] = missing
    if "pypdfium2" in missing:
        return _failure(result, "dependency_missing", "pdfium_unavailable")
    try:
        document = modules["pypdfium2"].PdfDocument(result["source"]["path"])
    except Exception:
        return _failure(result, "parse_failed", "pdf_open_failed")
    try:
        total = result["total_pages"] = len(document)
        png_bytes = 0
        start, stop = request["start_page"], min(total + 1, request["start_page"] + request["page_count"])
        if start > total:
            return _failure(result, "page_out_of_range", "page_out_of_range")
        result["next_page"] = stop if stop <= total else None
        directory = Path(request["output_dir"]) / ".pdf-pages"
        directory.mkdir(exist_ok=True)
        profile = {key: request[key] for key in ("dpi", "max_pixels", "max_edge", "max_text_chars")}
        for number in range(start, stop):
            # Rendering depends on this page's remaining budget, not just the request's total.
            budget = min(request["max_png_bytes"], request["max_total_png_bytes"] - png_bytes)
            key = identity([result["source"]["id"], result["source"]["sha256"], number,
                            result["reader"], profile, budget])
            path = directory / f"{key}.json"
            with exclusive(directory / f"{key}.lock"):
                item = _cached_page(path)
                if item is None:
                    item = _read_page(document, number, request, result["source"], missing, budget)
                    if item["image"] and not item["errors"]:
                        atomic_json(path, {"page": item, "image_stat": _signature(Path(item["image"]["path"]).lstat())})
            if item["image"]:
                png_bytes += item["image"]["size_bytes"]
            item["status"] = "ready" if item["image"] and item["text_status"] == "ready" and not item["errors"] else "partial" if item["image"] or item["text"] else "failed"
            result["pages"].append(item)
    finally:
        document.close()
    try:
        # Detect edits during rendering using metadata only, never a full rehash.
        prepare_source({**request, "source_id": result["source"]["id"]})
    except (SourceConflict, OSError, ValueError, KeyError):
        result["pages"] = []
        result["next_page"] = None
        return _failure(result, "source_conflict", "snapshot_changed")
    coverage = result["coverage"]
    coverage["png_bytes"] = png_bytes
    for item in result["pages"]:
        number = item["page_number"]
        coverage["returned_pages"].append(number)
        if item["image"]:
            coverage["rendered_pages"].append(number)
        if item["text"].strip():
            coverage["text_pages"].append(number)
        if item["text_status"] == "no_text_layer":
            coverage["empty_text_pages"].append(number)
        if item["text_status"] == "truncated":
            coverage["truncated_text_pages"].append(number)
        if item["errors"]:
            coverage["failed_pages"].append(number)
    coverage["requested_complete"] = len(coverage["rendered_pages"]) == stop - start
    coverage["document_complete"] = coverage["requested_complete"] and start == 1 and result["next_page"] is None
    coverage["text_layer_complete"] = all(item["text_status"] == "ready" for item in result["pages"])
    result["status"] = "ready" if all(item["status"] == "ready" for item in result["pages"]) else "partial" if any(item["image"] or item["text"] for item in result["pages"]) else "dependency_missing" if missing else "parse_failed"
    return result


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description="Read selected PDF pages as PNG references and text")
    parser.add_argument("--request-file", type=Path, help="Private JSON request file instead of stdin")
    parser.add_argument("--worker", action="store_true", help=argparse.SUPPRESS)
    args = parser.parse_args()
    try:
        if args.request_file is not None:
            with args.request_file.open(encoding="utf-8") as source:
                request = json.load(source)
        else:
            request = json.load(sys.stdin)
    except (OSError, ValueError):
        json.dump({"status": "invalid_request", "error": {"code": "invalid_pdf_request"}}, sys.stdout)
        raise SystemExit(0)
    if args.worker:
        response = _read_worker(request)
    else:
        try:
            response = read_pdf_document(**request)
        except (TypeError, ValueError):
            response = {"status": "invalid_request", "error": {"code": "invalid_pdf_request"}}
    json.dump(response, sys.stdout, ensure_ascii=True)
