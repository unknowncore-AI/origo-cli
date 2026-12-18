"""Versioned Skill/MCP/plugin trees with recoverable installation and edit preservation."""
from __future__ import annotations

from contextlib import ExitStack, contextmanager
import base64
import codecs
import hashlib
import json
import os
from pathlib import Path, PurePosixPath
import re
import shutil
import sqlite3
import stat
import time
import uuid
from typing import Any

from .metadata import read_metadata
from .research_environments import environment_metadata, installed_metadata, software_identity
from .layout import (ENVIRONMENT_PATH, PACKAGE_PATHS, STORE_PATH, package_location, workspace_of_store,
                     _metadata_parent, _relocate, _remove_tree)
from .database import connect as connect_database


class PackageError(ValueError):
    pass


class PackageConflict(PackageError):
    pass


class PackageUnavailable(PackageError):
    pass


_COLLECTIONS = {"skill": "Skills", "mcp": "MCP", "plugin": "Plugins"}
_MARKERS = {"skill": ("SKILL.md",), "mcp": ("MCP.md", "manifest.json", "server.py"), "plugin": ("plugin.json", "manifest.json")}
_SECRET_KEYS = {"api_key", "apikey", "access_token", "refresh_token", "password", "client_secret", "private_key", "secret", "token"}
_PRIVATE_NAMES = {".git", ".ssh", ".aws", ".credentials", "credentials", "id_rsa", "id_ed25519", ".netrc"}


def _json(value: Any) -> str:
    return json.dumps(value, sort_keys=True, ensure_ascii=False, separators=(",", ":"), allow_nan=False)


def workspace_installation_receipt(receipt: dict[str, Any], *, store_root: str = STORE_PATH) -> dict[str, Any]:
    """Expose a product installation receipt relative to its user workspace.

    Only working paths may be workspace-based. Version archives always remain
    relative to the Extensions metadata store, including in original receipts.
    """
    value = dict(receipt)
    base = value.pop("working_copy_base", "store")
    if base not in {"store", "workspace"}:
        raise PackageError("unknown working-copy path base")
    prefix = PurePosixPath(store_root) if base == "store" else PurePosixPath()
    path = (prefix / value["path"]).as_posix()
    value.update(path=path, package_path=path,
                 version_path=(PurePosixPath(store_root) / value["version_path"]).as_posix(),
                 store_root=store_root, relative_to="workspace", files_relative_to="package")
    return value


def _identity(kind: str, name: str) -> None:
    if kind not in _COLLECTIONS or not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,127}", name):
        raise PackageError("provide skill/mcp/plugin and a simple package name")


def _skill_name(entrypoint: str) -> str:
    method = PurePosixPath(entrypoint)
    if method.name == "SKILL.md":
        method = method.parent
    if method.parts[:1] == ("skills",):
        method = PurePosixPath(*method.parts[1:])
    return method.as_posix() if method.as_posix() != "." else entrypoint


def _check_config(value: Any) -> None:
    if isinstance(value, dict):
        for key, item in value.items():
            if key.casefold() in _SECRET_KEYS and item not in (None, ""):
                env_ref = isinstance(item, str) and re.fullmatch(r"(?:\$\{[A-Za-z_][A-Za-z0-9_]*\}|\$[A-Za-z_][A-Za-z0-9_]*|env:[A-Za-z_][A-Za-z0-9_]*)", item)
                env_object = isinstance(item, dict) and set(item) == {"env"} and isinstance(item["env"], str)
                secret_reference = (isinstance(item, dict) and set(item) <= {"reference", "prefix"}
                                    and isinstance(item.get("reference"), str)
                                    and re.fullmatch(r"(?:env:[A-Za-z_][A-Za-z0-9_]*|connection:.+)", item["reference"])
                                    and isinstance(item.get("prefix", ""), str))
                if not env_ref and not env_object and not secret_reference:
                    raise PackageError("literal credentials are not package assets; use credential references")
            _check_config(item)
    elif isinstance(value, list):
        for item in value:
            _check_config(item)


def _tree(root: Path) -> list[dict[str, Any]]:
    if root.is_symlink() or not root.is_dir():
        raise PackageError("package root must be a real directory")
    entries = []
    for path in sorted(root.rglob("*")):
        relative = path.relative_to(root).as_posix()
        info = path.lstat()
        if stat.S_ISLNK(info.st_mode) or not (stat.S_ISREG(info.st_mode) or stat.S_ISDIR(info.st_mode)):
            raise PackageError(f"package contains a link or special file: {relative}")
        if any(part.casefold() in _PRIVATE_NAMES for part in path.relative_to(root).parts):
            raise PackageError(f"private host/control path is not a package asset: {relative}")
        if path.name == ".env" or (path.name.startswith(".env.") and path.suffix not in {".example", ".sample", ".template"}):
            raise PackageError("local environment credentials must not be installed as package files")
        entry = {"path": relative, "mode": stat.S_IMODE(info.st_mode), "kind": "directory" if path.is_dir() else "file"}
        if path.is_file():
            content = path.read_bytes()
            if re.search(rb"-----BEGIN (?:[A-Z0-9 ]+ )?PRIVATE KEY-----", content):
                raise PackageError("private key material is not a package asset")
            entry.update(sha256=hashlib.sha256(content).hexdigest(), size_bytes=len(content))
        entries.append(entry)
    return entries


def _content_manifest(source: str | Path, *, kind: str, name: str) -> dict[str, Any]:
    _identity(kind, name)
    entries = _tree(Path(source))
    digest = hashlib.sha256(_json(entries).encode()).hexdigest()
    return {"kind": kind, "name": name, "digest": digest, "entries": entries}


def validate_package(source: str | Path, *, kind: str, name: str) -> dict[str, Any]:
    content = _content_manifest(source, kind=kind, name=name)
    root = Path(source)
    markers = _MARKERS[kind]
    if not any((root / marker).is_file() for marker in markers):
        raise PackageError(f"{kind} package requires one of {', '.join(markers)}")
    for filename in ("plugin.json", "manifest.json"):
        if (root / filename).is_file():
            try:
                manifest = json.loads((root / filename).read_text(encoding="utf-8"))
            except (ValueError, UnicodeError) as error:
                raise PackageError(f"invalid {filename}") from error
            if not isinstance(manifest, dict) or manifest.get("name", name) != name:
                raise PackageError("package manifest name must match its installed name")
            _check_config({key: value for key, value in manifest.items()
                           if key.casefold() in _SECRET_KEYS or key in {"connection", "connections", "mcpServers"}})
    return content


