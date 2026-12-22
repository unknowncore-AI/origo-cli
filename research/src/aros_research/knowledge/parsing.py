"""Deterministic text views from mature parsers, with explicit coverage.

The subprocess entry is a single local conversion, not an Agent/provider loop.
"""
from __future__ import annotations

import base64
import codecs
from dataclasses import asdict
from email.message import Message
import hashlib
import importlib.metadata
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import time
import zipfile

from ._storage import identity
from .download import AcquisitionLimits
from .parse_result import normalize_result
from ..worker_command import module_command


PARSER_VERSION = "2"
DEPENDENCIES = {"html": "beautifulsoup4", "pdf": "pypdf", "docx": "python-docx",
                "xlsx": "openpyxl", "pptx": "python-pptx", "epub": "EbookLib", "wikipedia": "beautifulsoup4"}
MIME_FORMATS = {"application/pdf": "pdf", "text/html": "html", "application/xhtml+xml": "html",
                "application/vnd.openxmlformats-officedocument.wordprocessingml.document": "docx",
                "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet": "xlsx",
                "application/vnd.openxmlformats-officedocument.presentationml.presentation": "pptx",
                "application/epub+zip": "epub", "application/vnd.aros.wikipedia+json": "wikipedia",
                "application/vnd.aros.wikidata+json": "wikidata"}
TEXT_SUFFIXES = {
    ".txt", ".md", ".markdown", ".rst", ".tex", ".bib", ".ris", ".enw", ".log",
    ".csv", ".tsv", ".json", ".jsonl", ".ndjson", ".geojson", ".ipynb", ".xml",
    ".yaml", ".yml", ".toml", ".ini", ".cfg", ".sql", ".graphql", ".proto",
    ".py", ".pyi", ".rs", ".js", ".jsx", ".mjs", ".cjs", ".ts", ".tsx",
    ".c", ".h", ".cc", ".hh", ".cpp", ".hpp", ".cxx", ".hxx", ".cu", ".cuh",
    ".java", ".kt", ".kts", ".scala", ".go", ".swift", ".cs", ".fs", ".fsx",
    ".r", ".rmd", ".jl", ".m", ".f", ".for", ".f90", ".f95", ".f03", ".f08",
    ".sh", ".bash", ".zsh", ".fish", ".ps1", ".bat", ".cmd", ".rb", ".pl", ".lua",
    ".css", ".scss", ".less", ".vue", ".svelte", ".lean", ".agda", ".v", ".sv",
    ".vhd", ".vhdl", ".sp", ".cir", ".spice", ".qasm", ".cif", ".pdb", ".xyz",
}
TEXT_NAMES = {"makefile", "dockerfile", "cmakelists.txt", "license", "licence", "readme", ".gitignore", ".gitattributes"}
TEXT_MIMES = {"application/json", "application/xml", "application/javascript", "application/typescript",
              "application/sql", "application/yaml", "application/toml", "application/x-ndjson"}


class InvalidParseCursor(ValueError):
    pass


class _SourceReadError(Exception):
    def __init__(self, detail):
        self.detail = detail


def validate_cursor(cursor):
    if (not isinstance(cursor, dict) or set(cursor) != {"unit", "character", "source_sha256", "parser_fingerprint"}
            or any(type(cursor[name]) is not int or cursor[name] < 0 for name in ("unit", "character"))
            or any(not isinstance(cursor[name], str) or len(cursor[name]) != 64
                   or any(char not in "0123456789abcdef" for char in cursor[name])
                   for name in ("source_sha256", "parser_fingerprint"))):
        raise ValueError("parse_cursor must be a retained original-source parsing cursor")
    return dict(cursor)


def continuation_source(ref, report, *, media_type=None):
    """A callable source using the selected parser, not the original's MIME guess."""
    cursor, parser = report.get("next_parse_cursor"), report.get("parser")
    if not ref or not cursor or not isinstance(parser, dict):
        return None
    source = {"ref": dict(ref), "parse_cursor": dict(cursor)}
    if parser.get("media_type") and parser["media_type"] != media_type:
        source["media_type"] = parser["media_type"]
    if parser.get("format") == "pdf":
        source["ocr"] = (parser.get("ocr") or {}).get("settings", {}).get("mode", "off")
    return source


