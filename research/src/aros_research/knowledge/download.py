"""Streaming HTTP acquisition with validator-bound reuse and immutable staging."""
from __future__ import annotations

from dataclasses import dataclass
from email.message import Message
import gzip
import hashlib
from http.client import IncompleteRead
import math
import mimetypes
from pathlib import Path
import time
import zlib
from urllib.error import HTTPError
from urllib.parse import urldefrag, urljoin, urlsplit
from urllib.request import Request

from ..network import open_request
from ..maintenance import check_interruption


@dataclass(frozen=True)
class AcquisitionLimits:
    max_bytes: int | None = None
    timeout: float | None = None
    parse_timeout: float = 60
    max_chars: int = 4_000_000
    max_units: int = 2000
    # Old saved requests omit this field: their timeout governed both the
    # complete transfer and network waits. Keep that meaning on restoration.
    network_timeout: float | None = None

    def __post_init__(self):
        if self.network_timeout is None:
            object.__setattr__(self, "network_timeout", self.timeout if self.timeout is not None else 30)
        for name in ("max_bytes", "max_chars", "max_units"):
            value = getattr(self, name)
            if value is None and name == "max_bytes":
                continue
            if type(value) is not int or value <= 0:
                raise ValueError(f"{name} must be a positive integer")
        for name in ("timeout", "parse_timeout", "network_timeout"):
            value = getattr(self, name)
            if value is None and name != "parse_timeout":
                continue
            if isinstance(value, bool) or not isinstance(value, (int, float)) or not math.isfinite(value) or value <= 0:
                raise ValueError(f"{name} must be positive and finite")


class DownloadError(ValueError):
    def __init__(self, code, message):
        super().__init__(message)
        self.code = code


RETRYABLE_TRANSFER_ERRORS = (InterruptedError, ConnectionError, BrokenPipeError,
                             ConnectionAbortedError, ConnectionRefusedError, ConnectionResetError, TimeoutError)
RETRYABLE_TRANSFER_CODES = {error.__name__ for error in RETRYABLE_TRANSFER_ERRORS} | {"source_timeout", "source_disconnected"}


def normalize_url(url: str) -> str:
    parts = urlsplit(url)
    if parts.scheme not in {"http", "https"} or not parts.hostname or parts.username or parts.password:
        raise ValueError("A credential-free HTTP(S) URL is required")
    if any(ord(char) < 32 for char in url):
        raise ValueError("URL contains control characters")
    return urldefrag(url)[0]


def copy_stream(reader, path: Path, limits: AcquisitionLimits, *, expected=None):
    digest, size = hashlib.sha256(), 0
    deadline = time.monotonic() + limits.timeout if limits.timeout is not None else None
    temporary = path.with_suffix(".part")
    try:
        with temporary.open("wb") as output:
            read = getattr(reader, "read1", reader.read)
            while True:
                check_interruption()
                if deadline is not None and time.monotonic() > deadline:
                    raise DownloadError("timeout", "Source transfer exceeded its time limit")
                block = read(min(65536, limits.max_bytes - size + 1) if limits.max_bytes is not None else 65536)
                check_interruption()
                if deadline is not None and time.monotonic() > deadline:
                    raise DownloadError("timeout", "Source transfer exceeded its time limit")
                if not block:
                    break
                size += len(block)
                if limits.max_bytes is not None and size > limits.max_bytes:
                    raise DownloadError("size_limit", "Source exceeds max_bytes; no truncated original was published")
                digest.update(block)
                output.write(block)
        if expected is not None and size != expected:
            raise DownloadError("incomplete_body", "Source length differs from Content-Length")
        temporary.replace(path)
        return {"sha256": digest.hexdigest(), "size_bytes": size}
    except (EOFError, IncompleteRead) as error:
        check_interruption()
        raise DownloadError("incomplete_body", "Source transfer ended before its complete body was received") from error
    except OSError:
        check_interruption()
        raise
    except zlib.error as error:
        raise DownloadError("content_encoding", "Source contains invalid compressed data") from error
    finally:
        temporary.unlink(missing_ok=True)


def fetch_url(url: str, path: Path, limits: AcquisitionLimits, previous=None, *, gateway=None):
    """304 returns a reference to previous bytes, never a fabricated download."""
    current = normalize_url(url)
    for _ in range(11):
        headers = {"User-Agent": "AROS-Knowledge/1", "Accept-Encoding": "identity"}
        conditional = bool(previous and previous.get("revalidatable") and current == previous["final_url"])
        if conditional:
            for source, target in (("etag", "If-None-Match"), ("last_modified", "If-Modified-Since")):
                if previous.get(source):
                    headers[target] = previous[source]
        try:
            response = open_request(Request(current, headers=headers), timeout=limits.network_timeout, gateway=gateway)
        except HTTPError as error:
            response = error
        with response:
            status = response.code
            if status in {301, 302, 303, 307, 308}:
                location = response.headers.get("Location")
                if not location:
                    raise DownloadError("redirect", "Redirect response has no Location")
                current = normalize_url(urljoin(current, location))
                continue
            if status == 304:
                if not conditional:
                    raise DownloadError("invalid_304", "304 without a matching saved validator")
                result = {**previous, "http_status": 304, "revalidated": True}
                for header, field in (("ETag", "etag"), ("Last-Modified", "last_modified")):
                    if response.headers.get(header):
                        result[field] = response.headers[header]
                if "no-store" in response.headers.get("Cache-Control", "").lower() or response.headers.get("Vary"):
                    result["revalidatable"] = False
                if limits.max_bytes is not None and result["size_bytes"] > limits.max_bytes:
                    raise DownloadError("size_limit", "Saved source exceeds this request's max_bytes")
                return result
            if status != 200:
                raise DownloadError(f"http_{status}", f"Source returned HTTP {status}; stale bytes were not substituted")
            transfer_encoding = response.headers.get("Content-Encoding", "identity").lower()
            if transfer_encoding not in {"identity", "gzip"}:
                raise DownloadError("content_encoding", f"Unsupported Content-Encoding: {transfer_encoding}")
            length = response.headers.get("Content-Length")
            expected = int(length) if length and transfer_encoding == "identity" else None
            if limits.max_bytes is not None and expected is not None and expected > limits.max_bytes:
                raise DownloadError("size_limit", "Source exceeds max_bytes")
            reader = gzip.GzipFile(fileobj=response) if transfer_encoding == "gzip" else response
            captured = copy_stream(reader, path, limits, expected=expected)
            disposition = Message()
            disposition["Content-Disposition"] = response.headers.get("Content-Disposition", "")
            filename = (disposition.get_filename() or Path(urlsplit(current).path).name or "download")
            filename = filename.replace("\\", "/").split("/")[-1] or "download"
            content_type = response.headers.get("Content-Type") or mimetypes.guess_type(filename)[0] or "application/octet-stream"
            etag, modified = response.headers.get("ETag"), response.headers.get("Last-Modified")
            return {**captured, "final_url": current, "filename": filename, "media_type": content_type,
                    "http_status": status, "etag": etag, "last_modified": modified,
                    "revalidated": False,
                    "revalidatable": bool(etag or modified) and "no-store" not in response.headers.get("Cache-Control", "").lower()
                        and not response.headers.get("Vary")}
    raise DownloadError("redirect_limit", "Source exceeded the redirect limit")
