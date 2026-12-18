"""Stage canonical collection JSON from the existing member receipts."""
import hashlib
import json
import os
from pathlib import Path

from ._storage import encoded
from .client import UniverseConflict


NAME = "manifest.json"


def entries(frozen, receipts, scope):
    fields = ("path", "kind", "mode", "target")
    if frozen.get("archive"):
        fields += ("size_bytes", "error")
    for row in receipts.rows():
        entry = json.loads(row["entry_json"])
        item = {name: entry[name] for name in fields if name in entry}
        if entry["kind"] == "file":
            captured, record = json.loads(row["capture_json"]), json.loads(row["record_json"])
            if frozen.get("archive") and record.get("error"):
                item["error"] = record["error"]
            else:
                item.update(ref=record["ref"], scope=scope, media_type=record["media_type"], **captured)
        yield item


def write(path, header, frozen, receipts, scope, check):
    temporary = path.with_suffix(".part")
    digest = hashlib.sha256()
    summary = {"entry_count": 0, "file_count": 0, "unread_files": 0, "complete": True}
    try:
        with temporary.open("wb") as stream:
            def emit(value):
                stream.write(value)
                digest.update(value)

            # Only the entries array is streamed; every key/value uses the same
            # canonical encoder as the previous whole-manifest publication.
            emit(b"{")
            for position, name in enumerate(sorted((*header, "entries"))):
                if position:
                    emit(b",")
                emit(encoded(name).encode() + b":")
                if name != "entries":
                    emit(encoded(header[name]).encode())
                    continue
                emit(b"[")
                for item in entries(frozen, receipts, scope):
                    if summary["entry_count"]:
                        emit(b",")
                    emit(encoded(item).encode())
                    summary["entry_count"] += 1
                    summary["file_count"] += item["kind"] == "file"
                    summary["unread_files"] += item["kind"] == "file" and bool(item.get("error"))
                    summary["complete"] &= not bool(item.get("error"))
                emit(b"]")
            emit(b"}")
            stream.flush()
            os.fsync(stream.fileno())
        check()
        temporary.replace(path)
    finally:
        temporary.unlink(missing_ok=True)
    return {**summary, "source_path": str(path.absolute()), "sha256": digest.hexdigest()}


def content_digest(intent):
    return intent["sha256"] if "source_path" in intent else hashlib.sha256(intent["text"].encode()).hexdigest()


def ensure_file(intent, header, frozen, receipts, scope, check):
    if "source_path" not in intent or Path(intent["source_path"]).is_file():
        return
    rebuilt = write(Path(intent["source_path"]), header, frozen, receipts, scope, check)
    if rebuilt["sha256"] != intent["sha256"]:
        Path(intent["source_path"]).unlink()
        raise UniverseConflict("conflict", "Collection receipts differ from the frozen manifest publication")


def publish(universe, intent):
    return universe.publish(**{name: value for name, value in intent.items() if name != "sha256"})


def release(directory):
    path = directory / NAME
    path.unlink(missing_ok=True)
    path.with_suffix(".part").unlink(missing_ok=True)
