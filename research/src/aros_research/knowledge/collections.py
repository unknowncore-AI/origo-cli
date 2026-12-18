"""Capture one directory as an exact, expandable collection, without flattening it."""
from contextlib import closing
from datetime import datetime, timezone
from decimal import Decimal
import base64
import io
import json
import mimetypes
import os
from pathlib import Path
import stat
import tempfile

from aros_research.storage.sqlite import connect_sqlite
from ._storage import encoded, exclusive, identity
from .download import DownloadError, copy_stream
from .client import UniverseConflict
from .layout import category


def description(material):
    scope = {"scope": material["scope"]} if material.get("scope") is not None else {}
    return {"manifest_ref": material["ref"], **scope, **material["metadata"]["collection"],
            "read": {"ref": material["ref"], **scope, "pointer": "/entries"}}


class _ManifestStream:
    def __init__(self, universe, ref, scope):
        self.universe, self.ref, self.scope = universe, ref, scope
        self.offset, self.buffer = 0, io.BytesIO()

    def read(self, size):
        if size == 0:
            return b""
        block = self.buffer.read(size)
        while not block and self.offset is not None:
            page = self.universe.read(self.ref, scope=self.scope, offset=self.offset, limit=1048576, include_object=False)
            self.offset = page["next_offset"]
            self.buffer = io.BytesIO(base64.b64decode(page["data_base64"], validate=True))
            block = self.buffer.read(size)
        return block


def _manifest_entries(universe, ref, scope):
    import ijson

    def events():
        parsed = ijson.parse(_ManifestStream(universe, ref, scope))
        if next(parsed, None) != ("", "start_map", None):
            raise ValueError("Unsupported material collection manifest")
        header, depth, seen_entries, in_entries = {}, 1, False, False
        for prefix, event, value in parsed:
            # Match json.loads number types without ijson's use_float integer
            # overflow limit; only one entry is materialized by items below.
            if isinstance(value, Decimal):
                value = float(value)
            if depth == 1 and event not in {"map_key", "end_map"}:
                if prefix == "entries":
                    if seen_entries or event != "start_array":
                        raise ValueError("Unsupported material collection manifest")
                    seen_entries, in_entries = True, True
                elif prefix in {"kind", "schema_version"}:
                    header[prefix] = value
            if event in {"start_map", "start_array"}:
                depth += 1
            elif event in {"end_map", "end_array"}:
                depth -= 1
            if in_entries:
                yield prefix, event, value
                if depth == 1:
                    in_entries = False
        if (depth != 0 or not seen_entries or header.get("kind") != "material_collection"
                or header.get("schema_version") != 1):
            raise ValueError("Unsupported material collection manifest")

    try:
        yield from ijson.items(events(), "entries.item")
    except ijson.JSONError as invalid:
        raise ValueError("Invalid material collection JSON: " + str(invalid)) from invalid


def _index(universe, cache_root, ref, scope):
    # The immutable catalog version remains the authority, including access on
    # cached reads. This local SQLite file is disposable, not domain state.
    page = universe.read(ref, scope=scope, limit=1)
    material = page["object"]
    if material["kind"] != "material" or not material.get("metadata", {}).get("collection"):
        raise ValueError("The selected version is not a material collection")
    key = identity([2, material["ref"], material["sha256"]])
    root = Path(cache_root).resolve()
    index = root / (key + ".sqlite")
    if not index.exists():
        with exclusive(root / (key + ".lock")):
            if not index.exists():
                with tempfile.TemporaryDirectory(dir=root, prefix=key + ".") as temporary:
                    staged = Path(temporary) / "entries.sqlite"
                    with closing(connect_sqlite(staged)) as db, db:
                        db.execute("""CREATE TABLE entries(path TEXT PRIMARY KEY,parent TEXT NOT NULL,
                            ordinal INTEGER NOT NULL,kind TEXT NOT NULL,entry_json TEXT NOT NULL)""")
                        db.execute("CREATE INDEX children ON entries(parent,ordinal)")
                        for ordinal, entry in enumerate(_manifest_entries(universe, material["ref"], scope)):
                            fields = ("path", "kind", "mode", "target", "error")
                            if entry["kind"] == "file":
                                fields += ("ref", "scope", "media_type", "size_bytes")
                            item = {"scope": material["scope"], **{name: entry[name] for name in fields if name in entry}}
                            parent = entry["path"].rpartition("/")[0]
                            db.execute("INSERT INTO entries VALUES(?,?,?,?,?)",
                                (entry["path"], parent, ordinal, entry["kind"], encoded(item)))
                        # Parents may appear after their children. Resolve errors
                        # against the completed index, not an in-memory path set.
                        db.execute("""UPDATE entries SET parent='' WHERE parent<>''
                            AND CASE json_type(entry_json,'$.error')
                                WHEN 'object' THEN json_extract(entry_json,'$.error')<>'{}'
                                WHEN 'array' THEN json_array_length(entry_json,'$.error')>0
                                ELSE json_extract(entry_json,'$.error') NOT IN (0,'') END
                            AND NOT EXISTS(SELECT 1 FROM entries AS directory
                                WHERE directory.path=entries.parent AND directory.kind='directory')""")
                    staged.replace(index)
    return index, material


