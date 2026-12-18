"""Ordinary document reads through the existing Knowledge parsers and cache."""
from __future__ import annotations

import argparse
import base64
import hashlib
import json
import math
import os
from pathlib import Path
import subprocess
import sys
import tempfile

from . import parsing
from ._pdf_source import SourceConflict, _signature, prepare_source, validate_id
from ._storage import atomic_json, exclusive, identity
from .download import AcquisitionLimits
from ..worker_command import module_command


def read_document(
    source_path: str | Path | None = None, output_dir: str | Path | None = None, *,
    source_id: str | None = None, cursor: str | None = None, offset: int = 0,
    limit: int = 65_536, max_source_bytes: int = 64 * 1024**2,
    max_extract_chars: int = 4_000_000, max_extract_units: int = 2000, timeout: float = 60,
) -> dict:
    """Read UTF-8 byte pages with source locators; prefer returned next_cursor."""
    if output_dir is None or sum(value is not None for value in (source_path, source_id, cursor)) != 1:
        raise ValueError("provide output_dir and exactly one source_path, source_id or cursor")
    if source_id is not None:
        validate_id(source_id)
    for value, lower, upper in ((offset, 0, sys.maxsize), (limit, 4, 1_048_576),
                               (max_source_bytes, 1, 1024**3), (max_extract_chars, 1, 64_000_000),
                               (max_extract_units, 1, 100_000)):
        if type(value) is not int or not lower <= value <= upper:
            raise ValueError("invalid document offset or size/unit limit")
    if not math.isfinite(timeout) or timeout <= 0:
        raise ValueError("timeout must be positive and finite")
    output_dir = Path(output_dir).absolute()
    request = {"source_path": str(Path(source_path).absolute()) if source_path is not None else None,
               "source_id": source_id, "output_dir": str(output_dir), "cursor": cursor,
               "offset": offset, "limit": limit, "max_source_bytes": max_source_bytes,
               "max_extract_chars": max_extract_chars, "max_extract_units": max_extract_units,
               "timeout": timeout}
    result = _empty(request)
    try:
        output_dir.mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory(prefix=".document-read-", dir=output_dir) as staging:
            request["staging"] = staging
            completed = subprocess.run(module_command("aros_research.knowledge.document", "--worker"),
                                       input=json.dumps(request), capture_output=True, text=True,
                                       encoding="utf-8", timeout=timeout)
        if completed.returncode:
            return _fail(result, "parse_failed", "document_worker_failed")
        return json.loads(completed.stdout)
    except subprocess.TimeoutExpired:
        return _fail(result, "parse_failed", "document_timeout")
    except (OSError, ValueError):
        return _fail(result, "read_failed", "document_read_failed")


def _empty(request):
    path = request["source_path"]
    return {"status": "pending", "source": {"id": request.get("source_id"), "path": path,
            "original_path": path, "name": Path(path).name if path else None,
            "media_type": None, "sha256": None, "size_bytes": None},
            "source_reused": False, "parse_reused": False, "parser": None, "title": None,
            "text": "", "units": [], "offset": request["offset"], "next_offset": None,
            "next_cursor": None, "total_bytes": None, "representation": None,
            "coverage": {"document_complete": False, "representation_complete": False}}


def _fail(result, status, code):
    result["status"], result["error"] = status, {"code": code}
    result.update(text="", units=[], next_offset=None, next_cursor=None, representation=None)
    result["coverage"].update(document_complete=False, representation_complete=False)
    return result


def _decode_cursor(value):
    data = json.loads(base64.b64decode(value, validate=True))
    if not isinstance(data, dict) or set(data) != {"source_id", "representation", "offset"}:
        raise ValueError("invalid cursor")
    validate_id(data["source_id"])
    key = data["representation"]
    if not isinstance(key, str) or len(key) != 64 or any(c not in "0123456789abcdef" for c in key):
        raise ValueError("invalid representation")
    if type(data["offset"]) is not int or data["offset"] < 0:
        raise ValueError("invalid offset")
    return data


def _load_cache(directory, key, source):
    metadata = json.loads((directory / f"{key}.json").read_text(encoding="utf-8"))
    path = directory / f"{key}.txt"
    if metadata["source_sha256"] != source["sha256"] or metadata["representation"]["id"] != key:
        raise SourceConflict("representation_source_conflict")
    if path.is_symlink() or _signature(path.stat()) != metadata["text_stat"]:
        raise SourceConflict("cached_text_changed")
    return metadata, path


def _store_cache(directory, key, source, parsed, staging):
    text = parsed["text"]
    data = text.encode("utf-8")
    digest = hashlib.sha256(data).hexdigest()
    # Convert once from parser character offsets to UTF-8 byte positions.
    units, character, byte = [], 0, 0
    for unit in parsed["units"]:
        start, end = unit["start"], unit["end"]
        byte += len(text[character:start].encode("utf-8"))
        begin = byte
        byte += len(text[start:end].encode("utf-8"))
        units.append({**unit, "byte_start": begin, "byte_end": byte})
        character = end
    path = directory / f"{key}.txt"
    staged = Path(staging) / "parsed.txt"
    with staged.open("xb") as output:
        output.write(data)
        output.flush()
        os.fsync(output.fileno())
    if path.exists() or path.is_symlink():
        if path.is_symlink() or path.read_bytes() != data:
            raise SourceConflict("cached_text_changed")
        staged.unlink()
    else:
        staged.replace(path)
    os.chmod(path, 0o400)
    metadata = {k: v for k, v in parsed.items() if k not in {"text", "units"}}
    metadata.update(units=units, source_sha256=source["sha256"], text_stat=_signature(path.stat()),
                    representation={"id": key, "path": str(path), "media_type": "text/plain; charset=utf-8",
                                    "sha256": digest, "size_bytes": len(data)})
    atomic_json(directory / f"{key}.json", metadata)
    return metadata, path


