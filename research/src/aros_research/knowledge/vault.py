"""Import a Markdown tree in place and export exact knowledge versions as a vault.

Universe and KnowledgeDocuments own content. These tables retain directory
membership and an operation's frozen file list, so each HTTP page can finish
without holding an entire vault or restarting completed work.
"""
from contextlib import contextmanager
from datetime import datetime, timezone
import base64
import hashlib
import json
import mimetypes
import os
from pathlib import Path, PurePosixPath
import posixpath
import tempfile
from urllib.parse import quote, unquote
from uuid import uuid4

from ..database import local_path
from ._storage import encoded, identity, normalize_scope, operation_lock
from .client import UniverseConflict
from .documents import _relations
from .layout import _safe_name
from .markdown_links import links, title as markdown_title


def _now():
    return datetime.now(timezone.utc).isoformat()


def _signature(path):
    value = path.stat(follow_symlinks=False)
    return [value.st_size, value.st_mtime_ns, value.st_ino, value.st_mode]


def _walk(directory, prefix=""):
    for path in sorted(directory.iterdir(), key=lambda entry: entry.name):
        if path.name in {".obsidian", ".git", ".trash"}:
            continue
        relative = prefix + path.name
        if path.is_dir() and not path.is_symlink():
            yield from _walk(path, relative + "/")
        else:
            yield relative, path


class _VaultLinkResolver:
    def __init__(self, db, key, universe, scope):
        self.db, self.key, self.refs = db, key, {}
        self.universe, self.scope, self.digests = universe, scope, {}

    def _lookup(self, where, target):
        rows = self.db.execute(f"""SELECT path,source_ref_json FROM knowledge_vault_transfer_items
            WHERE transfer_key=:key AND source_ref_json IS NOT NULL AND {where} LIMIT 2""",
            {"key": self.key, "target": target}).fetchall()
        if len(rows) == 1:
            row = rows[0]
            self.refs[row["path"]] = json.loads(row["source_ref_json"])
            return row["path"]
        return None

    def resolve(self, source, link):
        if not link.target:
            return source
        target = link.target.replace("\\", "/")
        direct = target.lstrip("/")
        relative = posixpath.normpath(posixpath.join(posixpath.dirname(source), target))
        for candidate in ((direct, relative) if link.wiki else (relative, direct)):
            found = self._lookup("path=:target", candidate) or self._lookup("path=:target", candidate + ".md")
            if found:
                return found
        return self._lookup("(name=:target OR stem=:target)", target) if "/" not in target else None

    def same_content(self, first, second):
        if first == second:
            return True
        if any(first[key] != second[key] for key in ("origin", "object_id")):
            return False
        missing = [ref for ref in (first, second) if encoded(ref) not in self.digests]
        if missing:
            page = self.universe.request({"op": "read_batch", "scope": self.scope, "refs": missing, "limit": 1})
            for item in page["items"]:
                self.digests[encoded(item["ref"])] = item["object"]["sha256"]
        return self.digests[encoded(first)] == self.digests[encoded(second)]


def _same_files(left, right):
    with left.open("rb") as a, right.open("rb") as b:
        while True:
            first, second = a.read(1024 * 1024), b.read(1024 * 1024)
            if first != second:
                return False
            if not first:
                return True


def _vault_link(relation, vault_id):
    conditions = relation.get("conditions")
    link = conditions.get("vault_link") if isinstance(conditions, dict) else None
    return isinstance(link, dict) and link.get("vault_id") == vault_id


