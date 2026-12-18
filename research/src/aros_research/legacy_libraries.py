"""Read-only v08 library transfer into native Universe and extension stores."""
from __future__ import annotations

import json
import os
from pathlib import Path
import shutil
import tempfile

from .database import StorageConfig, connect, migrate
from .storage.heads import HEADS
from .knowledge._storage import atomic_json, encoded, exclusive, identity, normalize_scope


COLLECTIONS = {"Knowledge": None, "Skills": "skill", "MCP": "mcp", "Plugins": "plugin"}
PRIVATE = {".credentials", ".ssh", ".aws", ".netrc", "credentials", "id_rsa", "id_ed25519"}


class LibraryImport:
    def __init__(self, data_dir, universe, *, storage=None):
        self.data_dir = Path(data_dir).resolve()
        self.storage = storage or StorageConfig()
        self.root = self.data_dir / "imports"
        self.root.mkdir(parents=True, exist_ok=True)
        self.universe = universe
        self.db = connect(self.storage.target(self.root / "libraries.sqlite", "libraries"))
        migrate(self.db, HEADS["libraries"])

    def close(self):
        self.db.close()

    def run(self, source, *, workspace_root, scope, command_id,
            collections=tuple(COLLECTIONS), destination=None):
        result = self._import(source, workspace_root=workspace_root, scope=scope, command_id=command_id,
                              collections=collections, destination=destination)
        return self.organize(result, workspace_root=workspace_root)

    def _import(self, source, *, workspace_root, scope, command_id,
                collections, destination):
        source, workspace = Path(source).resolve(), Path(workspace_root).resolve()
        if not source.is_dir():
            raise ValueError("The v08 user directory does not exist")
        collections = sorted(set(collections))
        if not command_id or not collections or set(collections) - COLLECTIONS.keys():
            raise ValueError("Select Knowledge, Skills, MCP or Plugins and a command_id")
        if source == workspace or workspace.is_relative_to(source) or self.root.is_relative_to(source):
            raise ValueError("The imported workspace and import state must be outside the v08 user directory")
        target = (workspace / (destination or f"Knowledge/materials/imports/v08/{source.name}")).resolve()
        if target == workspace or not target.is_relative_to(workspace):
            raise ValueError("Import destination must be a directory inside the new workspace")
        scope = normalize_scope(scope)
        request = dict(source=str(source), workspace=str(workspace), scope=scope,
                       collections=collections, destination=str(target), command_id=command_id)
        key = identity([scope, command_id])
        # Only duplicate deliveries of this import share a lock. Other users
        # and imports can copy, publish and install independently.
        with exclusive(self.root / "locks" / (key + ".lock")):
            with self.db.transaction(write=True, owner=("library_import", key)):
                row = self.db.execute("SELECT * FROM library_imports WHERE id=:id", {"id": key}).fetchone()
                if row and destination is None:
                    # The accepted command retains its original destination,
                    # including imports started before the workspace upgrade.
                    target = Path(json.loads(row["request"])["destination"])
                    request["destination"] = str(target)
                if row and row["request"] != encoded(request):
                    raise ValueError("Import command already identifies another source or destination")
                if row and row["result"]:
                    return json.loads(row["result"])
                if row is None:
                    self.db.execute("INSERT INTO library_imports(id,request,result) VALUES(:id,:request,NULL)",
                                    {"id": key, "request": encoded(request)})
            # File capture and external publications never hold a SQL owner
            # transaction. Their command identities survive a lost receipt.
            snapshot = self._capture(source, target, collections, request)
            items = []
            if "Knowledge" in collections:
                items.extend(self._knowledge(key, target, scope))
            for collection in collections:
                if COLLECTIONS[collection]:
                    items.extend(self._packages(key, target, workspace, collection))
            result = {"command_id": command_id, "scope": scope,
                      "destination": target.relative_to(workspace).as_posix(),
                      "status": "partial" if snapshot["omitted"] or any(item["status"] != "imported" for item in items) else "completed",
                      "collections": snapshot["collections"], "omitted": snapshot["omitted"], "items": items}
            with self.db.transaction(write=True, owner=("library_import", key)):
                saved = self.db.execute("SELECT result FROM library_imports WHERE id=:id", {"id": key}).fetchone()[0]
                if saved is not None:
                    return json.loads(saved)
                self.db.execute("UPDATE library_imports SET result=:result WHERE id=:id",
                                {"result": encoded(result), "id": key})
                return result

    def _capture(self, source, target, collections, request):
        marker = target / ".aros-library-import.json"
        if target.exists():
            if not marker.is_file():
                raise ValueError("Import destination contains unrelated files")
            snapshot = json.loads(marker.read_text(encoding="utf-8"))
            if snapshot["request"] != request:
                raise ValueError("Import destination belongs to another import")
            return snapshot
        target.parent.mkdir(parents=True, exist_ok=True)
        stage = Path(tempfile.mkdtemp(prefix=".library-import-", dir=target.parent))
        snapshot = {"request": request, "collections": [], "omitted": [], "source_collections": {}}

        def ignore(directory, names):
            ignored = []
            for name in names:
                path = Path(directory) / name
                reason = None
                if path.is_symlink():
                    reason = "link_not_copied"
                elif name.casefold() in PRIVATE or name == ".env" or (name.startswith(".env.") and not name.endswith((".example", ".sample", ".template"))):
                    reason = "credential_file_not_copied"
                if reason:
                    ignored.append(name)
                    snapshot["omitted"].append({"path": path.relative_to(source).as_posix(), "reason": reason})
            return ignored

        try:
            for collection in collections:
                origin = source / collection
                if collection == "MCP" and not origin.exists() and not origin.is_symlink():
                    origin = source / "MCP_Servers"
                if not origin.exists():
                    continue
                if origin.is_symlink() or not origin.is_dir():
                    snapshot["omitted"].append({"path": collection, "reason": "collection_is_not_a_directory"})
                    continue
                shutil.copytree(origin, stage / collection, ignore=ignore)
                snapshot["collections"].append(collection)
                snapshot["source_collections"][collection] = origin.name
            atomic_json(stage / marker.name, snapshot)
            try:
                stage.rename(target)
            except OSError:
                if not marker.is_file() or json.loads(marker.read_text(encoding="utf-8"))["request"] != request:
                    raise
            return snapshot
        finally:
            if stage.exists():
                shutil.rmtree(stage)

    def _item(self, key, name, perform, *, retry_pending=False):
        row = self.db.execute("SELECT result FROM library_import_items WHERE import_id=:import AND name=:name",
                              {"import": key, "name": name}).fetchone()
        if row and not (retry_pending and json.loads(row[0]).get("status") == "pending"):
            return json.loads(row[0])
        result = perform()
        with self.db.transaction(write=True, owner=("library_import", key)):
            # Another delivery can finish the same external idempotent command
            # while this one is outside SQL. Its durable receipt remains owner.
            if row:
                self.db.execute("""UPDATE library_import_items SET result=:result
                    WHERE import_id=:import AND name=:name AND result=:previous""",
                    {"import": key, "name": name, "result": encoded(result), "previous": row[0]})
            else:
                self.db.execute("""INSERT INTO library_import_items(import_id,name,result)
                    VALUES(:import,:name,:result) ON CONFLICT(import_id,name) DO NOTHING""",
                    {"import": key, "name": name, "result": encoded(result)})
            saved = self.db.execute("SELECT result FROM library_import_items WHERE import_id=:import AND name=:name",
                                    {"import": key, "name": name}).fetchone()[0]
            return json.loads(saved)

    def _knowledge(self, key, target, scope):
        root = target / "Knowledge"
        if not root.is_dir():
            return []
        files = sorted((path for path in root.rglob("*") if path.is_file()),
                       key=lambda path: (path.name != "object.md", path.as_posix()))
        objects, results = {}, []
        for path in files:
            relative = path.relative_to(target).as_posix()
            object_root = next((parent for parent in path.parents
                                if parent != target and parent.is_relative_to(root) and (parent / "object.md").is_file()), None)
            parent_ref = objects.get(object_root)

            def publish():
                metadata = {}
                if path.name == "object.md" and (path.parent / "metadata.json").is_file():
                    try:
                        metadata = json.loads((path.parent / "metadata.json").read_text(encoding="utf-8"))
                    except (ValueError, UnicodeError):
                        pass  # Original metadata bytes are imported as a separate asset.
                title = metadata.get("title") if isinstance(metadata, dict) else None
                published = self.universe.publish(command_id=f"v08-library:{key}:{relative}", scope=scope,
                    kind="material" if path.name == "object.md" else "knowledge_asset", title=title or relative,
                    source_path=path, metadata=self._metadata(relative, metadata),
                    sources=[{"format": "qiushi-v08", "path": relative}],
                    relations=[{"predicate": "part_of", "target": parent_ref}] if parent_ref else [])
                return {"path": relative, "status": "imported", "ref": published["ref"]}

            result = self._item(key, relative, publish)
            results.append(result)
            if path.name == "object.md":
                objects[path.parent] = result["ref"]
        return results

    @staticmethod
    def _metadata(relative, legacy):
        from .knowledge import layout
        metadata = {"legacy_path": relative, "legacy_metadata": legacy}
        if not relative.endswith("/object.md"):
            return metadata
        if isinstance(legacy, dict):
            metadata.update({name: legacy[name] for name in ("category", "source_type", "source_url", "doi", "authors", "year")
                             if legacy.get(name) is not None})
        parts = Path(relative).parts
        if "category" not in metadata and len(parts) > 3 and parts[1] == "objects":
            metadata["category"] = parts[2]
        metadata["category"] = layout.category({"metadata": metadata})
        return metadata

    def organize(self, result, *, workspace_root):
        from .knowledge import layout
        from .knowledge.documents import document_lock
        from .knowledge.files import MaterialFiles

        materials = [item for item in result["items"] if item["path"].endswith("/object.md") and item.get("ref")]
        if not materials:
            return result
        workspace = Path(workspace_root).resolve()
        target = workspace / result["destination"]
        scope = result["scope"]
        key = identity([scope, result["command_id"]])
        state = self.storage.target(self.data_dir / "knowledge.sqlite", "knowledge")
        db = connect(state)
        try:
            migrate(db, HEADS["knowledge"])
        finally:
            db.close()
        files = MaterialFiles(self.universe, state, workspace)
        organized = []
        with exclusive(self.root / "locks" / (key + ".lock")):
            for item in materials:
                relative = item["path"]

                def perform():
                    record = self.universe.read(item["ref"], scope=scope, limit=1)["object"]
                    metadata = {**record.get("metadata", {}),
                                **self._metadata(relative, record.get("metadata", {}).get("legacy_metadata", {}))}
                    if metadata != record.get("metadata"):
                        command = f"v08-library-layout:{key}:{relative}"
                        published = self.universe.publication_receipt(command, scope=scope)
                        if published is None:
                            published = self.universe.publish(command_id=command, scope=scope, kind=record["kind"],
                                title=record["title"], text=self.universe.read_bytes(item["ref"], scope=scope).decode("utf-8"),
                                media_type=record["media_type"], metadata=metadata, sources=record.get("sources", []),
                                relations=record.get("relations", []), object_id=item["ref"]["object_id"],
                                expected_version=item["ref"]["version_id"])
                        record = self.universe.read(published["ref"], scope=scope, limit=1)["object"]
                    origin = target / relative

                    def reserve():
                        with document_lock(state, "document-paths:" + str(workspace)) as check:
                            parent = workspace / "Knowledge" / layout.category(record)
                            parent.mkdir(parents=True, exist_ok=True)
                            name = layout.material_name(record)
                            occupied = {path.name.casefold() for path in parent.iterdir()}
                            suffix = 1
                            while (name if suffix == 1 else f"{name} ({suffix})").casefold() in occupied:
                                suffix += 1
                            destination = parent / (name if suffix == 1 else f"{name} ({suffix})")
                            check()
                            destination.mkdir()
                            return {"directory": destination.relative_to(workspace).as_posix()}

                    placement = self._item(key, "layout-path:" + relative, reserve)
                    destination = workspace / placement["directory"]
                    pending = False
                    if not origin.parent.is_symlink():
                        if origin.parent.is_dir():
                            alias = origin.parent.with_name(".aros-library-link-" + identity([key, relative])[:20])
                            try:
                                if not alias.is_symlink():
                                    alias.symlink_to(os.path.relpath(destination, origin.parent.parent), target_is_directory=True)
                                if alias.resolve() != destination.resolve():
                                    raise ValueError("Temporary library link belongs to another directory")
                            except OSError:
                                pending = True
                            if not pending:
                                if destination.exists():
                                    destination.rmdir()
                                origin.parent.rename(destination)
                                try:
                                    alias.replace(origin.parent)
                                except OSError:
                                    destination.rename(origin.parent)
                                    alias.unlink(missing_ok=True)
                                    pending = True
                        else:
                            try:
                                origin.parent.symlink_to(os.path.relpath(destination, origin.parent.parent), target_is_directory=True)
                            except OSError:
                                destination.rename(origin.parent)
                                pending = True
                    if not pending and origin.parent.resolve() != destination.resolve():
                        raise ValueError("Imported material path belongs to another directory")
                    if not pending:
                        files.relocate_directory(origin.parent.relative_to(workspace).as_posix(), placement["directory"])
                    selected = origin.parent if pending else destination
                    bound = files.publish(record, scope=scope, source_path=selected / origin.name)
                    return {"legacy_path": relative, "category": layout.category(record), "ref": record["ref"],
                            "file": bound["file"], "directory": selected.relative_to(workspace).as_posix(),
                            "status": "pending" if pending else "organized"}

                organized.append(self._item(key, "layout:" + relative, perform, retry_pending=True))
        return {**result, "organization": {"version": 1, "materials": organized}}

    def _packages(self, key, target, workspace, collection):
        from aros_extensions import PackageError
        from .extensions import install
        root = target / collection
        if not root.is_dir():
            return []
        results = []
        for path in sorted(root.iterdir()):
            relative = path.relative_to(target).as_posix()

            def register():
                try:
                    receipt = install(workspace, path, kind=COLLECTIONS[collection], name=path.name,
                                      command_id=f"v08-library:{key}:{relative}")
                    return {"path": relative, "status": "imported", "package": receipt}
                except PackageError as error:
                    return {"path": relative, "status": "preserved", "reason": str(error)}

            results.append(self._item(key, relative, register))
        return results