def _read_worker(request):
    result = _empty(request)
    pinned = None
    if request["cursor"] is not None:
        try:
            pinned = _decode_cursor(request["cursor"])
            request = {**request, "source_id": pinned["source_id"], "offset": pinned["offset"]}
        except (ValueError, TypeError, KeyError):
            return _fail(result, "invalid_request", "invalid_cursor")
    try:
        result["source"], result["source_reused"] = prepare_source(request, kind="document")
        source = result["source"]
        # The byte limit admits path captures, not reads of an already retained source.
        capture_limit = request["max_source_bytes"] if request["source_id"] is None else None
        if capture_limit is not None and source["size_bytes"] > capture_limit:
            return _fail(result, "read_failed", "source_size_limit")
        directory = Path(request["output_dir"]) / ".document-text"
        directory.mkdir(exist_ok=True)
        offset, parse_cursor = request["offset"], None
        max_chars, max_units = request["max_extract_chars"], request["max_extract_units"]
        if pinned is not None:
            metadata, text_path = _load_cache(directory, pinned["representation"], source)
            result["parse_reused"] = True
            if offset == metadata["representation"]["size_bytes"] and metadata.get("next_parse_cursor") is not None:
                # An end-of-window cursor advances with the retained parse limits.
                parse_cursor = metadata["next_parse_cursor"]
                max_chars, max_units = metadata["parser"]["max_chars"], metadata["parser"]["max_units"]
                offset = 0
        if pinned is None or parse_cursor is not None:
            result["parse_reused"] = False
            limits = AcquisitionLimits(max_bytes=capture_limit, parse_timeout=request["timeout"],
                                       max_chars=max_chars, max_units=max_units)
            parser = parsing.descriptor(Path(source["path"]), source["name"], source["media_type"], limits,
                                        cursor=parse_cursor, source_sha256=source["sha256"])
            key = identity([source["sha256"], parser["fingerprint"]])
            with exclusive(directory / f"{key}.lock"):
                if (directory / f"{key}.json").exists():
                    metadata, text_path = _load_cache(directory, key, source)
                    result["parse_reused"] = True
                else:
                    parsed = parsing.parse_file(Path(source["path"]), parser, limits,
                        text_state=metadata.get("_text_state") if parse_cursor is not None else None,
                        cache_dir=directory / "rows" if parser["format"] == "xlsx" else None)
                    # No native-parser result is indexed against changed input.
                    prepare_source({**request, "source_id": source["id"]}, kind="document")
                    if parsed["status"] not in {"ready", "partial", "empty"}:
                        return {**result, **parsed, "coverage": {**parsed.get("coverage", {}), **result["coverage"]}}
                    metadata, text_path = _store_cache(directory, key, source, parsed, request["staging"])
        total = metadata["representation"]["size_bytes"]
        if offset > total:
            return _fail(result, "invalid_request", "offset_out_of_range")
        with text_path.open("rb") as stream:
            stream.seek(offset)
            data = stream.read(request["limit"])
        try:
            text = data.decode("utf-8")
        except UnicodeDecodeError as error:
            if error.reason != "unexpected end of data" or error.end != len(data) or offset + len(data) == total:
                return _fail(result, "invalid_request", "offset_not_utf8_boundary")
            data = data[:error.start]
            text = data.decode("utf-8")
        end = offset + len(data)
        next_offset = end if end < total else None
        units = [{**unit, "page_byte_start": max(0, unit["byte_start"] - offset),
                  "page_byte_end": min(len(data), unit["byte_end"] - offset)} for unit in metadata["units"]
                 if unit["byte_start"] < end and unit["byte_end"] > offset]
        result.update(status=metadata["status"], parser=metadata["parser"], title=metadata.get("title"),
                      text=text, offset=offset, total_bytes=total, next_offset=next_offset, units=units,
                      representation=metadata["representation"])
        coverage = metadata["coverage"]
        complete = (not coverage["truncated"] and metadata["status"] in {"ready", "empty"}
                    and not any(coverage.get("source_range", {}).get("start", {}).values()))
        result["coverage"] = {**coverage, "representation_complete": complete,
                              "document_complete": complete and offset == 0 and next_offset is None,
                              "returned_bytes": len(data), "returned_units": len(units)}
        if "error" in metadata:
            result["error"] = metadata["error"]
        if next_offset is not None or metadata.get("next_parse_cursor") is not None:
            result["next_cursor"] = base64.b64encode(json.dumps({"source_id": source["id"],
                "representation": metadata["representation"]["id"], "offset": end}).encode()).decode("ascii")
        prepare_source({**request, "source_id": source["id"]}, kind="document")
        return result
    except SourceConflict as error:
        return _fail(result, "read_failed" if str(error) == "source_size_limit" else "source_conflict", str(error))
    except (ValueError, KeyError):
        return _fail(result, "read_failed", "document_cache_invalid")
    except OSError:
        return _fail(result, "read_failed", "source_or_cache_unavailable")


if __name__ == "__main__":
    arguments = argparse.ArgumentParser(description="Read ordinary document text with source locators")
    arguments.add_argument("--request-file", type=Path)
    arguments.add_argument("--worker", action="store_true", help=argparse.SUPPRESS)
    args = arguments.parse_args()
    try:
        if args.request_file:
            with args.request_file.open(encoding="utf-8") as stream:
                request = json.load(stream)
        else:
            request = json.load(sys.stdin)
        result = _read_worker(request) if args.worker else read_document(**request)
    except (OSError, TypeError, ValueError):
        result = {"status": "invalid_request", "error": {"code": "invalid_document_request"}}
    json.dump(result, sys.stdout, ensure_ascii=True)
