"""Exact JSON-field reads over immutable Universe sources."""
import atexit
import base64
from collections import OrderedDict
from decimal import Decimal
import io
import json
from pathlib import Path
import re
from threading import Lock

from aros_research.capture_format import SCHEMA, restore
from aros_research.storage.config import StorageConfig
from .structured_spool import Field, JSONSpool


_CACHE_BYTES = 8 * 1024 * 1024
_CACHE_DISK_BYTES = 128 * 1024 * 1024
_cache = OrderedDict()
_cache_size = 0
_cache_disk_size = 0
_cache_lock = Lock()
_MISSING = object()
_CAPTURE = object()


@atexit.register
def _close_cache():
    global _cache_size, _cache_disk_size
    with _cache_lock:
        for field, _ in _cache.values():
            field.close()
        _cache.clear()
        _cache_size = _cache_disk_size = 0


def _parts(pointer):
    if not isinstance(pointer, str) or (pointer and not pointer.startswith("/")):
        raise ValueError("pointer must be a JSON Pointer; use an empty string for the root")
    parts = []
    for raw in pointer[1:].split("/") if pointer else []:
        if re.search(r"~(?:[^01]|$)", raw):
            raise ValueError("JSON Pointer escapes must be ~0 or ~1")
        parts.append(raw.replace("~1", "/").replace("~0", "~"))
    return parts


def select(value, pointer):
    for key in _parts(pointer):
        if isinstance(value, dict):
            value = value[key]
        elif isinstance(value, list) and re.fullmatch(r"0|[1-9][0-9]*", key):
            try:
                value = value[int(key)]
            except IndexError:
                raise KeyError(pointer) from None
        else:
            raise KeyError(pointer)
    return value


class _Source:
    """Feed ijson from bounded, authorized Universe pages."""
    def __init__(self, universe, page, scope):
        self.universe, self.ref, self.scope = universe, page["ref"], scope
        self.offset = page["next_offset"]
        self.buffer = io.BytesIO(base64.b64decode(page["data_base64"]))

    def read(self, size):
        if size == 0:
            return b""
        block = self.buffer.read(size)
        if not block and self.offset is not None:
            page = self.universe.read(self.ref, scope=self.scope, offset=self.offset, limit=1048576)
            self.offset = page["next_offset"]
            self.buffer = io.BytesIO(base64.b64decode(page["data_base64"]))
            block = self.buffer.read(size)
        return block


def _whole(universe, page, scope, pointer):
    original = bytearray(base64.b64decode(page["data_base64"]))
    cursor = page["next_offset"]
    while cursor is not None:
        more = universe.read(page["ref"], scope=scope, offset=cursor, limit=1048576)
        original.extend(base64.b64decode(more["data_base64"]))
        cursor = more["next_offset"]
    return select(restore(json.loads(original)), pointer)


def _field(stream, parts, *, directory=None):
    import ijson

    # Track exact keys and array indices rather than ijson's dotted prefixes:
    # literal dots, "item", empty keys and JSON Pointer escapes must stay distinct.
    path, containers = [], []
    selected, builder = _MISSING, None
    try:
        for event, value in ijson.basic_parse(stream):
            if event == "map_key":
                path[-1] = value
            elif event in {"end_map", "end_array"}:
                path.pop()
                containers.pop()
            else:
                if path == ["schema"] and value == SCHEMA:
                    return _CAPTURE
                if path == parts[:len(path)]:
                    # A later duplicate ancestor replaces its whole earlier value,
                    # even when the later object no longer contains the wanted key.
                    if isinstance(selected, Field):
                        selected.close()
                    selected = _MISSING
                    if path == parts:
                        if event in {"start_map", "start_array"}:
                            builder = JSONSpool(directory=directory)
                        else:
                            selected = Field.from_value(float(value) if isinstance(value, Decimal) else value, directory=directory)
            if builder is not None:
                builder.event(event, value)
                if not builder.frames:
                    selected, builder = builder.finish(), None
            if event in {"start_map", "start_array"}:
                containers.append(event)
                path.append(None if event == "start_map" else "0")
            elif event != "map_key" and containers and containers[-1] == "start_array":
                path[-1] = str(int(path[-1]) + 1)
        # Consume the entire source before retaining a field: trailing damage
        # and later duplicate keys cannot be hidden by an earlier match.
        result, selected = selected, _MISSING
        return result
    finally:
        if isinstance(selected, Field):
            selected.close()
        if builder is not None:
            builder.close()


