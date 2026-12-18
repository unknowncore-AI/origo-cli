"""Private reusable read snapshots, not a second Universe object catalog."""
from __future__ import annotations

import hashlib
import json
import mimetypes
import os
from pathlib import Path
import stat
from uuid import UUID, uuid4

from ._storage import atomic_json, exclusive, identity

BUFFER_BYTES = 64 * 1024


class SourceConflict(RuntimeError):
    pass


def _signature(value):
    return [value.st_dev, value.st_ino, value.st_size, value.st_mtime_ns, value.st_ctime_ns]


def validate_id(source_id):
    if not isinstance(source_id, str) or str(UUID(source_id)) != source_id:
        raise ValueError("invalid PDF source ID")


def _load(root, source_id, kind):
    validate_id(source_id)
    record = json.loads((root / f"{source_id}.json").read_text(encoding="utf-8"))
    path = root / (source_id + (".pdf" if kind == "pdf" else ".bin"))
    if record["id"] != source_id or record["path"] != str(path):
        raise SourceConflict("source_manifest_conflict")
    metadata = path.lstat()
    if not stat.S_ISREG(metadata.st_mode) or _signature(metadata) != record["snapshot_stat"]:
        raise SourceConflict("snapshot_changed")
    return record


def _capture(path, staged, max_bytes=None):
    digest, size = hashlib.sha256(), 0
    with path.open("rb") as source, staged.open("xb") as target:
        before = os.fstat(source.fileno())
        if not stat.S_ISREG(before.st_mode):
            raise OSError("source is not a regular file")
        if max_bytes is not None and before.st_size > max_bytes:
            raise SourceConflict("source_size_limit")
        while chunk := source.read(BUFFER_BYTES):
            target.write(chunk)
            digest.update(chunk)
            size += len(chunk)
            if max_bytes is not None and size > max_bytes:
                raise SourceConflict("source_size_limit")
        after = os.fstat(source.fileno())
        target.flush()
        os.fsync(target.fileno())
    if _signature(before) != _signature(after) or size != after.st_size:
        raise SourceConflict("source_changed")
    return digest.hexdigest(), size, _signature(after)


def prepare_source(request, *, kind="pdf"):
    """Return (public source reference, reused); later pages never hash the input."""
    if kind not in {"pdf", "document"}:
        raise ValueError("unknown source cache kind")
    root = Path(request["output_dir"]) / f".{kind}-sources"
    root.mkdir(exist_ok=True)
    source_id = request.get("source_id")
    if source_id is not None:
        record, reused = _load(root, source_id, kind), True
    else:
        path = Path(request["source_path"])
        key = identity(str(path))
        # Only this source's first snapshot/update serializes. Different PDFs,
        # and every pinned-source page read, remain independent.
        with exclusive(root / f"{key}.lock"):
            original_stat = path.stat()
            if not stat.S_ISREG(original_stat.st_mode):
                raise OSError("source is not a regular file")
            index_path = root / f"{key}.latest.json"
            index = json.loads(index_path.read_text(encoding="utf-8")) if index_path.exists() else None
            if index is not None and index["original_stat"] == _signature(original_stat):
                record, reused = _load(root, index["id"], kind), True
            else:
                staged = Path(request["staging"]) / "source.pdf"
                digest, size, signature = _capture(path, staged, max_bytes=request.get("max_source_bytes"))
                record = {"id": str(uuid4()), "name": path.name, "original_path": str(path),
                          "media_type": "application/pdf" if kind == "pdf" else mimetypes.guess_type(path.name)[0] or "application/octet-stream",
                          "sha256": digest, "size_bytes": size}
                expected = request.get("expected_sha256")
                if expected is not None and digest != expected:
                    # Retain the observed source digest for a useful conflict,
                    # without installing a version the caller did not select.
                    return {**record, "id": None, "path": str(path)}, False
                snapshot = root / (record["id"] + (".pdf" if kind == "pdf" else ".bin"))
                if snapshot.exists() or snapshot.is_symlink():
                    raise FileExistsError(snapshot)
                staged.replace(snapshot)
                os.chmod(snapshot, 0o400)
                record.update(path=str(snapshot), snapshot_stat=_signature(snapshot.stat()))
                atomic_json(root / f"{record['id']}.json", record)
                atomic_json(index_path, {"id": record["id"], "original_stat": signature})
                if os.name == "posix":
                    descriptor = os.open(root, os.O_RDONLY | os.O_DIRECTORY)
                    try:
                        os.fsync(descriptor)
                    finally:
                        os.close(descriptor)
                reused = False
    return {key: value for key, value in record.items() if key != "snapshot_stat"}, reused