def descriptor(path: Path, filename: str, media_type: str, limits: AcquisitionLimits, ocr_config=None,
               *, cursor=None, source_sha256=None):
    mime = media_type.split(";", 1)[0].strip().lower()
    suffix = Path(filename).suffix.lower()
    with path.open("rb") as source:
        prefix = source.read(512).lstrip()
    if prefix.startswith(b"%PDF-"):
        format = "pdf"
    elif prefix.lower().startswith((b"<!doctype html", b"<html")):
        format = "html"
    else:
        format = MIME_FORMATS.get(mime) or {".html": "html", ".htm": "html", ".pdf": "pdf",
                                          ".docx": "docx", ".xlsx": "xlsx", ".pptx": "pptx", ".epub": "epub"}.get(suffix)
        if format is None:
            format = "text" if (mime.startswith("text/") or suffix in TEXT_SUFFIXES or
                                Path(filename).name.lower() in TEXT_NAMES or mime in TEXT_MIMES or
                                mime.endswith(("+json", "+xml"))) else "unsupported"
    package = DEPENDENCIES.get(format)
    try:
        version = importlib.metadata.version(package) if package else None
    except importlib.metadata.PackageNotFoundError:
        version = None
    details = {"format": format, "implementation": {"html": "6", "pdf": "3", "xlsx": "3"}.get(format, PARSER_VERSION),
               "package": package, "package_version": version, "media_type": media_type,
               "max_chars": limits.max_chars, "max_units": limits.max_units, "source_ranges": 1}
    if format == "epub":
        details["implementation"] = "epub-1"
        try:
            details["html_package_version"] = importlib.metadata.version("beautifulsoup4")
        except importlib.metadata.PackageNotFoundError:
            details["html_package_version"] = None
    if format in {"wikipedia", "wikidata"}:
        details["implementation"] = "wikidata-2" if format == "wikidata" else "wikimedia-1"
    if format == "pdf" and ocr_config is not None and ocr_config.mode != "off":
        from .ocr import describe
        details["ocr"] = describe(ocr_config)
    profile = identity({name: value for name, value in details.items() if name not in {"max_chars", "max_units"}})
    if cursor is not None:
        cursor = validate_cursor(cursor)
        # Existing windows retain the text and metadata profile they started with.
        versions = {"html": ("3", "4", "5"), "wikidata": ("wikimedia-1",), "xlsx": ("2",)}
        for implementation in versions.get(format, ()):
            legacy = {**details, "implementation": implementation}
            legacy_profile = identity({name: value for name, value in legacy.items()
                                       if name not in {"max_chars", "max_units"}})
            if cursor["parser_fingerprint"] == legacy_profile:
                details, profile = legacy, legacy_profile
                break
    if source_sha256 is None:
        with path.open("rb") as source:
            source_sha256 = hashlib.file_digest(source, "sha256").hexdigest()
    if cursor is not None:
        if cursor["source_sha256"] != source_sha256 or cursor["parser_fingerprint"] != profile:
            raise ValueError("parse_cursor belongs to different original bytes or a different parser profile")
        details["start"] = {name: cursor[name] for name in ("unit", "character")}
    return {**details, "fingerprint": identity(details), "profile_fingerprint": profile, "source_sha256": source_sha256}