class ExtensionStore:
    def __init__(self, root: str | Path, *, working_root: str | Path | None = None,
                 read_only: bool = False, create_working: bool = True):
        self.root = Path(root).absolute()
        self.read_only = read_only
        self.working_root = Path(working_root).absolute() if working_root is not None else self.root
        if self.working_root not in {self.root, workspace_of_store(self.root)}:
            raise PackageError("working_root must be the store or its containing workspace")
        self.workspace = workspace_of_store(self.root)
        self._storage = ExitStack()
        try:
            self._open_store(create_working=create_working)
        except BaseException:
            self._storage.close()
            raise

    def _open_store(self, *, create_working):
        database = self.root / "extensions.sqlite3"
        self._storage.enter_context(_metadata_parent(
            self.workspace, database, create=not self.read_only, resolve_parent=False))
        directories = ([self.working_root / name for name in _COLLECTIONS.values()]
                       if self.working_root == self.root else
                       [self.working_root / name for name in (*PACKAGE_PATHS.values(), ENVIRONMENT_PATH)])
        directories.extend(self.root / name for name in (".versions", ".staging"))
        for path in directories:
            if self.read_only or not create_working and path.name not in {".versions", ".staging"}:
                continue
            with _metadata_parent(self.workspace, path / ".entry", create=True, resolve_parent=False):
                pass
        if database.is_symlink():
            raise PackageError("extension database cannot be a symlink")
        self.db = connect_database(database, read_only=self.read_only)
        self._storage.callback(self.db.close)
        self.db.row_factory = sqlite3.Row
        if self.read_only:
            return
        self.db.execute("PRAGMA journal_mode=WAL")
        self.db.executescript("""
            CREATE TABLE IF NOT EXISTS installed(kind TEXT, name TEXT, receipt TEXT NOT NULL, PRIMARY KEY(kind,name));
            CREATE TABLE IF NOT EXISTS history(kind TEXT, name TEXT, revision TEXT, receipt TEXT NOT NULL, PRIMARY KEY(kind,name,revision));
            CREATE TABLE IF NOT EXISTS operations(operation_id TEXT PRIMARY KEY, request TEXT NOT NULL, pending TEXT, result TEXT);
            CREATE INDEX IF NOT EXISTS history_content ON history(kind,name,json_extract(receipt,'$.digest'));
        """)

    def close(self) -> None:
        self._storage.close()

    @contextmanager
    def _transaction(self):
        self.db.execute("BEGIN IMMEDIATE")
        try:
            yield
            self.db.commit()
        except BaseException:
            self.db.rollback()
            raise

    def current(self, kind: str, name: str) -> dict[str, Any] | None:
        _identity(kind, name)
        row = self.db.execute("SELECT receipt FROM installed WHERE kind=? AND name=?", (kind, name)).fetchone()
        return json.loads(row[0]) if row else None

    def installation_operation(self, receipt: dict[str, Any]) -> dict[str, Any] | None:
        """Return the installation that produced this version, if it was installed."""
        row = self.db.execute(
            "SELECT operation_id,request FROM operations WHERE json_extract(result,'$.kind')=? "
            "AND json_extract(result,'$.name')=? AND json_extract(result,'$.revision')=? "
            "AND json_extract(request,'$.source') IS NOT NULL LIMIT 1",
            (receipt["kind"], receipt["name"], receipt["revision"])).fetchone()
        return {"operation_id": row["operation_id"], "request": json.loads(row["request"])} if row else None

    def installation_source(self, receipt: dict[str, Any]) -> str | None:
        operation = self.installation_operation(receipt)
        return operation["request"]["source"] if operation else None

    def history(self, kind: str, name: str) -> list[dict[str, Any]]:
        _identity(kind, name)
        rows = self.db.execute("SELECT receipt FROM history WHERE kind=? AND name=? ORDER BY rowid", (kind, name)).fetchall()
        return [json.loads(row[0]) for row in rows]

    def discover(self, *, kind: str | None = None, name: str | None = None,
                 offset: int = 0, limit: int = 20, environment: bool | None = None) -> dict[str, Any]:
        """List installed packages with bounded, live entrypoint previews, not executable tools."""
        if kind is not None and kind not in _COLLECTIONS:
            raise PackageError("kind must be skill, mcp or plugin")
        if name is not None:
            _identity(kind, name)
        self._page(offset, limit, 100)
        sql = "SELECT receipt FROM installed WHERE (? IS NULL OR kind=?) AND (? IS NULL OR name=?) ORDER BY kind,name"
        args = (kind, kind, name, name)
        if environment is None:
            rows = [(json.loads(row[0]), None) for row in self.db.execute(sql + " LIMIT ? OFFSET ?", (*args, limit + 1, offset))]
        else:
            rows, skipped = [], 0
            for row in self.db.execute(sql, args):
                receipt = json.loads(row[0])
                metadata = self._catalog_item(receipt)
                if ("environment" in metadata) != environment:
                    continue
                if skipped < offset:
                    skipped += 1
                    continue
                rows.append((receipt, metadata))
                if len(rows) > limit:
                    break
        items = []
        for receipt, metadata in rows[:limit]:
            item = {**self._view(receipt, None), "entrypoints": [], "preview": None, "content_status": "unavailable"}
            try:
                receipt, root = self._package(receipt["kind"], receipt["name"], None)
                item.update(self._view(receipt, None))
                for marker in _MARKERS[receipt["kind"]]:
                    if not (root / marker).exists():
                        continue
                    path = self._content_path(root, marker)
                    if path.is_file():
                        item["entrypoints"].append(marker)
                if not item["entrypoints"]:
                    raise PackageError("package entrypoint is missing")
                item["preview"] = self.read(receipt["kind"], receipt["name"], item["entrypoints"][0], limit=2048)
                metadata = metadata or self._catalog_item(receipt)
                item.update({field: metadata[field] for field in ("display_name", "description", "descriptions", "environment", "has_mcp_services")
                             if field in metadata and metadata[field] is not None})
                self._check_working(receipt)
                item["content_status"] = "readable"
            except (PackageError, OSError) as error:
                item["preview"] = None
                item["error"] = str(error) if isinstance(error, PackageError) else "package content is unavailable"
            items.append(item)
        return {"items": items, "next_offset": offset + len(items) if len(rows) > limit else None}

    def catalog(self, *, kind: str | None = None, offset: int = 0, limit: int = 20,
                query: str | None = None, environment: bool | None = None) -> dict[str, Any]:
        """Page package and contained capability metadata, never their bodies."""
        if kind is not None and kind not in _COLLECTIONS:
            raise PackageError("kind must be skill, mcp or plugin")
        if query is not None and not isinstance(query, str):
            raise PackageError("query must be a string or null")
        self._page(offset, limit, 100)
        terms = (query or "").casefold().split()
        sql = "SELECT receipt FROM installed WHERE (? IS NULL OR kind=? OR (?='skill' AND kind='plugin')) ORDER BY kind,name"
        params = (kind, kind, kind)
        items, skipped, issues = [], 0, []

        def report_issue(issue):
            if len(issues) <= limit:
                issues.append(issue)

        def result(next_offset):
            page = {"items": items, "next_offset": next_offset}
            if issues:
                page["issues"] = issues[:limit]
                if len(issues) > limit:
                    page["issues_truncated"] = True
            return page

        for row in self.db.execute(sql, params):
            receipt = json.loads(row[0])
            for item in self._catalog_entries(receipt, kind, report_issue, environment):
                if terms:
                    searchable = "\n".join(item.get(key) or "" for key in (
                        "display_name", "description", "capability_name", "entrypoint"))
                    searchable = (item["ref"]["name"] + "\n" + searchable).casefold()
                    if not all(term in searchable for term in terms):
                        continue
                if skipped < offset:
                    skipped += 1
                    continue
                if len(items) == limit:
                    return result(offset + len(items))
                for key, maximum in (("display_name", 256), ("description", 1024)):
                    if item.get(key) and len(item[key]) > maximum:
                        item[key] = item[key][:maximum]
                        item[key + "_truncated"] = True
                items.append(item)
        return result(None)

    def _catalog_entries(self, receipt, kind, report_issue, environment=None):
        plugin_skills = receipt["kind"] == "plugin" and kind in {None, "skill"}
        package = self._catalog_item(receipt, include_skills=plugin_skills)
        if environment is not None and ("environment" in package) != environment:
            return
        declarations_read = "_skill_sources" in package
        sources = package.pop("_skill_sources", [])
        sources_only = package.pop("_skill_sources_only", False)
        declaration_errors = package.pop("_skill_declaration_errors", [])
        if kind != "skill" or receipt["kind"] == "skill":
            yield package
        if not plugin_skills:
            return
        if not declarations_read and package["metadata_status"] in {"invalid", "too_large", "unavailable"}:
            report_issue({"ref": package["ref"], "path": package["entrypoint"],
                          "error": f"plugin manifest metadata is {package['metadata_status']}; declared Skill locations are unavailable"})
        for error in declaration_errors:
            report_issue({"ref": package["ref"], "path": package["entrypoint"], "error": error})
        try:
            current, root = self._package(receipt["kind"], receipt["name"], None)
            if current["revision"] != package["base_revision"]:
                raise PackageConflict("installed revision changed; restart the catalog")
            entrypoints = set()
            for source in sorted(set(sources if sources_only else ["skills", *sources])):
                try:
                    entrypoints.update(self._skill_entrypoints(root, source, optional=source == "skills" and source not in sources))
                except (PackageError, OSError) as error:
                    report_issue({"ref": package["ref"], "path": source,
                                  "error": str(error) if isinstance(error, PackageError) else "Skill directory is unavailable"})
            self._check_working(current)
            names = {}
            for entrypoint in entrypoints:
                name = _skill_name(entrypoint)
                names[name] = names.get(name, 0) + 1
            for entrypoint in sorted(entrypoints):
                name = _skill_name(entrypoint)
                if names[name] > 1:
                    name = entrypoint
                item = self._catalog_item(current, entrypoint=entrypoint, capability_kind="skill",
                                          capability_name=name, owner_metadata=package)
                if package.get("display_name") not in (None, receipt["name"]):
                    item["package_display_name"] = package["display_name"]
                yield item
        except (PackageError, OSError) as error:
            report_issue({"ref": package["ref"], "path": package["entrypoint"],
                          "error": str(error) if isinstance(error, PackageError) else "plugin content is unavailable"})

    def _skill_entrypoints(self, root, source, *, optional=False):
        # A declaration selects a Markdown guide, a Skill directory or one
        # collection directory. Only its immediate children are considered;
        # references, scripts, assets and unrelated package trees are not read.
        if source.startswith("/"):
            raise PackageError("Skill declarations require package-relative paths")
        while source.startswith("./"):
            source = source[2:]
        source = source.rstrip("/")
        if source.endswith(".md"):
            self._content_path(root, source)
            return [source]
        if optional and not (root / source).is_symlink() and not (root / source).exists():
            return []
        self._content_path(root, source, directory=True)
        marker = f"{source}/SKILL.md" if source else "SKILL.md"
        if (root / marker).is_symlink() or (root / marker).exists():
            return [marker]
        with self._open_path(root, source, directory=True) as directory, os.scandir(directory) as entries:
            children = sorted((child.name, child.stat(follow_symlinks=False).st_mode) for child in entries)
        found = []
        for name, mode in children:
            relative = f"{source}/{name}/SKILL.md" if source else f"{name}/SKILL.md"
            # Retain a broken/linked candidate as unavailable without probing
            # its destination; the ordinary package reader enforces containment.
            if stat.S_ISLNK(mode):
                found.append(relative)
            elif stat.S_ISDIR(mode):
                try:
                    self._content_path(root, f"{source}/{name}" if source else name, directory=True)
                except PackageError:
                    # Unrelated private/control directories are not methods,
                    # and cannot hide the other children of a collection.
                    continue
                if (root / relative).is_symlink() or (root / relative).exists():
                    found.append(relative)
        return found

    def _catalog_item(self, receipt, *, entrypoint=None, capability_kind=None,
                      capability_name=None, include_skills=False, include_resources=True,
                      owner_metadata=None):
        item = {**self._view(receipt, None), "description": None, "display_name": None,
                "capability_kind": capability_kind or receipt["kind"], "capability_name": capability_name or receipt["name"],
                "entrypoint": entrypoint, "token": None, "content_status": "unavailable",
                "metadata_status": "unavailable"}
        try:
            receipt, root = self._package(receipt["kind"], receipt["name"], None)
            item.update(self._view(receipt, None))
            markers = ("manifest.json", "MCP.md", "server.py") if receipt["kind"] == "mcp" else _MARKERS[receipt["kind"]]
            if entrypoint is None:
                for marker in markers:
                    if (root / marker).exists() and self._content_path(root, marker).is_file():
                        item["entrypoint"] = marker
                        break
            if item["entrypoint"] is None:
                raise PackageError("package entrypoint is missing")
            with self._open_path(root, item["entrypoint"]) as fd, os.fdopen(fd, "rb", closefd=False) as stream:
                before = os.fstat(stream.fileno())
                if not stat.S_ISREG(before.st_mode):
                    raise PackageError("path is not a regular package file")
                token = self._read_token(receipt, None, item["entrypoint"], before)
                metadata = read_metadata(stream, item["entrypoint"], include_skills=include_skills)
                after = os.fstat(stream.fileno())
                if self._read_token(receipt, None, item["entrypoint"], after) != token:
                    raise PackageConflict("package file changed while being read")
            self._check_working(receipt)
            if owner_metadata is not None:
                if "environment" in owner_metadata:
                    metadata["environment"] = owner_metadata["environment"]
            else:
                software = software_identity(metadata)
                if receipt["kind"] == "plugin" and "environment" not in metadata:
                    source = self.installation_source(receipt)
                    if source and source.startswith("external:") and self.db.execute(
                            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='extension_source_entries'").fetchone():
                        row = self.db.execute("SELECT value FROM extension_source_entries WHERE entry_id=?", (source.removeprefix("external:"),)).fetchone()
                        if row:
                            source_metadata = json.loads(row[0])
                            metadata.update({key: value for key, value in environment_metadata(source_metadata).items()
                                             if item["capability_kind"] != "skill" or key == "environment"})
                            software = software_identity(source_metadata)
                if "environment" in metadata and include_resources:
                    metadata.update(installed_metadata(metadata, root, software=software, workspace_root=self.working_root))
            item.update(metadata, token=token, content_status="readable")
        except (PackageError, OSError) as error:
            item["error"] = str(error) if isinstance(error, PackageError) else "package content is unavailable"
        return item

    def list_files(
        self, kind: str, name: str, *, revision: str | None = None,
        path: str = "", offset: int = 0, limit: int = 100, run_id: str | None = None,
    ) -> dict[str, Any]:
        """List a package directory, including user-added files in the working view."""
        if run_id is not None and kind in {"skill", "plugin"}:
            from .selections import list_files
            return list_files(self, run_id, kind, name, revision=revision, path=path, offset=offset, limit=limit)
        self._page(offset, limit, 1000)
        receipt, root = self._package(kind, name, revision)
        items = []
        try:
            with self._open_path(root, path, directory=True) as directory, os.scandir(directory) as entries:
                children = sorted(entries, key=lambda entry: entry.name)
                for child in children[offset:offset + limit]:
                    relative = f"{path}/{child.name}" if path else child.name
                    info = child.stat(follow_symlinks=False)
                    item = {"path": relative}
                    try:
                        self._content_path(root, relative)
                    except PackageError:
                        item.update(kind="unavailable")
                    else:
                        item.update(kind="directory" if stat.S_ISDIR(info.st_mode) else "file",
                                    mode=stat.S_IMODE(info.st_mode), size_bytes=info.st_size)
                    items.append(item)
        except OSError as error:
            raise PackageError("package directory is unavailable") from error
        if revision is None:
            self._check_working(receipt)
        return {**self._view(receipt, revision), "path": path, "items": items,
                "next_offset": offset + len(items) if offset + len(items) < len(children) else None}

    def read(
        self, kind: str, name: str, path: str, *, revision: str | None = None,
        offset: int = 0, limit: int = 65536, expected_token: str | None = None,
        run_id: str | None = None,
    ) -> dict[str, Any]:
        """Read exact byte ranges; token-checked continuation refuses concurrent edits."""
        if run_id is not None and kind in {"skill", "plugin"}:
            from .selections import read
            return read(self, run_id, kind, name, path, revision=revision, offset=offset,
                        limit=limit, expected_token=expected_token)
        self._page(offset, limit, 1048576)
        receipt, root = self._package(kind, name, revision)
        try:
            with self._open_path(root, path) as fd, os.fdopen(fd, "rb", closefd=False) as stream:
                before = os.fstat(stream.fileno())
                if not stat.S_ISREG(before.st_mode):
                    raise PackageError("path is not a regular package file")
                token = self._read_token(receipt, revision, path, before)
                if expected_token is not None and expected_token != token:
                    raise PackageConflict("package file changed; restart the read")
                stream.seek(offset)
                data = stream.read(limit)
                after = os.fstat(stream.fileno())
                if self._read_token(receipt, revision, path, after) != token:
                    raise PackageConflict("package file changed while being read")
        except OSError as error:
            raise PackageError("package file is unavailable") from error
        if revision is None:
            self._check_working(receipt)
        try:
            decoder = codecs.getincrementaldecoder("utf-8")()
            text = decoder.decode(data, final=offset + len(data) >= before.st_size)
            pending, _ = decoder.getstate()
            if pending:
                if len(pending) == len(data):
                    text = None
                else:
                    data = data[:-len(pending)]
        except UnicodeDecodeError:
            text = None
        return {**self._view(receipt, revision), "path": path, "offset": offset,
                "size_bytes": before.st_size, "token": token,
                "next_offset": offset + len(data) if offset + len(data) < before.st_size else None,
                "data_base64": base64.b64encode(data).decode("ascii"), "text": text}

    @staticmethod
    def _page(offset: int, limit: int, maximum: int) -> None:
        if type(offset) is not int or offset < 0 or type(limit) is not int or not 1 <= limit <= maximum:
            raise PackageError(f"offset must be nonnegative and limit must be in 1..{maximum}")

    def _view(self, receipt: dict[str, Any], revision: str | None) -> dict[str, Any]:
        view = {"ref": {"kind": receipt["kind"], "name": receipt["name"], "revision": revision},
                "base_revision": receipt["revision"],
                "package_path": receipt["path"] if revision is None else receipt["version_path"]}
        source = self.installation_source(receipt)
        bundle, separator, version = (source.removeprefix("bundled:").rpartition("@")
                                      if source and source.startswith("bundled:") else ("", "", ""))
        view.update(bundle_id=bundle if separator else None, bundle_version=version if separator else None)
        if revision is None and "working_copy_base" in receipt:
            view["package_path_base"] = receipt["working_copy_base"]
        return view

    def _working_base(self, receipt: dict[str, Any]) -> Path:
        # Missing markers identify original installations, including journals
        # prepared by an earlier product version. Opening a catalog never moves
        # them, and explicit updates keep their recorded working location.
        base = receipt.get("working_copy_base", "store")
        if base == "store":
            return self.root
        if base == "workspace":
            return workspace_of_store(self.root)
        raise PackageError("unknown working-copy path base")

    @staticmethod
    def _relative_parts(relative: str) -> tuple[str, ...]:
        if not isinstance(relative, str) or any(value in relative for value in ("\\", ":", "\x00")):
            raise PackageConflict("extension operation requires an owned relative path")
        parts = tuple(relative.split("/"))
        if any(part in {"", ".", ".."} for part in parts):
            raise PackageConflict("extension operation requires an owned relative path")
        return parts

    def _owned_path(self, base: Path, relative: str) -> Path:
        path = base.joinpath(*self._relative_parts(relative))
        with _metadata_parent(self.workspace, path, resolve_parent=False) as (directory, name):
            try:
                info = os.stat(name, dir_fd=directory, follow_symlinks=False)
            except FileNotFoundError:
                return path
            if (stat.S_ISLNK(info.st_mode) or getattr(info, "st_file_attributes", 0)
                    & getattr(stat, "FILE_ATTRIBUTE_REPARSE_POINT", 0)):
                raise PackageConflict("extension operation cannot follow a package alias")
        return path

    def _working_location(self, receipt: dict[str, Any]) -> tuple[Path, str]:
        kind, name = receipt["kind"], receipt["name"]
        _identity(kind, name)
        self._relative_parts(receipt["path"])
        location = package_location(receipt, self.root)
        base = self._working_base(location)
        collections = {_COLLECTIONS[kind]}
        if base != self.root:
            collections.add(PACKAGE_PATHS[kind])
            collections.add((self.root.relative_to(base) / _COLLECTIONS[kind]).as_posix())
            if kind == "plugin":
                collections.add(ENVIRONMENT_PATH)
        if location["path"] not in {f"{collection}/{name}" for collection in collections}:
            raise PackageConflict("extension operation does not belong to this working package")
        return base, location["path"]

    def _working_target(self, receipt: dict[str, Any]) -> Path:
        return self._owned_path(*self._working_location(receipt))

    def _store_path(self, relative: str, collection: str) -> Path:
        parts = self._relative_parts(relative)
        if len(parts) != 2 or parts[0] != collection:
            raise PackageConflict("extension operation does not belong to this store collection")
        return self._owned_path(self.root, relative)

    def _pending_paths(self, pending):
        receipt = pending["receipt"]
        self._working_location(receipt)
        paths = {"version": self._store_path(receipt["version_path"], ".versions")}
        operation = pending.get("operation", "install")
        if operation == "install":
            paths.update(target=self._working_target(receipt),
                         stage=self._store_path(pending["stage"], ".staging"),
                         backup=self._store_path(pending["backup"], ".staging"))
        elif operation == "uninstall":
            paths["target"] = self._working_target(receipt)
            paths["archive"] = self._store_path(pending["archive"], ".versions")
        elif operation not in {"adopt", "read_binding"}:
            raise PackageConflict("unknown extension operation")
        return paths

    def _remove_owned_tree(self, path: Path) -> None:
        relative = path.relative_to(self.root).as_posix()
        parts = self._relative_parts(relative)
        if parts[0] not in {".staging", ".versions"}:
            raise PackageConflict("extension cleanup does not belong to a store collection")
        path = self._store_path(relative, parts[0])
        try:
            _remove_tree(self.workspace, path)
        except OSError:
            pass

    def _environment_package(self, root: Path, *, owned=False) -> bool:
        for filename in ("plugin.json", "manifest.json", ".claude-plugin/plugin.json", ".codex-plugin/plugin.json"):
            if not owned and not (root / filename).is_file():
                continue
            try:
                with ExitStack() as opened:
                    if owned:
                        fd = opened.enter_context(self._open_path(root, filename))
                        stream = opened.enter_context(os.fdopen(fd, "r", encoding="utf-8-sig", closefd=False))
                    else:
                        stream = opened.enter_context((root / filename).open(encoding="utf-8-sig"))
                    value = json.load(stream)
            except (PackageError, OSError, ValueError):
                continue
            if isinstance(value, dict) and "environment" in environment_metadata(value):
                return True
        return False

    def working_path(self, kind: str, name: str, *, source: Path | None = None,
                     source_identity: str | None = None) -> Path:
        """Place complete packages once; contained components stay with their owner."""
        if self.working_root == self.root:
            return self.root / _COLLECTIONS[kind] / name
        environment = kind == "plugin" and source and self._environment_package(source)
        if (kind == "plugin" and not environment and source_identity and source_identity.startswith("external:")
                and self.db.execute("SELECT 1 FROM sqlite_master WHERE type='table' AND name='extension_source_entries'").fetchone()):
            row = self.db.execute("SELECT value FROM extension_source_entries WHERE entry_id=?",
                                  (source_identity.removeprefix("external:"),)).fetchone()
            environment = bool(row and "environment" in environment_metadata(json.loads(row[0])))
        directory = ENVIRONMENT_PATH if environment else PACKAGE_PATHS[kind]
        return self.working_root / directory / name

    def _unregistered_path(self, kind: str, name: str) -> Path:
        target = self.working_path(kind, name)
        candidates = [target]
        if self.working_root != self.root:
            if kind == "plugin":
                candidates.append(self.working_root / ENVIRONMENT_PATH / name)
            candidates.extend(base / _COLLECTIONS[kind] / name for base in (self.working_root, self.root))
        existing = []
        for path in candidates:
            if path.exists() or path.is_symlink():
                if not any(path.resolve() == previous.resolve() for previous in existing):
                    existing.append(path)
        if len(existing) > 1:
            raise PackageConflict("multiple working packages have this name; existing files were preserved")
        return existing[0] if existing else target

    def _operation_result(self, value: str) -> dict[str, Any]:
        return package_location(json.loads(value), self.root)

    @staticmethod
    def _read_token(receipt: dict[str, Any], revision: str | None, path: str, info: os.stat_result) -> str:
        identity = [receipt["kind"], receipt["name"], receipt["revision"], revision, path,
                    info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns, info.st_ctime_ns, info.st_mode]
        return hashlib.sha256(_json(identity).encode()).hexdigest()

    def _package(self, kind: str, name: str, revision: str | None) -> tuple[dict[str, Any], Path]:
        _identity(kind, name)
        if revision is None:
            receipt = self.current(kind, name)
        else:
            row = self.db.execute("SELECT receipt FROM history WHERE kind=? AND name=? AND revision=?",
                                  (kind, name, revision)).fetchone()
            receipt = json.loads(row[0]) if row else None
        if receipt is None:
            raise PackageError("package or revision is not installed")
        if revision is None:
            self._check_working(receipt)
        base = self._working_base(receipt) if revision is None else self.root
        relative = receipt["path"] if revision is None else receipt["version_path"]
        return receipt, self._content_path(base, relative, directory=True)

    def _check_working(self, receipt: dict[str, Any]) -> None:
        for candidate in self._pending_working_changes():
            if (candidate["kind"], candidate["name"]) == (receipt["kind"], receipt["name"]):
                raise PackageConflict("package installation is pending; retry after installer recovery")
        if self.current(receipt["kind"], receipt["name"]) != receipt:
            raise PackageConflict("installed revision changed; restart the read")

    def _pending_working_changes(self):
        for row in self.db.execute("SELECT pending FROM operations WHERE pending IS NOT NULL"):
            pending = json.loads(row[0])
            # A Run selection publishes only an archive/binding. It cannot
            # block discovery or a separate, explicit working-copy update.
            if pending.get("operation") != "read_binding":
                yield pending["receipt"]

    @contextmanager
    def _open_path(self, root: Path, relative: str, *, directory: bool = False):
        target = self._content_path(root, relative, directory=directory)
        flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_NONBLOCK", 0) | getattr(os, "O_BINARY", 0)
        with ExitStack() as opened:
            if os.open in os.supports_dir_fd and os.scandir in os.supports_fd:
                # Anchor every component, so a concurrent rename cannot redirect
                # a validated package path through a new symlink outside the store.
                directory_flags = flags | os.O_DIRECTORY
                anchor = self.root if root.is_relative_to(self.root) else workspace_of_store(self.root)
                parent = os.open(anchor, directory_flags)
                opened.callback(os.close, parent)
                parts = target.relative_to(anchor).parts
                for part in parts[:-1]:
                    parent = os.open(part, directory_flags, dir_fd=parent)
                    opened.callback(os.close, parent)
                fd = os.open(parts[-1], directory_flags if directory else flags, dir_fd=parent)
            elif directory:
                # Windows lacks stdlib directory handles; reject reparse points
                # above and leave concurrent filesystem isolation to the host.
                yield target
                return
            else:
                fd = os.open(target, flags)
            opened.callback(os.close, fd)
            yield fd

    @staticmethod
    def _content_path(root: Path, relative: str, *, directory: bool = False) -> Path:
        if not isinstance(relative, str) or "\\" in relative or ":" in relative or "\x00" in relative:
            raise PackageError("provide a package-relative POSIX path")
        parts = relative.split("/") if relative else []
        if (not parts and not directory) or any(part in {"", ".", ".."} for part in parts):
            raise PackageError("provide a package-relative POSIX path without traversal")
        current = root
        for part in [None, *parts]:
            if part is not None:
                if part.casefold() in _PRIVATE_NAMES or part == ".env" or (
                    part.startswith(".env.") and Path(part).suffix not in {".example", ".sample", ".template"}
                ):
                    raise PackageError("private host/control paths are not package content")
                current = current / part
            try:
                info = current.lstat()
            except OSError as error:
                raise PackageError("package path is unavailable") from error
            if (stat.S_ISLNK(info.st_mode)
                    or getattr(info, "st_file_attributes", 0) & getattr(stat, "FILE_ATTRIBUTE_REPARSE_POINT", 0)
                    or not (stat.S_ISREG(info.st_mode) or stat.S_ISDIR(info.st_mode))):
                raise PackageError("package content cannot follow links or special files")
        return current

    def recover(self, *, kind: str | None = None, name: str | None = None) -> list[dict[str, Any]]:
        """Finish already-authorized package changes after process interruption."""
        rows = self.db.execute("SELECT operation_id,pending FROM operations WHERE pending IS NOT NULL ORDER BY rowid").fetchall()
        selected = []
        for row in rows:
            receipt = json.loads(row["pending"])["receipt"]
            if (kind is None or receipt["kind"] == kind) and (name is None or receipt["name"] == name):
                selected.append(row["operation_id"])
        return [self._finish(operation_id) for operation_id in selected]

    def adopt(self, *, kind: str, name: str, operation_id: str,
              expected_revision: str | None = None) -> dict[str, Any]:
        """Capture one existing package in place, without replacing its working tree.

        The captured version, not later working edits, is the durable command's
        result. Existing registrations require their current revision, including
        when adopting a previously installed package's local corrections.
        """
        _identity(kind, name)
        if not isinstance(operation_id, str) or not operation_id:
            raise PackageError("operation_id is required")
        request = _json({"operation": "adopt", "kind": kind, "name": name,
                         "expected_revision": expected_revision})
        self.recover(kind=kind, name=name)
        with self._transaction():
            old = self.db.execute("SELECT request,result FROM operations WHERE operation_id=?", (operation_id,)).fetchone()
            if old:
                if old["request"] != request:
                    raise PackageConflict("operation_id belongs to another package change")
                if old["result"] is None:
                    raise PackageConflict("package capture was prepared concurrently; retry its recovery")
                return self._operation_result(old["result"])
            if any((item["kind"], item["name"]) == (kind, name) for item in self._pending_working_changes()):
                raise PackageConflict("another package change is pending; retry its recovery")
            prior = self.current(kind, name)
            if expected_revision != (prior["revision"] if prior else None):
                raise PackageConflict("expected_revision does not match the installed package")
            base = self._working_base(prior) if prior else self.working_root
            target = self._unregistered_path(kind, name) if prior is None else None
            relative = prior["path"] if prior else target.relative_to(base).as_posix()
            target = self._content_path(base, relative, directory=True)
            info = validate_package(target, kind=kind, name=name)
            revision = uuid.uuid4().hex
            archive = self.root / ".versions" / revision
            try:
                shutil.copytree(target, archive, copy_function=self._copy_file, symlinks=True)
                if (validate_package(archive, kind=kind, name=name)["digest"] != info["digest"] or
                        validate_package(target, kind=kind, name=name)["digest"] != info["digest"]):
                    raise PackageConflict("working package changed while being captured; files were preserved")
                self._sync_directories(archive)
                receipt = {"kind": kind, "name": name, "revision": revision, "digest": info["digest"],
                           "path": relative, "version_path": archive.relative_to(self.root).as_posix(),
                           "files": info["entries"], "prepared_at_ns": time.time_ns()}
                if base != self.root:
                    receipt["working_copy_base"] = "workspace"
                pending = {"operation": "adopt", "receipt": receipt, "previous": prior}
                self.db.execute("INSERT INTO operations VALUES(?,?,?,NULL)", (operation_id, request, _json(pending)))
            except BaseException:
                shutil.rmtree(archive, ignore_errors=True)
                raise
        return self._finish(operation_id)

    def checkpoint(self, *, kind: str, name: str, operation_id: str,
                   expected_revision: str) -> dict[str, Any]:
        """Version explicit local edits using the same capture and command owner."""
        if not isinstance(expected_revision, str) or not expected_revision:
            raise PackageError("checkpoint requires expected_revision")
        return self.adopt(kind=kind, name=name, operation_id=operation_id, expected_revision=expected_revision)

    def _commit_adoption(self, operation_id: str) -> dict[str, Any]:
        with self._transaction():
            row = self.db.execute("SELECT pending,result FROM operations WHERE operation_id=?", (operation_id,)).fetchone()
            if row["result"]:
                return self._operation_result(row["result"])
            pending = json.loads(row["pending"])
            receipt, prior = pending["receipt"], pending["previous"]
            kind, name = receipt["kind"], receipt["name"]
            if self.current(kind, name) != prior:
                raise PackageConflict("installed revision changed during package capture")
            archive = self._content_path(self.root, receipt["version_path"], directory=True)
            if validate_package(archive, kind=kind, name=name)["digest"] != receipt["digest"]:
                raise PackageConflict("captured package changed before the receipt was committed")
            # The durable cut is already captured. Later edits remain live and
            # uncheckpointed; recovery must neither recopy nor overwrite them.
            receipt["installed_at_ns"] = time.time_ns()
            encoded = _json(receipt)
            self.db.execute("INSERT INTO history VALUES(?,?,?,?)", (kind, name, receipt["revision"], encoded))
            self.db.execute("INSERT INTO installed VALUES(?,?,?) ON CONFLICT(kind,name) DO UPDATE SET receipt=excluded.receipt", (kind, name, encoded))
            self.db.execute("UPDATE operations SET pending=NULL,result=? WHERE operation_id=?", (encoded, operation_id))
        return receipt

    def install(
        self, source: str | Path, *, kind: str, name: str, operation_id: str,
        expected_revision: str | None = None, source_identity: str | None = None,
    ) -> dict[str, Any]:
        _identity(kind, name)
        if not operation_id:
            raise PackageError("operation_id is required")
        source = Path(source).absolute()
        if self.root.is_relative_to(source):
            raise PackageError("a package cannot contain its own installation store")
        # A release-owned bundle retains its identity when the product venv moves.
        # Workspace installation callers continue to use the selected source path.
        request = _json({"source": source_identity or str(source), "kind": kind,
                         "name": name, "expected_revision": expected_revision})
        self.recover(kind=kind, name=name)
        with self._transaction():
            prior_operation = self.db.execute("SELECT request,result FROM operations WHERE operation_id=?", (operation_id,)).fetchone()
            if prior_operation:
                if prior_operation["request"] != request:
                    raise PackageConflict("operation_id belongs to another installation")
                if prior_operation["result"] is None:
                    raise PackageConflict("installation was prepared concurrently; retry its recovery")
                return self._operation_result(prior_operation["result"])
            if any((item["kind"], item["name"]) == (kind, name) for item in self._pending_working_changes()):
                raise PackageConflict("another installation of this package is pending; retry its recovery")
            info = validate_package(source, kind=kind, name=name)
            prior = self.current(kind, name)
            base = self._working_base(prior) if prior else self.working_root
            target = base / prior["path"] if prior else self.working_path(kind, name, source=source, source_identity=source_identity)
            if target.parent.is_symlink() or target.is_symlink():
                raise PackageConflict("installed package path is a symlink")
            if prior:
                if expected_revision != prior["revision"]:
                    raise PackageConflict("expected_revision does not match the installed package")
                if validate_package(target, kind=kind, name=name)["digest"] != prior["digest"]:
                    raise PackageConflict("installed package has user changes; files were preserved")
            elif expected_revision is not None or target.exists() or self._unregistered_path(kind, name).exists():
                raise PackageConflict("untracked package or absent expected revision; files were preserved")
            target.parent.mkdir(parents=True, exist_ok=True)
            revision = uuid.uuid4().hex
            stage = self.root / ".staging" / revision
            archive = self.root / ".versions" / revision
            try:
                shutil.copytree(source, stage, copy_function=self._copy_file)
                if validate_package(stage, kind=kind, name=name)["digest"] != info["digest"]:
                    raise PackageConflict("source package changed while being captured")
                shutil.copytree(stage, archive, copy_function=self._copy_file)
                self._sync_directories(stage)
                self._sync_directories(archive)
                receipt = {"kind": kind, "name": name, "revision": revision, "digest": info["digest"],
                           "path": target.relative_to(base).as_posix(),
                           "version_path": archive.relative_to(self.root).as_posix(),
                           "files": info["entries"], "prepared_at_ns": time.time_ns()}
                if base != self.root:
                    receipt["working_copy_base"] = "workspace"
                pending = {"receipt": receipt, "previous": prior, "stage": stage.relative_to(self.root).as_posix(), "backup": f".staging/{revision}.previous"}
                self.db.execute("INSERT INTO operations VALUES(?,?,?,NULL)", (operation_id, request, _json(pending)))
            except BaseException:
                shutil.rmtree(stage, ignore_errors=True)
                shutil.rmtree(archive, ignore_errors=True)
                raise
        return self._finish(operation_id)

    def _finish(self, operation_id: str) -> dict[str, Any]:
        row = self.db.execute("SELECT pending FROM operations WHERE operation_id=?", (operation_id,)).fetchone()
        if row and row["pending"]:
            pending = json.loads(row["pending"])
            self._pending_paths(pending)
            operation = pending.get("operation")
            if operation == "uninstall":
                return self._remove(operation_id)
            if operation == "adopt":
                return self._commit_adoption(operation_id)
            if operation == "read_binding":
                from .selections import commit
                return commit(self, operation_id)
        try:
            return self._switch(operation_id)
        except PackageConflict:
            cleanup = []
            with self._transaction():
                row = self.db.execute("SELECT pending FROM operations WHERE operation_id=?", (operation_id,)).fetchone()
                if row and row["pending"]:
                    pending = json.loads(row["pending"])
                    paths = self._pending_paths(pending)
                    stage = paths["stage"]
                    if stage.exists() and not paths["backup"].exists():
                        cleanup = [stage, paths["version"]]
                        self.db.execute("DELETE FROM operations WHERE operation_id=?", (operation_id,))
            for path in cleanup:
                self._remove_owned_tree(path)
            raise

    def _switch(self, operation_id: str) -> dict[str, Any]:
        backup = None
        with self._transaction():
            row = self.db.execute("SELECT pending,result FROM operations WHERE operation_id=?", (operation_id,)).fetchone()
            if row["result"]:
                return self._operation_result(row["result"])
            pending = json.loads(row["pending"])
            paths = self._pending_paths(pending)
            receipt, prior = pending["receipt"], pending["previous"]
            kind, name = receipt["kind"], receipt["name"]
            target, stage, backup = paths["target"], paths["stage"], paths["backup"]
            if self.current(kind, name) != prior:
                raise PackageConflict("installed revision changed during package preparation")
            if stage.exists():
                if validate_package(stage, kind=kind, name=name)["digest"] != receipt["digest"]:
                    raise PackageConflict("staged package changed before installation")
                if target.exists():
                    if backup.exists() or prior is None:
                        raise PackageConflict("package path changed during installation")
                    if validate_package(target, kind=kind, name=name)["digest"] != prior["digest"]:
                        raise PackageConflict("user modified package during installation; files were preserved")
                    _relocate(self.workspace, target, backup, resolve_parent=False)
                elif prior is not None and not backup.exists():
                    raise PackageConflict("user removed package during installation")
                _relocate(self.workspace, stage, target, resolve_parent=False)
                self._sync_dir(target.parent)
                self._sync_dir(stage.parent)
            if validate_package(target, kind=kind, name=name)["digest"] != receipt["digest"]:
                raise PackageConflict("installed files changed before the receipt was committed")
            receipt["installed_at_ns"] = time.time_ns()
            encoded = _json(receipt)
            self.db.execute("INSERT INTO history VALUES(?,?,?,?)", (kind, name, receipt["revision"], encoded))
            self.db.execute("INSERT INTO installed VALUES(?,?,?) ON CONFLICT(kind,name) DO UPDATE SET receipt=excluded.receipt", (kind, name, encoded))
            self.db.execute("UPDATE operations SET pending=NULL,result=? WHERE operation_id=?", (encoded, operation_id))
        if backup is not None:
            self._remove_owned_tree(backup)
        return receipt

    def uninstall(self, *, kind: str, name: str, operation_id: str,
                  expected_revision: str) -> dict[str, Any]:
        """Remove current discovery; the Host then unregisters executable capabilities.

        Original version trees/history survive. The final working copy, including
        user edits, is retained separately; it never replaces the installed version.
        """
        _identity(kind, name)
        if not operation_id or not expected_revision:
            raise PackageError("operation_id and expected_revision are required")
        request = _json({"operation": "uninstall", "kind": kind, "name": name, "expected_revision": expected_revision})
        self.recover(kind=kind, name=name)
        with self._transaction():
            old = self.db.execute("SELECT request,result FROM operations WHERE operation_id=?", (operation_id,)).fetchone()
            if old:
                if old["request"] != request:
                    raise PackageConflict("operation_id belongs to another package change")
                if old["result"]:
                    return json.loads(old["result"])
            else:
                prior = self.current(kind, name)
                if prior is None or prior["revision"] != expected_revision:
                    raise PackageConflict("expected_revision does not match the installed package")
                pending = {"operation": "uninstall", "receipt": prior,
                           "archive": ".versions/" + uuid.uuid4().hex + ".uninstalled"}
                self.db.execute("INSERT INTO operations VALUES(?,?,?,NULL)", (operation_id, request, _json(pending)))
        return self._remove(operation_id)

    def _remove(self, operation_id):
        with self._transaction():
            row = self.db.execute("SELECT pending,result FROM operations WHERE operation_id=?", (operation_id,)).fetchone()
            if row["result"]:
                return json.loads(row["result"])
            pending = json.loads(row["pending"])
            paths = self._pending_paths(pending)
            receipt = pending["receipt"]
            if self.current(receipt["kind"], receipt["name"]) != receipt:
                raise PackageConflict("installed package changed before removal")
            target, archive = paths["target"], paths["archive"]
            if target.exists():
                if archive.exists():
                    raise PackageConflict("a new working copy appeared during removal")
                _relocate(self.workspace, target, archive, resolve_parent=False)
                self._sync_dir(target.parent)
                self._sync_dir(archive.parent)
            result = {"kind": receipt["kind"], "name": receipt["name"], "revision": receipt["revision"],
                      "status": "uninstalled", "version_path": receipt["version_path"],
                      "preserved_working_copy": pending["archive"] if archive.exists() else None}
            self.db.execute("DELETE FROM installed WHERE kind=? AND name=?", (receipt["kind"], receipt["name"]))
            self.db.execute("UPDATE operations SET pending=NULL,result=? WHERE operation_id=?", (_json(result), operation_id))
        return result

    @staticmethod
    def _sync_dir(path: Path) -> None:
        if os.name != "nt":
            fd = os.open(path, os.O_RDONLY)
            try:
                os.fsync(fd)
            finally:
                os.close(fd)

    @staticmethod
    def _copy_file(source, target):
        shutil.copyfile(source, target)
        # Keep a writable handle before copying a source's read-only attribute;
        # Windows requires it when flushing the copied file.
        with open(target, "r+b") as stream:
            shutil.copystat(source, target)
            os.fsync(stream.fileno())
        return target

    @classmethod
    def _sync_directories(cls, root: Path) -> None:
        for path in sorted((p for p in root.rglob("*") if p.is_dir()), reverse=True):
            cls._sync_dir(path)
        cls._sync_dir(root)
        cls._sync_dir(root.parent)