def entries(universe, ref, *, scope, cache_root, path="", cursor=None, limit=50):
    """Page immediate children without rescanning the manifest or reading members."""
    if not isinstance(path, str) or type(limit) is not int or not 1 <= limit <= 200:
        raise ValueError("Use a relative directory path and limit of 1..200")
    directory = path.removesuffix("/")
    if path and (not directory or any(part in {"", ".", ".."} for part in directory.split("/"))):
        raise ValueError("path must name a relative manifest directory")
    return _page(universe, ref, scope=scope, cache_root=cache_root, directory=directory,
                 cursor=cursor, limit=limit)


def scan(universe, ref, *, scope, cache_root, cursor=None, limit=50):
    """Page the frozen inventory in source order without a directory frontier."""
    if type(limit) is not int or not 1 <= limit <= 200:
        raise ValueError("Use an inventory page size of 1..200")
    return _page(universe, ref, scope=scope, cache_root=cache_root, directory=None,
                 cursor=cursor, limit=limit)


def _page(universe, ref, *, scope, cache_root, directory, cursor, limit):
    key = identity([ref, directory])
    after = -1
    if cursor is not None:
        if not isinstance(cursor, str):
            raise ValueError("Invalid collection cursor")
        saved, separator, position = cursor.partition(":")
        if saved != key or not separator or not position.isascii() or not position.isdecimal():
            raise ValueError("Collection cursor does not match this version and directory")
        after = int(position)
        if after > 9223372036854775807:
            raise ValueError("Invalid collection cursor position")
    index, material = _index(universe, cache_root, ref, scope)
    if directory is None:
        with closing(connect_sqlite(index, readonly=True)) as db:
            indexed = db.execute("SELECT 1 FROM sqlite_master WHERE type='index' AND name='ordinals'").fetchone()
        if not indexed:
            with exclusive(index.with_suffix(".lock")), closing(connect_sqlite(index)) as db, db:
                db.execute("CREATE UNIQUE INDEX IF NOT EXISTS ordinals ON entries(ordinal)")
    with closing(connect_sqlite(index, readonly=True)) as db:
        if directory and not db.execute("SELECT 1 FROM entries WHERE path=? AND kind='directory'", (directory,)).fetchone():
            raise KeyError(directory)
        if directory is None:
            rows = db.execute("SELECT ordinal,entry_json FROM entries WHERE ordinal>? ORDER BY ordinal LIMIT ?",
                              (after, limit + 1)).fetchall()
        else:
            rows = db.execute("SELECT ordinal,entry_json FROM entries WHERE parent=? AND ordinal>? ORDER BY ordinal LIMIT ?",
                              (directory, after, limit + 1)).fetchall()
    return {"ref": material["ref"], "scope": material["scope"], "path": directory,
            "items": [{name: value for name, value in json.loads(row[1]).items() if name != "sha256"}
                      for row in rows[:limit]],
            "next_cursor": f"{key}:{rows[limit - 1][0]}" if len(rows) > limit else None}


def release_staging(directory):
    from .collection_manifest import release
    release(directory)
    (directory / "directory-source.tar").unlink(missing_ok=True)
    members = directory / "members"
    if members.exists():
        for path in members.iterdir():
            path.unlink()
        members.rmdir()


def _signature(value):
    return [value.st_dev, value.st_ino, value.st_mode, value.st_size, value.st_mtime_ns]


def _inventory(root):
    entries = []
    def visit(directory):
        for path in sorted(directory.iterdir()):
            info = path.lstat()
            item = {"path": path.relative_to(root).as_posix(), "mode": stat.S_IMODE(info.st_mode),
                    "signature": _signature(info)}
            if stat.S_ISLNK(info.st_mode):
                item.update(kind="symlink", target=os.readlink(path))
            elif stat.S_ISDIR(info.st_mode):
                item["kind"] = "directory"
            elif stat.S_ISREG(info.st_mode):
                item.update(kind="file", size_bytes=info.st_size)
            else:
                raise DownloadError("unsupported_entry", "Collection contains a non-file entry: " + item["path"])
            entries.append(item)
            if item["kind"] == "directory":
                visit(path)
    visit(root)
    return entries


def publish_member(acquirer, scope, captured, path, media):
    """Reuse immutable bytes; the collection manifest retains each member path."""
    token = identity([scope, captured["sha256"], media])
    command = "knowledge-member:" + token
    receipt = acquirer.universe.publication_receipt(command, scope=scope)
    if receipt is None:
        try:
            receipt = acquirer.universe.publish(command_id=command,
                scope=scope, kind="collection_member", object_id="knowledge-member-" + token,
                title="Retained collection member", source_path=path, media_type=media,
                metadata={"sha256": captured["sha256"]})
        except UniverseConflict:
            receipt = acquirer.universe.publication_receipt(command, scope=scope)
            if receipt is None:
                raise
    if (receipt["sha256"] != captured["sha256"] or receipt["kind"] != "collection_member"
            or receipt["media_type"] != media or receipt["scope"] != scope):
        raise UniverseConflict("conflict", "Collection member receipt differs from the captured source")
    return receipt


