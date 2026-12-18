"""Readable material names and conservative source categories.

These are publication choices, not a second source catalog. Existing bindings
decide where a retained version and its derived reading views belong.
"""
from __future__ import annotations

import mimetypes
from pathlib import Path, PurePosixPath
import unicodedata
from urllib.parse import urlsplit


CATEGORIES = frozenset({"papers", "books", "documents", "media", "notes", "topics", "data", "code", "web", "materials"})
_LEGACY_PATH_CATEGORIES = frozenset({"syntheses"})
_TYPES = {
    "papers": {"paper", "papers", "article", "journal-article", "proceedings-article",
               "conference-paper", "preprint", "posted-content", "thesis", "dissertation", "review"},
    "books": {"book", "books", "book-chapter", "book-part", "monograph", "reference-book", "edited-book"},
    "data": {"data", "dataset", "datasets", "dataset-collection"},
    "code": {"code", "software", "repository", "package", "computational-notebook"},
    "web": {"web", "webpage", "web-page", "website", "blog", "blog-post"},
    "documents": {"document", "documents", "report", "manual", "specification", "standard", "presentation",
                  "patent", "technical-document", "technical-report"},
    "media": {"media", "image", "audio", "video", "photograph", "recording"},
    "notes": {"note", "notes", "research-note", "memo"},
    "topics": {"topic", "topics"},
    "materials": {"material", "materials"},
}
_CODE_SUFFIXES = {".py", ".rs", ".c", ".cpp", ".cc", ".h", ".hpp", ".java", ".js", ".jsx",
                  ".ts", ".tsx", ".go", ".jl", ".r", ".sh", ".ipynb", ".sql", ".kt", ".swift",
                  ".scala", ".f", ".f90"}
_DATA_SUFFIXES = {".csv", ".tsv", ".parquet", ".arrow", ".feather", ".h5", ".hdf5", ".nc",
                  ".npy", ".npz", ".sqlite", ".sqlite3", ".xls", ".xlsx", ".ods"}
_DOCUMENT_MEDIA = {"application/msword", "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
                   "application/vnd.oasis.opendocument.text", "application/vnd.ms-powerpoint",
                   "application/vnd.openxmlformats-officedocument.presentationml.presentation",
                   "application/vnd.oasis.opendocument.presentation", "application/rtf", "text/rtf"}
_DOCUMENT_SUFFIXES = {".doc", ".docx", ".odt", ".ppt", ".pptx", ".odp", ".rtf"}


def _type(value):
    if not isinstance(value, str):
        return None
    value = value.strip().casefold().replace("_", "-").replace(" ", "-")
    return next((category for category, names in _TYPES.items() if value in names), None)


def _url_category(value):
    if not isinstance(value, str):
        return None
    try:
        parsed = urlsplit(value)
    except ValueError:
        return None
    if parsed.scheme not in {"http", "https"}:
        return None
    host, path = (parsed.hostname or "").lower(), parsed.path
    parts = path.strip("/").split("/")
    if host in {"arxiv.org", "export.arxiv.org"} and len(parts) >= 2 and parts[0] in {"abs", "pdf", "html"}:
        return "papers"
    if host in {"biorxiv.org", "www.biorxiv.org", "medrxiv.org", "www.medrxiv.org"} and path.startswith("/content/"):
        return "papers"
    if (host == "pubmed.ncbi.nlm.nih.gov" and parts[0].isdigit()
            or host == "pmc.ncbi.nlm.nih.gov" and path.startswith("/articles/")
            or host == "europepmc.org" and path.startswith("/article/")):
        return "papers"
    if host == "openlibrary.org" and len(parts) >= 2 and parts[0] in {"works", "books"}:
        return "books"
    if host in {"github.com", "gitlab.com"} and len(parts) >= 2 and (
            len(parts) == 2 or parts[2] in {"tree", "blob", "raw", "archive", "releases"}):
        return "code"
    if (host == "raw.githubusercontent.com" and len(parts) >= 3
            or host in {"npmjs.com", "www.npmjs.com"} and path.startswith("/package/")
            or host == "pypi.org" and path.startswith("/project/")):
        return "code"
    if host in {"huggingface.co", "kaggle.com", "www.kaggle.com"} and path.startswith("/datasets/"):
        return "data"
    return None