class _Text:
    def __init__(self, limits, start=None):
        self.limit = limits.max_chars
        self.unit_limit = limits.max_units
        self.parts, self.units = [], []
        self.length = self.seen = self.empty = 0
        self.truncated = False
        self.start = start or {"unit": 0, "character": 0}
        self.end = dict(self.start)
        self.next_position = None

    def stop(self, unit, character=0):
        self.truncated = True
        self.next_position = {"unit": unit, "character": character}
        return False

    def add(self, text, locator, *, trim=True):
        number = self.seen
        self.seen += 1
        if number < self.start["unit"]:
            return True
        character = self.start["character"] if number == self.start["unit"] else 0
        if len(self.units) >= self.unit_limit:
            return self.stop(number, character)
        if trim or text.isspace():
            text = text.strip()
        if character > len(text):
            raise InvalidParseCursor("Parsing cursor exceeds its source unit")
        return self.append(text[character:], locator, number, character)

    def append(self, text, locator, number, character):
        if not text:
            self.empty += 1
        separator = "\n\n" if self.parts else ""
        remaining = self.limit - self.length - len(separator)
        if remaining <= 0:
            return self.stop(number, character)
        retained = text[:remaining]
        start = self.length + len(separator)
        self.parts.append(separator + retained)
        self.length = start + len(retained)
        self.units.append({"locator": locator, "start": start, "end": self.length,
                           "source_unit": number, "source_start": character, "source_end": character + len(retained)})
        self.end = {"unit": number, "character": character + len(retained)}
        if len(retained) != len(text):
            return self.stop(**self.end)
        self.end = {"unit": number + 1, "character": 0}
        return True

    def result(self, parser, *, title=None, expected=None, note=None):
        text = "".join(self.parts)
        truncated = self.truncated or (expected is not None and self.seen < expected)
        partial = truncated or any(self.start.values())
        cursor = ({**self.next_position, "source_sha256": parser["source_sha256"],
                   "parser_fingerprint": parser["profile_fingerprint"]} if self.next_position is not None else None)
        result = {"status": "partial" if partial and text.strip() else "ready" if text.strip() else "empty",
                "text": text, "title": title, "parser": parser, "units": self.units, "next_parse_cursor": cursor,
                "coverage": {"expected_units": expected, "extracted_units": len(self.units),
                             "empty_units": self.empty, "truncated": truncated, "characters": len(text),
                             "source_range": {"start": self.start, "end": self.end}, "source_exhausted": not truncated,
                             "note": note}}
        if any(self.start.values()) and self.start["unit"] >= self.seen:
            result.update(status="parse_failed", error={"code": "invalid_parse_cursor", "message": "Parsing cursor exceeds source units"})
            result["coverage"]["source_exhausted"] = False
        return result


def text_checkpoint(parser, state):
    """Only an owner-retained receipt can accelerate this exact source position."""
    cursor = {**parser.get("start", {"unit": 0, "character": 0}),
              "source_sha256": parser["source_sha256"], "parser_fingerprint": parser["profile_fingerprint"]}
    return state if parser["format"] == "text" and state and state.get("cursor") == cursor else None


def _decoder_state(decoder):
    pending, flags = decoder.getstate()
    return [base64.b64encode(pending).decode("ascii"), flags]


def _text_window(parser, view, state, read):
    decoder = codecs.getincrementaldecoder(state["encoding"])(errors="strict")
    decoder.setstate((base64.b64decode(state["decoder"][0], validate=True), state["decoder"][1]))
    start = view.start["character"]
    wanted = min(view.limit + 1, state["end"] - start)
    buffer, offset = state["pending"], state["offset"]
    while len(buffer) < wanted:
        block = read(offset, min(65536, max(4096, wanted - len(buffer))))
        offset += len(block)
        buffer += decoder.decode(block, final=not block)
        if not block:
            if len(buffer) < wanted:
                raise ValueError("Retained text ended before its verified source range")
            break
    view.seen = 1
    view.append(buffer[:wanted], "document", 0, start)
    result = view.result(parser, expected=1)
    if result["next_parse_cursor"] is not None:
        result["_text_state"] = {**state, "cursor": result["next_parse_cursor"], "offset": offset,
                                 "decoder": _decoder_state(decoder), "pending": buffer[view.limit:]}
    return result