def capture(acquirer, key, index, source, scope, source_key, progress, directory, check_lock, *, member_limit=None):
    if progress.get("collection", {}).get("captured"):
        return _capture(acquirer, key, index, source, scope, source_key, progress, directory, check_lock,
                        None, member_limit=member_limit)
    from .source_capture import directory_source
    with directory_source(acquirer, source, directory, check_lock) as reader:
        return _capture(acquirer, key, index, source, scope, source_key, progress, directory, check_lock,
                        reader, member_limit=member_limit)


def _capture(acquirer, key, index, source, scope, source_key, progress, directory, check_lock, reader, *, member_limit=None):
    from .collection_capture import CapturedMembers
    from . import collection_manifest
    root = Path(source["path"])
    def save():
        acquirer._save_progress(key, index, progress, check_lock)

    if "collection" not in progress:
        entries = reader.inventory()
        size = sum(item.get("size_bytes", 0) for item in entries)
        if acquirer.limits.max_bytes is not None and size > acquirer.limits.max_bytes:
            raise DownloadError("size_limit", "Collection exceeds max_bytes; no truncated original was published")
        progress["collection"] = {"format": 2, "entries": entries, "size_bytes": size,
                                  "captured_at": datetime.now(timezone.utc).isoformat()}
    receipts = CapturedMembers(acquirer, key, index, progress, check_lock)
    frozen = progress["collection"]
    members = directory / "members"
    members.mkdir(exist_ok=True)
    remaining = member_limit
    if not frozen.get("captured"):
        # Receipts are committed in inventory order; no mutable cursor is needed.
        for number, entry, _captured, _record in receipts.files(after=receipts.last("capture")):
            if remaining == 0:
                return None
            reader.check(entry)
            target = members / str(number)
            with reader.open(entry) as stream:
                reader.check(entry, stream)
                captured = copy_stream(stream, target, acquirer.limits, expected=entry["size_bytes"])
                reader.check(entry, stream)
            receipts.save(number, capture=captured)
            if remaining is not None:
                remaining -= 1
        actual = reader.inventory()
        if len(actual) != frozen["entry_count"] or any(entry != actual[number] for number, entry in receipts.entries()):
            raise DownloadError("source_changed", "Collection tree changed during capture")
        frozen["captured"] = True
        save()
    for number, entry, captured, receipt in receipts.files(after=receipts.last("record")):
        if remaining == 0:
            return None
        media = mimetypes.guess_type(entry["path"])[0] or "application/octet-stream"
        if receipt is None:
            check_lock()
            receipt = publish_member(acquirer, scope, captured, members / str(number), media)
            receipts.save(number, record=receipt)
        if remaining is not None:
            remaining -= 1
    header = {"schema_version": 1, "kind": "material_collection", "title": source.get("title", root.name),
              "scope": scope}
    if "intent" not in frozen:
        content = collection_manifest.write(directory / collection_manifest.NAME, header, frozen, receipts, scope, check_lock)
        object_id = "knowledge-source-" + source_key
        previous = acquirer._head(object_id, scope)
        metadata = {"collection": {"schema_version": 1, "entry_count": content["entry_count"],
                    "file_count": content["file_count"], "size_bytes": frozen["size_bytes"]},
                    "captured_at": frozen["captured_at"], "material_type": source.get("material_type", "collection")}
        metadata["category"] = category({"kind": "material", "title": header["title"], "metadata": metadata})
        reused = bool(previous and previous["sha256"] == content["sha256"]
                      and previous["metadata"].get("material_type") == metadata["material_type"])
        frozen["reused"] = reused
        frozen["intent"] = {"command_id": f"knowledge-acquire:{key}:{index}:collection", "scope": scope,
            "kind": "material", "object_id": object_id, "expected_version": previous["ref"]["version_id"] if previous else None,
            "title": header["title"] + ".collection.json", "source_path": content["source_path"],
            "sha256": content["sha256"], "media_type": "application/json",
            "metadata": metadata, "sources": [{"kind": "directory", "name": root.name}]}
        if reused:
            progress["material"] = previous
        save()
    if "material" not in progress:
        intent = frozen["intent"]
        receipt = acquirer.universe.publication_receipt(intent["command_id"], scope=scope)
        if receipt is None:
            collection_manifest.ensure_file(intent, header, frozen, receipts, scope, check_lock)
            check_lock()
            receipt = collection_manifest.publish(acquirer.universe, intent)
        progress["material"] = receipt
        save()
    material = progress["material"]
    return {"status": "downloaded", "material": material, "representation": None,
            "collection": description(material),
            "captured_at": frozen["captured_at"], "changed": not frozen["reused"],
            "reused": {"material": frozen["reused"], "parse": False}}