class KnowledgeVaults:
    def __init__(self, knowledge):
        self.knowledge = knowledge
        self.db = knowledge.db
        self.universe = knowledge.universe
        self.documents = knowledge.documents()

    @contextmanager
    def _lock(self, key):
        directory = local_path(self.knowledge.state_path).with_suffix(".vaults")
        with operation_lock(self.knowledge.state_path, directory / (identity(key) + ".lock"),
                            "knowledge-vault", key) as check:
            yield check

    def _root(self):
        root = self.knowledge._workspace_root()
        if root is None:
            raise ValueError("A vault needs the user workspace")
        return Path(root).resolve()

    def _path(self, path):
        if path.startswith("workspace:///"):
            path = unquote(path[len("workspace:///"):])
        relative = PurePosixPath(path)
        root = self._root()
        if (not path or relative.is_absolute() or ".." in relative.parts or "\\" in path
                or not (root / path).resolve().is_relative_to(root)):
            raise ValueError("Choose a directory inside the user workspace")
        return relative.as_posix(), root / relative

    @staticmethod
    def _limits(limit):
        if type(limit) is not int or not 1 <= limit <= 100:
            raise ValueError("Vault page limit must be 1..100")

    def _row(self, key):
        return self.db.execute("SELECT * FROM knowledge_vault_transfers WHERE key=:key", {"key": key}).fetchone()

    def _vault(self, vault_id, scope):
        row = self.db.execute("SELECT * FROM knowledge_vaults WHERE vault_id=:id AND scope_json=:scope AND root=:root",
                              {"id": vault_id, "scope": encoded(scope), "root": str(self._root())}).fetchone()
        if row is None:
            raise KeyError(vault_id)
        return row

    def _begin(self, request, direction):
        scope, command_id, path = request["scope"], request["command_id"], request["path"]
        if not isinstance(command_id, str) or not command_id:
            raise ValueError("A vault transfer requires a command_id")
        key = identity([scope, command_id])
        row = self._row(key)
        if row:
            if row["request_json"] != encoded(request) or row["root"] != str(self._root()):
                raise UniverseConflict("conflict", "This vault command already has a different request")
            return row
        relative, directory = self._path(path)
        if direction == "import":
            if not directory.is_dir():
                raise ValueError("Choose an existing Markdown directory")
            vault = self.db.execute("SELECT * FROM knowledge_vaults WHERE scope_json=:scope AND root=:root AND path=:path",
                {"scope": encoded(scope), "root": str(self._root()), "path": relative}).fetchone()
            vault_id = vault["vault_id"] if vault else "vault_" + uuid4().hex
        else:
            if directory.exists():
                raise UniverseConflict("conflict", "Export to a new directory; the selected path already exists")
            vault_id = request.get("vault_id") or "vault_" + uuid4().hex
            if request.get("vault_id"):
                self._vault(vault_id, scope)
        with self.db.transaction(write=True, owner=("knowledge-vault", key)):
            self.db.execute("""INSERT INTO knowledge_vault_transfers
                (key,command_id,request_json,scope_json,vault_id,direction,root,path,phase,total,updated_at)
                VALUES(:key,:command,:request,:scope,:vault,:direction,:root,:path,'scanning',0,:updated)""",
                {"key": key, "command": command_id, "request": encoded(request), "scope": encoded(scope),
                 "vault": vault_id, "direction": direction, "root": str(self._root()), "path": relative, "updated": _now()})
            if direction == "import":
                self.db.execute("""INSERT INTO knowledge_vaults(vault_id,scope_json,root,path,updated_at,last_transfer_key)
                    VALUES(:id,:scope,:root,:path,:updated,:key) ON CONFLICT(vault_id)
                    DO UPDATE SET updated_at=:updated,last_transfer_key=:key""",
                    {"id": vault_id, "scope": encoded(scope), "root": str(self._root()),
                     "path": relative, "updated": _now(), "key": key})
        return self._row(key)

    def _inventory(self, row, entries):
        key = row["key"]
        with self.db.transaction(write=True, owner=("knowledge-vault", key)):
            self.db.execute("DELETE FROM knowledge_vault_transfer_items WHERE transfer_key=:key", {"key": key})
        batch, total = [], 0
        for total, entry in enumerate(entries, 1):
            batch.append({"key": key, "ordinal": total, **entry})
            if len(batch) == 100:
                self._insert_inventory(batch)
                batch = []
        self._insert_inventory(batch)
        with self.db.transaction(write=True, owner=("knowledge-vault", key)):
            self.db.execute("UPDATE knowledge_vault_transfers SET phase='files',total=:total WHERE key=:key",
                            {"key": key, "total": total})

    def _insert_inventory(self, batch):
        if not batch:
            return
        with self.db.transaction(write=True, owner=("knowledge-vault", batch[0]["key"])):
            for entry in batch:
                name = PurePosixPath(entry["path"])
                self.db.execute("""INSERT INTO knowledge_vault_transfer_items
                    (transfer_key,ordinal,path,name,stem,kind,signature_json,source_ref_json)
                    VALUES(:key,:ordinal,:path,:name,:stem,:kind,:signature,:ref)""",
                    {**entry, "name": name.name, "stem": name.stem})

    def _import_entries(self, directory):
        for relative, path in _walk(directory):
            yield {"path": relative, "kind": "note" if path.suffix.lower() in {".md", ".markdown"} else "material",
                   "signature": encoded(_signature(path)), "ref": None}

    def _member(self, vault, path):
        return self.db.execute("SELECT * FROM knowledge_vault_members WHERE vault_id=:vault AND path=:path",
                               {"vault": vault, "path": path}).fetchone()

    def _remember(self, row, item):
        with self.db.transaction(write=True, owner=("knowledge-vault", row["key"])):
            self.db.execute("""INSERT INTO knowledge_vault_members(vault_id,path,kind,title,ref_json)
                VALUES(:vault,:path,:kind,:title,:ref) ON CONFLICT(vault_id,path)
                DO UPDATE SET kind=:kind,title=:title,ref_json=:ref""",
                {"vault": row["vault_id"], "path": item["path"], "kind": item["kind"],
                 "title": item["title"], "ref": encoded(item["ref"])})

    def _import_file(self, row, entry, scope):
        path = self._root() / row["path"] / entry["path"]
        command = "knowledge-vault:" + row["key"] + ":file:" + str(entry["ordinal"])
        result = {"path": entry["path"], "kind": entry["kind"], "title": path.stem, "ref": None}
        previous = self._member(row["vault_id"], entry["path"])
        record = None
        if previous:
            ref = json.loads(previous["ref_json"])
            record = self.universe.history(ref["object_id"], origin=ref["origin"], scope=scope, limit=1)["items"][0]
        if entry["kind"] == "note":
            saved = self.db.execute("SELECT request_json FROM knowledge_document_commands WHERE key=:key",
                {"key": encoded([scope, command])}).fetchone()
            if saved:
                document = self.documents._save(**json.loads(saved["request_json"]))
                result.update(ref=document["object"]["ref"], title=document["object"]["title"], kind=document["object"]["kind"], status="imported")
                self._remember(row, result)
                return result
        else:
            receipt = self.universe.publication_receipt(command, scope=scope)
            if receipt:
                result.update(ref=receipt["ref"], title=receipt["title"], status="imported")
                self._remember(row, result)
                return result
        if not path.exists():
            return {**result, "status": "missing", "error": "The file was removed after this import began"}
        if path.is_symlink() or not path.is_file() or not path.resolve().is_relative_to(self._root()):
            return {**result, "status": "conflict", "error": "The selected entry is not a regular workspace file"}
        signature = json.loads(entry["signature_json"])
        if _signature(path) != signature:
            return {**result, "status": "conflict", "error": "The file changed after this import began; synchronize again"}
        metadata = {**(record.get("metadata", {}) if record else {}),
                    "vault": {"vault_id": row["vault_id"], "path": entry["path"]}}
        if entry["kind"] == "note":
            body = path.read_bytes().decode("utf-8")
            if _signature(path) != signature:
                return {**result, "status": "conflict", "error": "The file changed while it was being read"}
            title = markdown_title(body, entry["path"])
            if record and self.universe.read_bytes(record["ref"], scope=scope).decode("utf-8") == body and record["title"] == title:
                result.update(ref=record["ref"], title=title, kind=record["kind"], status="unchanged")
            else:
                document = self.documents.adopt_file(scope=scope, command_id=command,
                    path=path.relative_to(self._root()).as_posix(), title=title, text=body, metadata=metadata)
                result.update(ref=document["object"]["ref"], title=document["object"]["title"], kind=document["object"]["kind"], status="imported")
        else:
            with tempfile.TemporaryDirectory(prefix=".vault-import-", dir=local_path(self.knowledge.state_path).parent) as temporary:
                captured = Path(temporary) / path.name
                digest = hashlib.sha256()
                with path.open("rb") as source, captured.open("wb") as target:
                    while chunk := source.read(1024 * 1024):
                        digest.update(chunk)
                        target.write(chunk)
                if _signature(path) != signature:
                    return {**result, "status": "conflict", "error": "The file changed while it was being read"}
                if record and record["sha256"] == digest.hexdigest():
                    result.update(ref=record["ref"], title=record["title"], status="unchanged")
                else:
                    material = self.universe.publish(command_id=command, scope=scope, kind="material", title=path.name,
                        source_path=captured, metadata=metadata, media_type=mimetypes.guess_type(path.name)[0] or "application/octet-stream",
                        object_id=record["ref"]["object_id"] if record else None,
                        expected_version=record["ref"]["version_id"] if record else None)
                    result.update(ref=material["ref"], title=material["title"], status="imported")
        self._remember(row, result)
        return result

    def _link_file(self, row, entry, scope, resolver):
        result = json.loads(entry["result_json"])["files"]
        if result["ref"] is None or result["kind"] not in {"note", "topic"}:
            return result
        document = self.documents.read(result["ref"], scope=scope)
        working = self.documents._file(document["path"])
        if working != document["text"]:
            return {**result, "status": "conflict", "error": "The Markdown changed before links were saved; synchronize again"}
        current = self.documents._latest(result["ref"], scope)
        previous = _relations(current)
        relations = [relation for relation in previous if not _vault_link(relation, row["vault_id"])]
        unresolved = []
        for link in links(document["text"]):
            target = resolver.resolve(entry["path"], link)
            if target is None:
                unresolved.append({"target": link.target, "anchor": link.anchor})
                continue
            if target == entry["path"]:
                continue
            relation = {"predicate": "embeds" if link.embedded else "references", "target": resolver.refs[target],
                        "conditions": {"vault_link": {"vault_id": row["vault_id"], "path": target,
                                                       "source": link.target, "anchor": link.anchor}}, "sources": []}
            # Link-only revisions do not make an unchanged target newly read.
            # Retaining the actual earlier version prevents cyclic notes from
            # creating another pair of versions on every synchronization.
            for older in previous:
                if (older["predicate"] == relation["predicate"] and older.get("conditions") == relation["conditions"]
                        and resolver.same_content(older["target"], relation["target"])):
                    relation["target"] = older["target"]
                    break
            if relation not in relations:
                relations.append(relation)
        metadata = {**current["object"]["metadata"], "vault": {
            "vault_id": row["vault_id"], "path": entry["path"], "unresolved_links": unresolved}}
        if _relations(current) == relations and current["object"]["metadata"] == metadata:
            return {**result, "ref": current["object"]["ref"]}
        revised = self.documents.save(scope=scope, command_id="knowledge-vault:" + row["key"] + ":links:" + str(entry["ordinal"]),
            base_ref=result["ref"], kind=document["object"]["kind"], title=document["object"]["title"], text=document["text"],
            relations=relations, metadata=metadata)
        result = {**result, "ref": revised["object"]["ref"]}
        self._remember(row, result)
        return result

    def _counts(self, row):
        values = self.db.execute("""SELECT COALESCE(SUM(CASE WHEN state>=1 THEN 1 ELSE 0 END),0) AS processed,
            COALESCE(SUM(failed),0) AS conflicts FROM knowledge_vault_transfer_items WHERE transfer_key=:key""",
            {"key": row["key"]}).fetchone()
        return values["processed"], values["conflicts"]

    def _advance(self, row):
        key, phase = row["key"], row["phase"]
        if phase == "files" and not self.db.execute("SELECT 1 FROM knowledge_vault_transfer_items WHERE transfer_key=:key AND state=0 LIMIT 1", {"key": key}).fetchone():
            phase = "links" if row["direction"] == "import" else "complete"
        if phase == "links" and not self.db.execute("SELECT 1 FROM knowledge_vault_transfer_items WHERE transfer_key=:key AND state<2 LIMIT 1", {"key": key}).fetchone():
            phase = "complete"
        if phase != row["phase"]:
            with self.db.transaction(write=True, owner=("knowledge-vault", key)):
                self.db.execute("UPDATE knowledge_vault_transfers SET phase=:phase,updated_at=:now WHERE key=:key",
                                {"key": key, "phase": phase, "now": _now()})
                if phase == "complete" and row["direction"] == "import":
                    self.db.execute("""DELETE FROM knowledge_vault_members WHERE vault_id=:vault AND NOT EXISTS
                        (SELECT 1 FROM knowledge_vault_transfer_items i WHERE i.transfer_key=:key
                         AND i.path=knowledge_vault_members.path)""", {"vault": row["vault_id"], "key": key})
        return self._row(key)

    def _view(self, row, items=()):
        processed, conflicts = self._counts(row)
        phase = "files" if row["phase"] == "scanning" else row["phase"]
        pending = self.db.execute("SELECT MIN(ordinal) AS first FROM knowledge_vault_transfer_items WHERE transfer_key=:key AND state<:state",
                                 {"key": row["key"], "state": 2 if phase == "links" else 1}).fetchone()
        cursor = f"{phase}:{pending['first'] - 1}" if row["phase"] in {"files", "links"} and pending["first"] is not None else None
        request = json.loads(row["request_json"])
        vault_id = row["vault_id"] if row["direction"] == "import" or request.get("vault_id") else None
        return {"vault_id": vault_id, "path": row["path"], "status": "running" if phase != "complete" else "partial" if conflicts else "ready",
                "phase": phase, "items": list(items), "processed": processed, "total": row["total"],
                "conflicts": conflicts, "next_cursor": cursor}

    def _page(self, row, scope, cursor, limit, check):
        phase, after = row["phase"], 0
        if cursor is not None:
            phase, _, position = cursor.partition(":")
            if phase not in {"files", "links"} or not position.isdecimal():
                raise ValueError("Invalid vault continuation cursor")
            after = int(position)
        if phase == "complete":
            return self._view(row)
        if phase == "links" and row["direction"] != "import":
            raise ValueError("Export has no link indexing phase")
        if phase == "links" and row["phase"] == "files":
            raise ValueError("Import every file before resolving vault links")
        entries = self.db.execute("""SELECT * FROM knowledge_vault_transfer_items
            WHERE transfer_key=:key AND ordinal>:after ORDER BY ordinal LIMIT :limit""",
            {"key": row["key"], "after": after, "limit": limit}).fetchall()
        resolver = _VaultLinkResolver(self.db, row["key"], self.universe, scope) if phase == "links" else None
        items = []
        for entry in entries:
            check()
            saved = json.loads(entry["result_json"]) if entry["result_json"] else {}
            if phase in saved:
                result = saved[phase]
            else:
                try:
                    if row["direction"] == "export":
                        result = self._export_file(row, entry, scope)
                    elif phase == "links":
                        result = self._link_file(row, entry, scope, resolver)
                    else:
                        result = self._import_file(row, entry, scope)
                except (UniverseConflict, UnicodeDecodeError, FileNotFoundError) as error:
                    result = {"path": entry["path"], "title": PurePosixPath(entry["path"]).stem,
                              "kind": entry["kind"], "ref": saved.get("files", {}).get("ref"),
                              "status": "conflict", "error": str(error)}
                saved[phase] = result
                with self.db.transaction(write=True, owner=("knowledge-vault", row["key"])):
                    self.db.execute("""UPDATE knowledge_vault_transfer_items SET result_json=:result,state=:state,
                        source_ref_json=COALESCE(source_ref_json,:ref),failed=:failed WHERE transfer_key=:key AND ordinal=:ordinal""",
                        {"key": row["key"], "ordinal": entry["ordinal"], "result": encoded(saved),
                         "ref": encoded(result["ref"]) if result["ref"] else None,
                         "failed": int(result["status"] in {"missing", "conflict"}),
                         "state": 2 if phase == "links" or row["direction"] == "export" else 1})
            items.append(result)
        return self._view(self._advance(row), items)

    def import_directory(self, *, scope, command_id, path, cursor=None, limit=50):
        self._limits(limit)
        scope = normalize_scope(scope)
        path, directory = self._path(path)
        request = {"scope": scope, "command_id": command_id, "path": path, "direction": "import"}
        key = identity([scope, command_id])
        with self._lock("path:" + encoded([scope, str(self._root()), path])):
            with self._lock(key) as check:
                row = self._begin(request, "import")
                if row["phase"] == "scanning":
                    self._inventory(row, self._import_entries(directory))
                    row = self._row(key)
                return self._page(row, scope, cursor, limit, check)

    def _export_entries(self, request):
        scope = request["scope"]
        if request.get("vault_id"):
            rows = self.db.execute("SELECT path,kind,ref_json FROM knowledge_vault_members WHERE vault_id=:vault ORDER BY path",
                                   {"vault": request["vault_id"]})
            for row in rows:
                ref = json.loads(row["ref_json"])
                record = self.universe.history(ref["object_id"], origin=ref["origin"], scope=scope, limit=1)["items"][0]
                yield {"path": row["path"], "kind": row["kind"], "signature": None, "ref": encoded(record["ref"])}
            return
        used = set()
        for ref in request["refs"]:
            record = self.universe.read(ref, scope=scope, limit=1)["object"]
            if record["kind"] not in {"note", "topic"}:
                raise ValueError("Select notes or topics to export as a vault")
            name = _safe_name(record["title"])
            name = name if name.lower().endswith(".md") else name + ".md"
            candidate, number = name, 1
            while candidate in used:
                number += 1
                candidate = str(PurePosixPath(name).with_suffix("")) + f" ({number}).md"
            used.add(candidate)
            yield {"path": candidate, "kind": record["kind"], "signature": None, "ref": encoded(ref)}

    def _export_file(self, row, entry, scope):
        ref = json.loads(entry["source_ref_json"])
        page = self.universe.read(ref, scope=scope, limit=65536)
        record = page["object"]
        root = self._root() / row["path"]
        target = root / entry["path"]
        if not target.resolve().is_relative_to(root.resolve()) or target.is_symlink():
            raise UniverseConflict("conflict", "The export file no longer belongs to the selected directory")
        target.parent.mkdir(parents=True, exist_ok=True)
        with tempfile.NamedTemporaryFile(dir=target.parent, prefix=".aros-vault-", delete=False) as stream:
            staged = Path(stream.name)
            try:
                while True:
                    stream.write(base64.b64decode(page["data_base64"], validate=True))
                    if page["next_offset"] is None:
                        break
                    page = self.universe.read(ref, scope=scope, offset=page["next_offset"], limit=65536)
                stream.flush()
                stream.close()
                try:
                    os.link(staged, target)
                except FileExistsError:
                    if not target.is_file() or not _same_files(target, staged):
                        raise UniverseConflict("conflict", "The exported file was edited; choose a new destination") from None
            finally:
                staged.unlink(missing_ok=True)
        return {"path": entry["path"], "title": record["title"], "kind": entry["kind"], "ref": ref, "status": "imported"}

    def export(self, *, scope, command_id, path, vault_id=None, refs=None, cursor=None, limit=50):
        self._limits(limit)
        if bool(vault_id) == bool(refs):
            raise ValueError("Export one registered vault or a list of note/topic references")
        scope = normalize_scope(scope)
        path, _ = self._path(path)
        request = {"scope": scope, "command_id": command_id, "path": path, "direction": "export"}
        request.update({"vault_id": vault_id} if vault_id else {"refs": refs})
        key = identity([scope, command_id])
        with self._lock("path:" + encoded([scope, str(self._root()), path])):
            with self._lock(key) as check:
                row = self._begin(request, "export")
                if row["phase"] == "scanning":
                    self._inventory(row, self._export_entries(request))
                    (self._root() / path).mkdir(parents=True, exist_ok=True)
                    row = self._row(key)
                return self._page(row, scope, cursor, limit, check)

    def list(self, *, scope, cursor=None, limit=50):
        self._limits(limit)
        scope = normalize_scope(scope)
        rows = self.db.execute("""SELECT * FROM knowledge_vaults WHERE scope_json=:scope AND root=:root AND vault_id>:after
            ORDER BY vault_id LIMIT :limit""", {"scope": encoded(scope), "root": str(self._root()), "after": cursor or "", "limit": limit + 1}).fetchall()
        items = []
        for row in rows[:limit]:
            transfer = self._row(row["last_transfer_key"]) if row["last_transfer_key"] else None
            view = self._view(transfer) if transfer else None
            if view:
                view = {key: view[key] for key in ("status", "phase", "processed", "total", "conflicts", "next_cursor")}
                view.update(command_id=transfer["command_id"], direction=transfer["direction"])
            total = self.db.execute("SELECT COUNT(*) AS total FROM knowledge_vault_members WHERE vault_id=:vault", {"vault": row["vault_id"]}).fetchone()["total"]
            items.append({"vault_id": row["vault_id"], "path": row["path"], "total": total, "updated_at": row["updated_at"], "last_transfer": view})
        return {"items": items, "next_cursor": rows[limit - 1]["vault_id"] if len(rows) > limit else None}

    def results(self, *, scope, command_id, cursor=None, limit=50, errors_only=False):
        """Read retained outcomes without resuming the import or opening files."""
        self._limits(limit)
        scope = normalize_scope(scope)
        key = identity([scope, command_id])
        row = self._row(key)
        if row is None or row["root"] != str(self._root()):
            raise KeyError(command_id)
        if cursor is not None and (not isinstance(cursor, str) or not cursor.isdecimal()):
            raise ValueError("Invalid vault result cursor")
        after = int(cursor or 0)
        if after > row["total"]:
            raise ValueError("The vault result cursor exceeds this operation")
        condition = " AND failed=1" if errors_only else ""
        entries = self.db.execute(f"""SELECT ordinal,result_json FROM knowledge_vault_transfer_items
            WHERE transfer_key=:key AND ordinal>:after AND result_json IS NOT NULL{condition}
            ORDER BY ordinal LIMIT :limit""", {"key": key, "after": after, "limit": limit + 1}).fetchall()
        items = []
        for entry in entries[:limit]:
            result = json.loads(entry["result_json"])
            items.append(result.get("links", result["files"]))
        return {"items": items, "next_cursor": str(entries[limit - 1]["ordinal"]) if len(entries) > limit else None}


def obsidian_uri(*, vault, path=None):
    value = "obsidian://open?vault=" + quote(vault, safe="")
    return value + "&file=" + quote(path, safe="") if path else value