def _text_file(path, parser, view, text_state=None, text_source=None):
    state = text_checkpoint(parser, text_state)
    if text_source is not None:
        if state is None:
            raise ValueError("Retained range reading requires a matching text checkpoint")
        from .client import UniverseClient, UniverseError
        from ..storage import StorageConfig
        options = dict(text_source["client"])
        if options.get("storage") is not None:
            options["storage"] = StorageConfig(**options["storage"])
        universe = UniverseClient(**options)

        def read(offset, limit):
            try:
                page = universe.read(text_source["ref"], offset=offset, limit=limit)
                block = base64.b64decode(page["data_base64"], validate=True)
                if (page["object"]["ref"] != text_source["ref"] or page["object"]["sha256"] != parser["source_sha256"]
                        or page["total_bytes"] != state["size_bytes"] or len(block) != min(limit, state["size_bytes"] - offset)):
                    raise UniverseError("integrity", "Retained text range differs from its original source")
                return block
            except (UniverseError, OSError, subprocess.TimeoutExpired) as error:
                raise _SourceReadError({"code": getattr(error, "code", type(error).__name__), "message": str(error)[:1000]}) from error

        return _text_window(parser, view, state, read)
    if state is not None:
        with path.open("rb") as source:
            source.seek(state["offset"])
            return _text_window(parser, view, state, lambda offset, limit: source.read(limit))

    # Validate the whole original once, including invalid/trailing text. Keep a
    # decoder checkpoint and bounded lookahead, not an index of source positions.
    header = Message()
    header["Content-Type"] = parser["media_type"]
    encoding = header.get_content_charset()
    start, stop = view.start["character"], view.start["character"] + view.limit + 1
    parts, position, end = [], 0, 0
    checkpoint, offset = None, 0
    with path.open("rb") as source:
        if source.read(2) in {b"\xff\xfe", b"\xfe\xff"}:
            encoding = "utf-16"
        source.seek(0)
        encoding = encoding or "utf-8-sig"
        decoder = codecs.getincrementaldecoder(encoding)(errors="strict")
        while True:
            block = source.read(65536 if checkpoint else min(65536, max(1, stop - position)))
            offset += len(block)
            chunk = decoder.decode(block, final=not block)
            if position == 0:
                chunk = chunk.lstrip()
            trimmed = len(chunk.rstrip())
            if trimmed:
                end = position + trimmed
            if checkpoint is None and position <= stop - 1 <= position + len(chunk):
                checkpoint = {"offset": offset, "decoder": _decoder_state(decoder), "pending": chunk[stop - 1 - position:]}
            if position < stop and position + len(chunk) > start:
                parts.append(chunk[max(0, start - position):stop - position])
            position += len(chunk)
            if not block:
                break
    view.seen = 1
    if view.start["unit"] == 0:
        if start > end:
            raise InvalidParseCursor("Parsing cursor exceeds its source unit")
        selected = "".join(parts)[:end - start]
        view.append(selected, "document", 0, start)
    result = view.result(parser, expected=1)
    if result["next_parse_cursor"] is not None:
        result["_text_state"] = {**checkpoint, "cursor": result["next_parse_cursor"], "encoding": encoding,
                                 "end": end, "size_bytes": offset}
    return result


def _pdf(path, parser, limits, view):
    from pypdf import PdfReader
    from .ocr import OCRFailure, PDFOCR
    reader = PdfReader(path)
    if reader.is_encrypted and not reader.decrypt(""):
        raise ValueError("Encrypted PDF requires a password")
    count = len(reader.pages)
    options = parser.get("ocr")
    required, recognized, issues = [], [], []
    backend = None
    deadline = time.monotonic() + limits.parse_timeout
    try:
        for number in range(count):
            if number < view.start["unit"]:
                view.seen += 1
                continue
            if len(view.units) >= view.unit_limit:
                view.stop(number)
                break
            native_error = None
            try:
                text = reader.pages[number].extract_text() or ""
            except Exception:
                text, native_error = "", "text_layer_failed"
            method, rendering = "text_layer", None
            if options and (options["settings"]["mode"] == "force" or not text.strip()):
                required.append(number + 1)
                if not options["available"]:
                    issues.append({"page": number + 1, "code": "dependency_missing"})
                elif time.monotonic() >= deadline:
                    issues.append({"page": number + 1, "code": "ocr_timeout"})
                else:
                    try:
                        if backend is None:
                            backend = PDFOCR(path, options["settings"])
                        ocr_text, rendering = backend.page(number, timeout=deadline - time.monotonic())
                        if ocr_text.strip():
                            text, method = ocr_text, "tesseract"
                            recognized.append(number + 1)
                        else:
                            issues.append({"page": number + 1, "code": "ocr_empty"})
                    except OCRFailure as error:
                        issues.append({"page": number + 1, "code": error.code})
                    except (ImportError, OSError):
                        issues.append({"page": number + 1, "code": "dependency_missing"})
                    except Exception:
                        issues.append({"page": number + 1, "code": "ocr_backend_failed"})
            elif native_error:
                issues.append({"page": number + 1, "code": native_error})
            before = len(view.units)
            keep_going = view.add(text, f"page:{number + 1}")
            if len(view.units) > before:
                view.units[-1]["method"] = method
                if rendering:
                    view.units[-1]["rendering"] = rendering
            if not keep_going:
                break
    finally:
        if backend is not None:
            backend.close()
    result = view.result(parser, title=reader.metadata.title if reader.metadata else None, expected=count,
        note="Extracted PDF text; OCR is approximate and does not establish faithful equations, tables or figures")
    from .material_identity import front_identifiers
    first = view.units[0] if view.units and view.start == {"unit": 0, "character": 0} else {"start": 0, "end": 0}
    result["document"] = {"title": result["title"],
        "identifiers": front_identifiers(result["text"][first["start"]:first["end"]]),
        "links": [], "identity_basis": "source_declared", "content_extent": "pdf_document"}
    if options:
        ocr_status = "not_needed" if not required else "completed" if not issues else "partial" if recognized else "dependency_missing" if any(issue["code"] == "dependency_missing" for issue in issues) else "failed"
        result["ocr"] = {"status": ocr_status, "required_pages": required, "recognized_pages": recognized, "issues": issues}
        if issues:
            result["status"] = "partial" if result["text"].strip() else "dependency_missing" if ocr_status == "dependency_missing" else "empty" if all(issue["code"] == "ocr_empty" for issue in issues) else "parse_failed"
    if (view.empty or issues) and result["status"] == "ready":
        result["status"] = "partial"
    return result


