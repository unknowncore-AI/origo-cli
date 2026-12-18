from __future__ import annotations

from http.client import HTTPException, IncompleteRead
import json
from pathlib import Path
import re
import sys
import time
from urllib.error import HTTPError, URLError
from urllib.request import Request, urlopen

from .environments import PreparationError, _installation_lock, _write_json


def _validator(headers) -> str | None:
    etag = headers.get("ETag")
    return etag if etag and not etag.startswith("W/") else headers.get("Last-Modified")


def _transfer(url: str, path: Path, partial: Path, metadata: Path, timeout: float) -> None:
    try:
        previous = json.loads(metadata.read_text(encoding="utf-8"))
    except (FileNotFoundError, ValueError):
        previous = {}
    offset = partial.stat().st_size if partial.is_file() else 0
    resume = offset and previous.get("url") == url and previous.get("validator")
    headers = {"Accept-Encoding": "identity"}
    if resume:
        headers.update({"Range": f"bytes={offset}-", "If-Range": previous["validator"]})
    with urlopen(Request(url, headers=headers), timeout=timeout) as source:
        length = source.headers.get("Content-Length")
        length = int(length) if length is not None else None
        validator = _validator(source.headers)
        if source.status == 206:
            match = re.fullmatch(r"bytes (\d+)-(\d+)/(\d+)", source.headers.get("Content-Range", ""))
            start, end, total = map(int, match.groups()) if match else (-1, -1, -1)
            if (not resume or start != offset or end + 1 != total or start > end
                    or length is not None and length != total - start
                    or validator is not None and validator != previous["validator"]
                    or previous.get("total") is not None and previous["total"] != total):
                metadata.unlink(missing_ok=True)
                raise ConnectionError("The server could not resume this download; restarting it")
            mode = "ab"
        elif source.status == 200:
            offset, total, mode = 0, length, "wb"
        else:
            raise PreparationError(f"Unexpected download response: HTTP {source.status}")
        with partial.open(mode) as target:
            _write_json(metadata, {"url": url, "validator": validator, "total": total})
            while True:
                try:
                    chunk = source.read1(64 * 1024)
                except IncompleteRead as error:
                    target.write(error.partial)
                    raise ConnectionError("The download connection ended early") from error
                if not chunk:
                    break
                target.write(chunk)
                offset += len(chunk)
        if total is not None and offset != total:
            raise ConnectionError(f"The download ended at {offset} of {total} bytes")
    partial.replace(path)
    metadata.unlink(missing_ok=True)


def download(url: str, path: Path, *, timeout: float = 90) -> None:
    partial = path.with_suffix(path.suffix + ".partial")
    metadata = path.with_suffix(path.suffix + ".download.json")
    with _installation_lock(path.with_suffix(path.suffix + ".download.lock")):
        if path.is_file():
            return
        print(f"Downloading {path.name}", file=sys.stderr)
        for attempt in range(3):
            try:
                _transfer(url, path, partial, metadata, timeout)
                return
            except HTTPError as error:
                error.close()
                if error.code == 416:
                    metadata.unlink(missing_ok=True)
                elif error.code not in {408, 429, 500, 502, 503, 504}:
                    raise PreparationError(f"Cannot download {path.name}: HTTP {error.code}") from error
                failure = error
            except (URLError, TimeoutError, ConnectionError, HTTPException) as error:
                failure = error
            if attempt == 2:
                retained = (" Downloaded bytes are retained; retry preparation to continue."
                            if partial.is_file() and partial.stat().st_size else " Retry preparation to continue.")
                raise PreparationError(f"Cannot download {path.name}: {failure}.{retained}") from failure
            print(f"Download interrupted: {failure}. Retrying {path.name} ({attempt + 2}/3)", file=sys.stderr)
            time.sleep(attempt + 1)
