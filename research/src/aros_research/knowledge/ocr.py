"""Optional local PDFium rendering and Tesseract OCR. No network or model API."""
from __future__ import annotations

from dataclasses import asdict, dataclass
import importlib.metadata
import io
import math
import re
import shutil
import subprocess


@dataclass(frozen=True)
class OCRConfig:
    mode: str = "auto"
    language: str = "eng"
    dpi: int = 200
    page_timeout: float = 20
    max_pixels: int = 16_000_000

    def __post_init__(self):
        if self.mode not in {"off", "auto", "force"}:
            raise ValueError("OCR mode must be off, auto or force")
        if not re.fullmatch(r"[A-Za-z0-9_]+(?:\+[A-Za-z0-9_]+)*", self.language):
            raise ValueError("OCR language must name installed Tesseract language packs")
        if not 72 <= self.dpi <= 600 or not math.isfinite(self.page_timeout) or self.page_timeout <= 0 or self.max_pixels <= 0:
            raise ValueError("Invalid OCR DPI, timeout or pixel limit")


def describe(config: OCRConfig):
    from .pdf_document import READER_VERSION
    versions, missing = {}, []
    for package in ("pypdfium2", "Pillow"):
        try:
            versions[package] = importlib.metadata.version(package)
        except importlib.metadata.PackageNotFoundError:
            versions[package] = None
            missing.append(package)
    binary = shutil.which("tesseract")
    engine, languages = None, []
    if binary is None:
        missing.append("tesseract")
    else:
        try:
            version = subprocess.run([binary, "--version"], capture_output=True, text=True, timeout=5, check=True)
            engine = version.stdout.splitlines()[0]
            installed = subprocess.run([binary, "--list-langs"], capture_output=True, text=True, timeout=5, check=True)
            languages = [line.strip() for line in installed.stdout.splitlines() if re.fullmatch(r"[\w/]+", line.strip())]
            missing.extend("tesseract-language:" + language for language in config.language.split("+") if language not in languages)
        except (OSError, subprocess.SubprocessError, IndexError):
            missing.append("tesseract-runtime")
    return {"backend": "tesseract", "renderer": "pypdfium2", "renderer_implementation": READER_VERSION, "settings": asdict(config),
            "packages": versions, "engine_version": engine, "missing": missing,
            "available": not missing}


class OCRFailure(RuntimeError):
    def __init__(self, code):
        super().__init__(code)
        self.code = code


class PDFOCR:
    def __init__(self, path, settings):
        import pypdfium2
        self.config = OCRConfig(**settings)
        self.document = pypdfium2.PdfDocument(str(path))

    def close(self):
        self.document.close()

    def page(self, number, *, timeout):
        from .pdf_document import render_pdf_page
        page = self.document[number]
        try:
            with io.BytesIO() as source:
                rendering = render_pdf_page(page, source, dpi=self.config.dpi, max_pixels=self.config.max_pixels)
                try:
                    result = subprocess.run(["tesseract", "stdin", "stdout", "-l", self.config.language,
                                             "--dpi", str(max(1, round(rendering["dpi"])))],
                        input=source.getvalue(), capture_output=True,
                        timeout=min(timeout, self.config.page_timeout))
                except subprocess.TimeoutExpired as error:
                    raise OCRFailure("ocr_timeout") from error
                except OSError as error:
                    raise OCRFailure("ocr_dependency_unavailable") from error
                if result.returncode:
                    raise OCRFailure("ocr_backend_failed")
                return result.stdout.decode("utf-8", errors="replace"), rendering
        finally:
            page.close()