def parse_file(path: Path, parser: dict, limits: AcquisitionLimits, *, text_state=None, text_source=None, cache_dir=None):
    return normalize_result(_parse_file(path, parser, limits, text_state=text_state,
                                       text_source=text_source, cache_dir=cache_dir))


def _parse_file(path: Path, parser: dict, limits: AcquisitionLimits, *, text_state=None, text_source=None, cache_dir=None):
    """Return missing/failed/empty distinctly; none of these is parsed success."""
    view = _Text(limits, parser.get("start"))
    format = parser["format"]
    try:
        if format in {"docx", "xlsx", "pptx", "epub"}:
            with zipfile.ZipFile(path) as archive:
                if limits.max_bytes is not None and sum(info.file_size for info in archive.infolist()) > limits.max_bytes * 4:
                    raise ValueError("Document archive expansion exceeds the parser limit")
        if format == "text":
            return _text_file(path, parser, view, text_state, text_source)
        if format in {"wikipedia", "wikidata"}:
            from .wikimedia import parse_file as parse_wikimedia
            return parse_wikimedia(path, parser, limits, view)
        if format == "html":
            from bs4 import BeautifulSoup
            from .material_identity import html_document
            header = Message()
            header["Content-Type"] = parser["media_type"]
            soup = BeautifulSoup(path.read_bytes(), "html.parser", from_encoding=header.get_content_charset())
            title = soup.title.get_text(" ", strip=True) if soup.title else None
            for node in soup.select("script, style, noscript, template, nav, footer, [hidden], [aria-hidden='true']"):
                node.decompose()
            body = soup.find("main") or soup.find("article")
            if body is None and parser["implementation"] == "6":
                body = soup.select_one("[role~='main'], [itemprop~='articleBody'], #main")
            body = body or soup.body or soup
            view.add(body.get_text("\n", strip=True), "body")
            result = view.result(parser, title=title, expected=1,
                                 note="Static HTML body; scripts are not executed")
            result["document"] = html_document(soup, body, limits,
                include_base=parser["implementation"] in {"4", "5", "6"}, include_pdf_links=parser["implementation"] in {"5", "6"})
            if soup.contains_replacement_characters:
                result["status"] = "partial"
                result["coverage"]["note"] += "; undecodable characters were replaced"
            return result
        if format == "pdf":
            return _pdf(path, parser, limits, view)
        if format == "docx":
            from docx import Document
            from docx.table import Table
            document = Document(path)
            for number, block in enumerate(document.iter_inner_content(), 1):
                if number - 1 < view.start["unit"]:
                    view.seen += 1
                    continue
                text = "\n".join("\t".join(cell.text for cell in row.cells) for row in block.rows) if isinstance(block, Table) else block.text
                if not view.add(text, f"block:{number}"):
                    break
            return view.result(parser, title=document.core_properties.title or None,
                               note="Document paragraphs and tables; embedded images are retained in the original")
        if format == "xlsx":
            from ._xlsx import parse
            return parse(path, parser, view, cache_dir)
        if format == "pptx":
            from pptx import Presentation
            slides = Presentation(path).slides
            for number, slide in enumerate(slides, 1):
                if number - 1 < view.start["unit"]:
                    view.seen += 1
                    continue
                texts = []
                for shape in slide.shapes:
                    if shape.has_text_frame:
                        texts.append(shape.text)
                    if shape.has_table:
                        texts.extend("\t".join(cell.text for cell in row.cells) for row in shape.table.rows)
                if not view.add("\n".join(texts), f"slide:{number}"):
                    break
            return view.result(parser, expected=len(slides), note="Slide text and tables; embedded figures remain in the original")
        if format == "epub":
            from ebooklib import epub
            from bs4 import BeautifulSoup
            book = epub.read_epub(str(path), options={"ignore_ncx": True})
            decode_issue = False
            for number, (item_id, _linear) in enumerate(book.spine, 1):
                item = book.get_item_with_id(item_id)
                if item is None:
                    raise ValueError("EPUB spine references a missing item")
                if number - 1 < view.start["unit"]:
                    view.seen += 1
                    continue
                soup = BeautifulSoup(item.get_content(), "html.parser")
                decode_issue |= bool(soup.contains_replacement_characters)
                for node in soup.select("script, style, noscript, template, [hidden], [aria-hidden='true']"):
                    node.decompose()
                body = soup.body or soup
                if not view.add(body.get_text("\n", strip=True), f"spine:{number}/href:{item.file_name}"):
                    break
            titles = book.get_metadata("DC", "title")
            result = view.result(parser, title=titles[0][0] if titles else None, expected=len(book.spine),
                                 note="EPUB spine reading order; non-spine resources, images and styles remain in the original")
            if (view.empty or decode_issue) and result["status"] == "ready":
                result["status"] = "partial"
            return result
        return {"status": "unsupported", "text": "", "parser": parser,
                "error": {"code": "unsupported_format", "message": "No extractor for this format; use the original"}}
    except _SourceReadError as error:
        return {"status": "parse_failed", "text": "", "parser": parser, "_source_error": error.detail}
    except ImportError as error:
        extra = "knowledge-epub" if format == "epub" else "knowledge"
        dependency = "beautifulsoup4" if error.name and error.name.split(".")[0] == "bs4" else parser.get("package")
        return {"status": "dependency_missing", "text": "", "parser": parser,
                "error": {"code": "dependency_missing", "dependency": dependency,
                          "message": f"Install aros-research[{extra}] in the research environment ({error.name})"}}
    except Exception as error:
        result = view.result(parser)
        result["status"] = "partial" if result["text"].strip() else "parse_failed"
        result["coverage"]["source_exhausted"] = False
        result["error"] = {"code": "invalid_parse_cursor" if isinstance(error, InvalidParseCursor) else type(error).__name__,
                           "message": str(error)[:1000]}
        return result


