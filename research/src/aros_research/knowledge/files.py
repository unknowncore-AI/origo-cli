"""Publish selected Universe versions as readable files, never as another catalog.

Universe remains the authority for immutable bytes and source records. This owner
reserves public names before I/O and retains every ref sharing the same bytes.
Queries only read bindings; publication alone reads and verifies file contents.
"""
from __future__ import annotations

import base64
from contextlib import contextmanager, nullcontext
import hashlib
from itertools import count
import json
import os
from pathlib import Path, PurePosixPath
import tempfile
from urllib.parse import quote

from ..database import local_path, transaction
from ..storage.sql import json_text
from ._storage import encoded, identity, operation_lock
from .client import UniverseConflict, UniverseError
from . import layout
from .layout import filename as _filename


def _digest(path):
    digest = hashlib.sha256()
    with path.open("rb") as source:
        while block := source.read(1024 * 1024):
            digest.update(block)
    return digest.hexdigest()


def _sync_directory(path):
    if os.name == "posix":
        descriptor = os.open(path, os.O_RDONLY | os.O_DIRECTORY)
        try:
            os.fsync(descriptor)
        finally:
            os.close(descriptor)


class MaterialFiles:
    def __init__(self, universe, state_path, workspace_root, *, directory="Knowledge"):
        self.universe = universe
        self.state_path = state_path
        self.root = Path(workspace_root).resolve()
        relative = PurePosixPath(directory)
        if relative.is_absolute() or not relative.parts or ".." in relative.parts or "\\" in directory:
            raise ValueError("Published files need a directory relative to the user workspace")
        self.directory = relative.as_posix()
        self.locks = local_path(state_path).with_name(local_path(state_path).name + ".files")

    @contextmanager
    def _lock(self, key):
        with operation_lock(self.state_path, self.locks / (key + ".lock"), "knowledge-file", key) as check:
            yield check

    def _path(self, relative):
        path = self.root / relative
        # Public paths may be edited by the user. Never follow a substituted
        # directory/symlink outside the authenticated workspace on a later retry.
        if not path.resolve().is_relative_to(self.root) or path.is_symlink():
            raise UniverseConflict("file_conflict", "Knowledge path no longer belongs to this workspace")
        return path

    @staticmethod
    def _projection(row):
        path = row["path"]
        projection = {"path": path, "uri": "workspace:///" + quote(path, safe="/"),
                      "source_path": path + ".source.json", "source_uri": "workspace:///" + quote(path + ".source.json", safe="/"),
                      "sha256": row["sha256"], "size_bytes": row["size_bytes"]}
        category = layout.path_category(path)
        if category:
            projection["category"] = category
        return projection

    def lookup(self, ref, *, view=None):
        return self.lookup_many([ref], view=view).get(encoded(ref))

    def lookup_many(self, refs, *, view=None):
        keys = list({identity([str(self.root), ref] if view is None else [str(self.root), view, ref]) for ref in refs})
        if not keys:
            return {}
        result = {}
        with transaction(self.state_path) as db:
            for start in range(0, len(keys), 500):
                params = {f"key_{i}": key for i, key in enumerate(keys[start:start + 500])}
                placeholders = ",".join(":" + key for key in params)
                rows = db.execute(f"""SELECT r.ref_json,f.path,f.sha256,f.size_bytes
                    FROM knowledge_file_refs r JOIN knowledge_files f ON f.key=r.file_key
                    WHERE r.key IN ({placeholders}) AND f.ready=1 AND r.ready=1""", params)
                for row in rows:
                    projection = self._projection(row)
                    if view:
                        projection.update(view=view, source_ref=json.loads(row["ref_json"]))
                    result[row["ref_json"]] = projection
        return result

    def annotate(self, record):
        return self.annotate_many([record])[0]

    def relocate_directory(self, previous, destination):
        from .documents import document_lock
        prefix = previous.rstrip("/") + "/"
        escaped = prefix.replace("\\", "\\\\").replace("%", "\\%").replace("_", "\\_") + "%"
        with transaction(self.state_path) as db:
            rows = list(db.execute("""SELECT key FROM knowledge_files
                WHERE workspace_root=:root AND path LIKE :prefix ESCAPE '\\'""",
                {"root": str(self.root), "prefix": escaped}))
        for source in rows:
            with self._lock(source["key"]) as check:
                with document_lock(self.state_path, "document-paths:" + str(self.root)) as check_path, transaction(
                        self.state_path, write=True, owner=("knowledge-file", source["key"])) as db:
                    row = dict(db.execute("SELECT * FROM knowledge_files WHERE key=:key", {"key": source["key"]}).fetchone())
                    if not row["path"].startswith(prefix):
                        continue
                    path = destination.rstrip("/") + "/" + row["path"][len(prefix):]
                    if not self._path(path).is_file():
                        raise UniverseConflict("file_conflict", "Relocated material is not readable")
                    check_path()
                    check()
                    db.execute("UPDATE knowledge_files SET path=:path,path_key=:path_key WHERE key=:key",
                               {"path": path, "path_key": identity([str(self.root), path.casefold()]), "key": row["key"]})
                    row["path"] = path
                self._sources(row, check)

    def detach_current(self, path, *, expected_sha256, expected_source_sha256):
        """Retire an exact-copy binding before its owner adopts a mutable view.

        No file or Universe version is deleted. A failed later file CAS leaves
        exact reads available without advertising a potentially changed path.
        """
        self._path(path)
        with transaction(self.state_path) as db:
            row = db.execute("SELECT * FROM knowledge_files WHERE workspace_root=:root AND path=:path",
                             {"root": str(self.root), "path": path}).fetchone()
        if row is None:
            return
        key = row["key"]
        with self._lock(key) as check:
            check()
            with transaction(self.state_path, write=True, owner=("knowledge-file", key)) as db:
                row = db.execute("SELECT * FROM knowledge_files WHERE key=:key", {"key": key}).fetchone()
                if row is None:
                    return
                if row["sha256"] != expected_sha256 or expected_source_sha256 not in {
                        row["source_sha256"], row["pending_source_sha256"]}:
                    raise UniverseConflict("file_conflict", "Retained material or provenance changed before adoption")
                db.execute("DELETE FROM knowledge_file_refs WHERE file_key=:key", {"key": key})
                db.execute("DELETE FROM knowledge_files WHERE key=:key", {"key": key})

    def annotate_many(self, records):
        bindings = self.lookup_many(item["ref"] for item in records if item and item.get("ref"))
        return [{**item, "file": bindings[encoded(item["ref"])]}
                if item and encoded(item.get("ref")) in bindings else item for item in records]

    def _material_directory(self, ref, *, include_versions=False):
        with transaction(self.state_path) as db:
            fields = ("origin", "object_id") if include_versions else ("origin", "object_id", "version_id")
            derived = " AND ".join(f"{json_text(db.dialect, 'r.object_json', 'file_material_ref', field)}=:{field}" for field in fields)
            original = " AND ".join(f"{json_text(db.dialect, 'r.ref_json', field)}=:{field}" for field in fields)
            key = identity([str(self.root), ref])
            row = db.execute(f"""SELECT f.path FROM knowledge_file_refs r
                JOIN knowledge_files f ON f.key=r.file_key
                WHERE f.workspace_root=:root AND (({original}) OR ({derived}))
                ORDER BY CASE WHEN r.key=:key THEN 0 ELSE 1 END,f.path LIMIT 1""",
                dict(root=str(self.root), key=key, **{field: ref[field] for field in fields})).fetchone()
        return str(PurePosixPath(row["path"]).parent) if row else None

    def _placement(self, record, scope):
        """Follow exact retained sources, including legacy and human paths."""
        if self.directory != "Knowledge":
            return {"directory": self.directory}
        source = layout.source_ref(record)
        original = record
        if source:
            directory = self._material_directory(source)
            if directory:
                return {"directory": directory}
            # A selected legacy view may predate readable source files. Fetch
            # only the exact source header, without retaining/copying its bytes.
            original = self.universe.read(source, scope=scope, limit=1)["object"]
            if original["ref"] != source:
                raise UniverseError("integrity", "Source metadata does not match the selected material version")
        elif record.get("kind") not in {"representation", "representation_part", "material_overview", "knowledge_synthesis"}:
            # New versions share a folder only through explicit object identity.
            directory = self._material_directory(record["ref"], include_versions=True)
            if directory:
                return {"directory": directory}
        return {"category": layout.category(original), "group": layout.material_name(original)}

    def _new_directory(self, parent, name):
        parent_path = self._path(parent)
        parent_path.mkdir(parents=True, exist_ok=True)
        # The name lock covers case variants on case-sensitive hosts as well.
        occupied = {item.name.casefold() for item in parent_path.iterdir()}
        for number in count(1):
            component = name if number == 1 else f"{name} ({number})"
            if component.casefold() in occupied:
                continue
            relative = parent + "/" + component
            try:
                self._path(relative).mkdir()
            except FileExistsError:
                continue
            return relative

    def _reserve(self, key, record, preferred, ref_key, source_record, *, directory=None, category=None, group=None):
        from .documents import document_lock, document_path_taken
        name = _filename(record)
        parent = directory or self.directory + "/" + category
        with document_lock(self.state_path, "document-paths:" + str(self.root)) as check_path, transaction(self.state_path, write=True,
                         owners=(("knowledge-file", key), ("knowledge-file-name", identity([str(self.root), parent, (group or name).casefold()])))) as db:
            def bind(row):
                if (row["sha256"], row["size_bytes"]) != (record["sha256"], record["size_bytes"]):
                    raise UniverseConflict("file_conflict", "The saved source view has different content")
                check_path()
                db.execute("""INSERT INTO knowledge_file_refs(key,file_key,ref_json,object_json)
                    VALUES(:key,:file_key,:ref,:record) ON CONFLICT(key) DO NOTHING""",
                    dict(key=ref_key, file_key=key, ref=encoded(source_record["ref"]), record=encoded(source_record)))
                return row

            row = db.execute("SELECT * FROM knowledge_files WHERE key=:key", {"key": key}).fetchone()
            if row:
                return bind(dict(row))
            for number in count(1):
                if number == 1 and preferred:
                    relative = preferred
                else:
                    if directory is None:
                        directory = self._new_directory(parent, group)
                    suffix = number - int(bool(preferred))
                    relative = directory + "/" + (name if suffix == 1 else f"{Path(name).stem} ({suffix}){Path(name).suffix}")
                path = self._path(relative)
                path_key = identity([str(self.root), relative.casefold()])
                taken = db.execute("SELECT key FROM knowledge_files WHERE path_key=:path_key", {"path_key": path_key}).fetchone()
                if taken or document_path_taken(db, str(self.root), relative) or self._path(relative + ".source.json").exists():
                    continue
                if path.exists() and relative != preferred:
                    continue
                values = dict(key=key, workspace_root=str(self.root), path=relative, path_key=path_key,
                              sha256=record["sha256"], size_bytes=record["size_bytes"], media_type=record["media_type"])
                check_path()
                inserted = db.execute("""INSERT INTO knowledge_files(key,workspace_root,path,path_key,sha256,size_bytes,media_type)
                    VALUES(:key,:workspace_root,:path,:path_key,:sha256,:size_bytes,:media_type)
                    ON CONFLICT DO NOTHING RETURNING key""", values).fetchone()
                if inserted:
                    return bind({**values, "ready": 0, "source_sha256": None, "pending_source_sha256": None})

    def _install(self, row, record, scope, check, content=None):
        path = self._path(row["path"])
        path.parent.mkdir(parents=True, exist_ok=True)
        if path.exists():
            if not path.is_file() or path.stat().st_size != row["size_bytes"] or _digest(path) != row["sha256"]:
                raise UniverseConflict("file_conflict", "Retained material was edited; it will not be overwritten: " + row["path"])
            return
        temporary = None
        try:
            with tempfile.NamedTemporaryFile(dir=path.parent, prefix=".knowledge-", delete=False) as output:
                temporary = Path(output.name)
                offset, digest = 0, hashlib.sha256()
                while True:
                    if content is None:
                        page = self.universe.read(record["ref"], scope=scope, offset=offset, limit=1024 * 1024)
                        block = base64.b64decode(page["data_base64"], validate=True)
                        if page["object"]["ref"] != record["ref"] or page["total_bytes"] != record["size_bytes"]:
                            raise UniverseError("integrity", "Universe source changed during publication")
                    else:
                        block = content
                    output.write(block)
                    digest.update(block)
                    offset += len(block)
                    if content is not None or page["next_offset"] is None:
                        break
                    if not block or page["next_offset"] != offset:
                        raise UniverseError("integrity", "Invalid Universe source cursor")
                if offset != row["size_bytes"] or digest.hexdigest() != row["sha256"]:
                    raise UniverseError("integrity", "Published source failed byte size/hash verification")
                output.flush()
                os.fsync(output.fileno())
            check()
            # A lost acknowledgement is recovered by comparing the exact bytes;
            # a user-created destination is never overwritten by a rename.
            try:
                os.link(temporary, self._path(row["path"]))
            except FileExistsError:
                if _digest(path) != row["sha256"]:
                    raise UniverseConflict("file_conflict", "Material destination was created with different bytes") from None
            _sync_directory(path.parent)
        finally:
            if temporary is not None:
                temporary.unlink(missing_ok=True)

    def publish(self, record, *, scope, source_path=None):
        return {**record, "file": self._publish(record, record, scope, source_path=source_path)}

    def publish_view(self, record, text, *, scope, view="overview"):
        """Render an existing interpretation, without another Universe object.

        View bindings are separate from exact-byte files: reading the canonical
        JSON must never advertise Markdown as those same source bytes.
        """
        if view not in {"overview", "synthesis"}:
            raise ValueError("Unknown interpretation view")
        recovered = self._recover_view(record["ref"], view)
        if recovered is not None:
            return recovered
        content = text.encode("utf-8")
        rendered = {"title": record["title"], "kind": view + "_view", "media_type": "text/markdown",
                    "sha256": hashlib.sha256(content).hexdigest(), "size_bytes": len(content)}
        source = {**record, "file_view": {"kind": view, "renderer": "markdown-v1"}}
        return self._publish(source, rendered, scope, content=content, view=view)

    def _recover_view(self, ref, view):
        ref_key = identity([str(self.root), view, ref])
        query = """SELECT f.*,r.ready AS binding_ready FROM knowledge_file_refs r
            JOIN knowledge_files f ON f.key=r.file_key WHERE r.key=:key"""
        with transaction(self.state_path) as db:
            saved = db.execute(query, {"key": ref_key}).fetchone()
        if saved is None or saved["ready"] and saved["binding_ready"]:
            return None
        with self._lock(saved["key"]) as check:
            with transaction(self.state_path) as db:
                current = db.execute(query, {"key": ref_key}).fetchone()
            if current is None:
                return None
            row = dict(current)
            path = self._path(row["path"])
            if not path.exists():
                return None
            if not path.is_file() or path.stat().st_size != row["size_bytes"] or _digest(path) != row["sha256"]:
                raise UniverseConflict("file_conflict", "Retained view was edited; it will not be overwritten: " + row["path"])
            # Installed bytes and their saved provenance predate this renderer.
            # Finish that publication without regenerating its accepted content.
            self._sources(row, check)
            return {**self._projection(row), "view": view, "source_ref": ref}

    def _publish(self, record, rendered, scope, *, source_path=None, content=None, view=None):
        material = layout.source_ref(record)
        content_key = [str(self.root), rendered["sha256"], rendered["size_bytes"], rendered["media_type"].split(";")[0]]
        if self.directory != "Knowledge":
            content_key.append(self.directory)
        elif material or view:
            # Equal extracted text from two different materials must remain
            # beside each original. Existing ref bindings still take precedence.
            content_key.append([view or "representation", material or record["ref"]])
        key = identity(content_key)
        ref_key = identity([str(self.root), record["ref"]] if view is None else [str(self.root), view, record["ref"]])
        with transaction(self.state_path) as db:
            binding = db.execute("SELECT file_key FROM knowledge_file_refs WHERE key=:key", {"key": ref_key}).fetchone()
        if binding:
            key = binding["file_key"]
        directory_owner = None
        if self.directory == "Knowledge":
            if material or record.get("kind") not in {"representation", "representation_part", "material_overview", "knowledge_synthesis"}:
                directory_owner = material or record["ref"]
                record = {**record, "file_material_ref": directory_owner}
        preferred = None
        if source_path:
            source = Path(source_path).resolve()
            if source.is_relative_to(self.root / self.directory) and source.is_file():
                if source.stat().st_size == record["size_bytes"] and _digest(source) == record["sha256"]:
                    preferred = source.relative_to(self.root).as_posix()
        with self._lock(key) as check:
            directory_lock = (self._lock("material-" + identity([str(self.root), directory_owner["origin"], directory_owner["object_id"]]))
                              if directory_owner else nullcontext(lambda: None))
            # Reserve one reading folder before independent copies start. A
            # concurrent overview/original must see the first source binding.
            with directory_lock as check_directory:
                placement = {"directory": self.directory} if binding else self._placement(record, scope)
                check_directory()
                # The reserved path and its source relationship commit together;
                # interrupted reservation cannot split later views into folders.
                row = self._reserve(key, rendered, preferred, ref_key, record, **placement)
            self._install(row, record, scope, check, content)
            self._sources(row, check)
        projection = self._projection(row)
        if view:
            projection.update(view=view, source_ref=record["ref"])
        return projection

    def _sources(self, row, check):
        with transaction(self.state_path) as db:
            records = [json.loads(item[0]) for item in db.execute(
                "SELECT object_json FROM knowledge_file_refs WHERE file_key=:key ORDER BY ref_json", {"key": row["key"]})]
        body = (json.dumps({"path": row["path"], "sha256": row["sha256"], "size_bytes": row["size_bytes"],
                           "versions": records}, ensure_ascii=False, indent=2) + "\n").encode("utf-8")
        self._write_projection(row, body, check)

    def _write_projection(self, row, body, check):
        digest = hashlib.sha256(body).hexdigest()
        path = self._path(row["path"] + ".source.json")
        existing = _digest(path) if path.exists() else None
        if existing not in {None, row["source_sha256"], row["pending_source_sha256"], digest}:
            raise UniverseConflict("file_conflict", "Knowledge projection was edited; it will not be overwritten: " + str(path.relative_to(self.root)))
        temporary = None
        try:
            if existing != digest:
                check()
                with transaction(self.state_path, write=True, owner=("knowledge-file", row["key"])) as db:
                    db.execute("UPDATE knowledge_files SET pending_source_sha256=:digest WHERE key=:key",
                               dict(digest=digest, key=row["key"]))
                with tempfile.NamedTemporaryFile(dir=path.parent, prefix=".knowledge-", delete=False) as output:
                    temporary = Path(output.name)
                    output.write(body)
                    output.flush()
                    os.fsync(output.fileno())
                check()
                if existing is None:
                    os.link(temporary, path)
                else:
                    temporary.replace(path)
                _sync_directory(path.parent)
            check()
            with transaction(self.state_path, write=True, owner=("knowledge-file", row["key"])) as db:
                db.execute("UPDATE knowledge_files SET ready=1,source_sha256=:digest,pending_source_sha256=NULL WHERE key=:key",
                           dict(digest=digest, key=row["key"]))
                db.execute("UPDATE knowledge_file_refs SET ready=1 WHERE file_key=:key", {"key": row["key"]})
        finally:
            if temporary is not None:
                temporary.unlink(missing_ok=True)

    def publish_result(self, result, *, scope, source_path=None):
        result = dict(result)
        for name in ("material", "representation"):
            if result.get(name):
                result[name] = self.publish(result[name], scope=scope,
                                            source_path=source_path if name == "material" else None)
        return result