def category(record):
    """Use declared type, known source URL, then unambiguous file formats.

    PDF, JSON and archive formats do not establish a research material's type.
    A DOI can identify a paper, book, dataset or software, so is not a type hint.
    """
    if record.get("kind") in {"knowledge_synthesis", "synthesis_view"}:
        return "notes"
    if record.get("kind") in {"representation", "representation_part", "material_overview", "overview_view"}:
        return "views"
    if record.get("category") in CATEGORIES:
        return record["category"]
    metadata = record.get("metadata") or {}
    for field in ("material_type", "source_type", "object_type", "category"):
        selected = _type(metadata.get(field))
        if selected:
            return selected
    selected = _type(record.get("kind"))
    if selected and selected != "materials":
        return selected
    sources = record.get("sources") or []
    for source in sources:
        for field in ("material_type", "source_type", "object_type", "kind"):
            selected = _type(source.get(field))
            if selected and selected != "materials":
                return selected
    retrieval = metadata.get("retrieval") or {}
    for url in [*(item.get("url") for item in sources), retrieval.get("final_url"), retrieval.get("url")]:
        selected = _url_category(url)
        if selected:
            return selected
    media = record.get("media_type", "").split(";")[0].strip().lower()
    suffix = Path(record.get("title", "")).suffix.lower()
    if media in {"application/epub+zip", "application/x-mobipocket-ebook"} or suffix in {".epub", ".mobi", ".azw", ".azw3"}:
        return "books"
    if media in {"text/csv", "text/tab-separated-values", "application/vnd.apache.parquet"} or suffix in _DATA_SUFFIXES:
        return "data"
    if media in {"application/javascript", "text/javascript", "text/x-python", "application/x-ipynb+json"} or suffix in _CODE_SUFFIXES:
        return "code"
    if media in {"text/html", "application/xhtml+xml"} or suffix in {".html", ".htm"}:
        return "web"
    if media in _DOCUMENT_MEDIA or suffix in _DOCUMENT_SUFFIXES:
        return "documents"
    if media.startswith(("image/", "audio/", "video/")):
        return "media"
    return "materials"


def source_ref(record):
    """Return the single original a parsed/overview view explicitly cites."""
    if record.get("kind") == "material" and (record.get("metadata") or {}).get("collection"):
        return record["metadata"].get("archive_ref")
    if record.get("kind") not in {"representation", "representation_part", "material_overview", "overview_view"}:
        return None
    material = (record.get("metadata") or {}).get("material_ref")
    if material:
        return material
    refs = [source["ref"] for source in record.get("sources", []) if source.get("ref")]
    return refs[0] if len(refs) == 1 else None


def path_category(path):
    parts = PurePosixPath(path).parts
    return parts[1] if len(parts) >= 3 and parts[0] == "Knowledge" and parts[1] in CATEGORIES | _LEGACY_PATH_CATEGORIES else None


def _safe_name(value):
    name = unicodedata.normalize("NFC", value)
    name = "".join("_" if c in '<>:"/\\|?*' or ord(c) < 32 else c for c in name).strip(" .") or "Material"
    if name.split(".")[0].upper() in {"CON", "PRN", "AUX", "NUL", *(f"{p}{n}" for p in ("COM", "LPT") for n in range(1, 10))}:
        name = "Material " + name
    return name


def filename(record):
    name = _safe_name(record["title"])
    media = record["media_type"].split(";")[0].strip().lower()
    if record["kind"] == "representation":
        name = Path(name).stem + ".extracted.txt"
    elif record["kind"] in {"overview_view", "synthesis_view"}:
        name = Path(name).stem + "." + record["kind"].removesuffix("_view") + ".md"
    elif record["kind"] == "memory_summary":
        if not name.lower().endswith(".md"):
            name += ".md"
    else:
        from .parsing import TEXT_NAMES, TEXT_SUFFIXES
        original = ((record.get("metadata") or {}).get("retrieval") or {}).get("filename") or ""
        if not original and media == "application/octet-stream":
            if Path(name).suffix.lower() in TEXT_SUFFIXES or name.lower() in TEXT_NAMES or mimetypes.guess_type(name)[0]:
                original = name
        suffix = Path(original).suffix
        source_media, encoding = mimetypes.guess_type(original)
        # Capture identifies the format; only legacy generic records borrow title hints.
        if encoding and source_media == media:
            suffix = "".join(Path(original).suffixes[-2:])
        elif media not in {"application/octet-stream", "text/plain"} and source_media != media:
            suffix = mimetypes.guess_extension(media) or suffix
        elif media == "text/plain" and source_media in {None, "application/octet-stream"} and suffix.lower() not in TEXT_SUFFIXES:
            suffix = ".txt"
        if not suffix and Path(original).name.lower() in TEXT_NAMES:
            suffix = ".txt"
        suffix = suffix or mimetypes.guess_extension(media) or ""
        if suffix and not name.lower().endswith(suffix.lower()):
            name += suffix
    stem, suffix = Path(name).stem, Path(name).suffix
    if len(suffix.encode("utf-8")) > 32:
        suffix = mimetypes.guess_extension(media) or ""
        if len(suffix.encode("utf-8")) > 32:
            suffix = ""
    while len((stem + suffix).encode("utf-8")) > 180:
        stem = stem[:-1]
    return stem + suffix


def material_name(record):
    name = Path(filename(record)).stem
    if record["kind"] in {"representation", "overview_view", "synthesis_view"}:
        name = name.rsplit(".", 1)[0]
    while len(name.encode("utf-8")) > 96:
        name = name[:-1]
    return name.rstrip(" .") or "Material"
