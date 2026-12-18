"""Offline ownership of exact SQLite sources, separate from PostgreSQL locks."""
from contextlib import contextmanager
import json
from pathlib import Path

import portalocker

from .config import StorageConfigurationError


def _relocation_record(root):
    try:
        text = (root / ".control-state-relocation.json").read_text(encoding="utf-8")
    except FileNotFoundError:
        return None
    try:
        record = json.loads(text)
        if set(record) != {"source", "destination", "workspace", "instance_id", "complete"}:
            raise ValueError
        if (not all(isinstance(record[key], str) and Path(record[key]).is_absolute()
                    for key in ("source", "destination", "workspace"))
                or not isinstance(record["instance_id"], str) or not record["instance_id"]
                or type(record["complete"]) is not bool
                or root not in {Path(record["source"]).resolve(), Path(record["destination"]).resolve()}):
            raise ValueError
        return record
    except (ValueError, TypeError):
        raise StorageConfigurationError("Control-state relocation record does not identify this owner") from None


def _require_control_owner(path):
    for root in path.parents:
        record = _relocation_record(root)
        if record is None:
            continue
        destination = Path(record["destination"]).resolve()
        target = record if root == destination else _relocation_record(destination)
        if (target is None or not target["complete"]
                or any(target[key] != record[key] for key in ("source", "destination", "workspace", "instance_id"))):
            raise StorageConfigurationError("Control-state relocation is incomplete; repeat the original service relocate-state command")
        if root != destination:
            raise StorageConfigurationError(f"Control state moved to {destination}; use the relocated Research directory")
        return


def fence_path(path):
    return Path(str(Path(path).resolve()) + ".storage-fence.json")


def source_fence(path):
    path = Path(path).resolve()
    sidecar = fence_path(path)
    if sidecar.is_file():
        value = json.loads(sidecar.read_text(encoding="utf-8"))
        if value.get("source_path") == str(path):
            return value
        raise StorageConfigurationError("SQLite source fence belongs to another path")
    # Adopt a cut made by the earlier importer. Snapshot paths are not sources.
    marker = path.parent / "storage-migration" / "source.json"
    if marker.is_file():
        value = json.loads(marker.read_text(encoding="utf-8"))
        if any(item.get("source_path") == str(path) for item in value.get("domains", [])):
            return {"source_path": str(path), "cut_id": value["cut_id"], "namespace": value["namespace"]}
    return None


@contextmanager
def source_lease(path, *, offline=False):
    """Shared for each live SQLite connection; exclusive for the offline cut.

    The maintenance owner closes all accepted writers before offline export.
    Lock acquisition and the persistent fence check share this lease, closing
    the connect-versus-freeze race without serializing live readers/writers.
    """
    if str(path) == ":memory:":
        yield
        return
    path = Path(path).resolve()
    _require_control_owner(path)
    path.parent.mkdir(parents=True, exist_ok=True)
    flags = (portalocker.LOCK_EX if offline else portalocker.LOCK_SH) | portalocker.LOCK_NB
    lease = portalocker.Lock(str(path) + ".storage-lease", mode="a+b", timeout=0, flags=flags)
    try:
        lease.acquire()
    except portalocker.exceptions.LockException:
        raise StorageConfigurationError("SQLite source is in use; drain and close Research before offline migration") from None
    try:
        _require_control_owner(path)
        if not offline and source_fence(path):
            raise StorageConfigurationError("SQLite source is frozen for explicit storage migration; open the imported PostgreSQL domain")
        yield
    finally:
        lease.release()


@contextmanager
def initialize_wal(path):
    """Only first-time journal mode changes require a per-file setup lock."""
    if str(path) == ":memory:":
        yield
    else:
        with portalocker.Lock(str(Path(path).resolve()) + ".wal-init", mode="a+b", timeout=5):
            yield