def extract(path: Path, parser: dict, limits: AcquisitionLimits, *, text_state=None, text_source=None, cache_dir=None):
    try:
        with subprocess.Popen(module_command("aros_research.knowledge.parsing"),
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            text=True, encoding="utf-8", start_new_session=os.name != "nt") as process:
            try:
                stdout, _ = process.communicate(json.dumps({"path": str(path), "parser": parser, "limits": asdict(limits),
                    "text_state": text_state, "text_source": text_source,
                    "cache_dir": str(cache_dir) if cache_dir is not None else None}),
                                                timeout=limits.parse_timeout)
            except subprocess.TimeoutExpired:
                # The single parser may own a Tesseract child. Stop that exact
                # process tree as well, instead of leaving OCR after a timeout.
                if os.name == "nt":
                    subprocess.run(["taskkill", "/PID", str(process.pid), "/T", "/F"], capture_output=True)
                    process.kill()
                else:
                    try:
                        os.killpg(process.pid, signal.SIGKILL)
                    except ProcessLookupError:
                        pass
                process.communicate()
                raise
            if process.returncode:
                raise RuntimeError(f"Parser process exited with status {process.returncode}")
        return normalize_result(json.loads(stdout))
    except (subprocess.TimeoutExpired, RuntimeError, ValueError) as error:
        return {"status": "parse_failed", "text": "", "parser": parser,
                "error": {"code": "parser_timeout" if isinstance(error, subprocess.TimeoutExpired) else "parser_process",
                          "message": str(error)[:1000]}}


if __name__ == "__main__":
    request = json.load(sys.stdin)
    json.dump(parse_file(Path(request["path"]), request["parser"], AcquisitionLimits(**request["limits"]),
                         text_state=request.get("text_state"), text_source=request.get("text_source"),
                         cache_dir=request.get("cache_dir")),
              sys.stdout, ensure_ascii=True)