def _store(key, field):
    global _cache_size, _cache_disk_size
    if key is None:
        return False
    size = field.memory_bytes + len(key.encode("utf-8"))
    if size > _CACHE_BYTES or field.disk_bytes > _CACHE_DISK_BYTES:
        return False
    with _cache_lock:
        prior = _cache.pop(key, None)
        if prior is not None:
            _cache_size -= prior[1]
            _cache_disk_size -= prior[0].disk_bytes
            prior[0].close()
        _cache[key] = field, size
        _cache_size += size
        _cache_disk_size += field.disk_bytes
        while _cache_size > _CACHE_BYTES or _cache_disk_size > _CACHE_DISK_BYTES or len(_cache) > 64:
            _, (expired, expired_size) = _cache.popitem(last=False)
            _cache_size -= expired_size
            _cache_disk_size -= expired.disk_bytes
            expired.close()
    return True


def _cache_key(universe, page, scope, pointer):
    directory = getattr(universe, "data_dir", None)
    digest = page["object"].get("sha256")
    if directory is None or not digest:
        return None
    storage = getattr(universe, "storage", None) or StorageConfig.from_environment()
    library = [str(Path(directory).resolve()), storage.kind, storage.connection_ref,
               storage.namespace, storage.deployment_id]
    # HTTP creates a client per request. Retain only stable target/content
    # identities, never the client or resolved storage credentials.
    return json.dumps([library, page["ref"], digest, scope, pointer], sort_keys=True,
                      ensure_ascii=False, separators=(",", ":"))


def _data(universe, page, scope, pointer, parts, offset, limit):
    key = _cache_key(universe, page, scope, pointer)
    with _cache_lock:
        cached = _cache.get(key)
        if cached is not None:
            _cache.move_to_end(key)
            # Read only this bounded range while holding the eviction lock, so
            # another thread cannot close a borrowed temporary file mid-read.
            return cached[0].read(offset, limit), cached[0].size
    directory = getattr(universe, "data_dir", None)
    if directory is not None:
        directory = Path(directory) / "cache" / "structured"
        directory.mkdir(parents=True, exist_ok=True)
    if pointer:
        import ijson
        try:
            selected = _field(_Source(universe, page, scope), parts, directory=directory)
        except ijson.JSONError:
            # Preserve json.loads' accepted extensions (e.g. NaN) and errors.
            selected = _CAPTURE
        if selected is _MISSING:
            raise KeyError(pointer)
        if selected is _CAPTURE:
            selected = Field.from_value(_whole(universe, page, scope, pointer), directory=directory)
    else:
        selected = Field.from_value(_whole(universe, page, scope, pointer), directory=directory)
    retained = False
    try:
        part = selected.read(offset, limit)
        retained = _store(key, selected)
        return part, selected.size
    finally:
        if not retained:
            selected.close()


def read(universe, ref, *, scope, pointer, offset, limit):
    if type(offset) is not int or offset < 0 or type(limit) is not int or not 1 <= limit <= 1048576:
        raise ValueError("read requires a nonnegative byte offset and limit of 1..1048576")
    parts = _parts(pointer)
    # Always authorize against the retained source, including cache hits. Keep
    # current object metadata and source size without fetching another full page.
    page = universe.read(ref, scope=scope, offset=0, limit=1)
    part, size = _data(universe, page, scope, pointer, parts, offset, limit)
    end = offset + len(part)
    try:
        text = part.decode("utf-8")
    except UnicodeDecodeError:
        text = None
    return {"ref": page["ref"], "object": page["object"], "pointer": pointer,
            "source_total_bytes": page["total_bytes"], "offset": offset, "total_bytes": size,
            "next_offset": end if end < size else None,
            "text": text, "data_base64": base64.b64encode(part).decode("ascii")}
