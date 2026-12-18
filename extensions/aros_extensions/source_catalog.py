"""Read repository discovery metadata and reuse selected package snapshots."""
from __future__ import annotations

from concurrent.futures import ThreadPoolExecutor
import hashlib
from http.client import HTTPException
import json
import os
from pathlib import PurePosixPath
import re
import tempfile
import time
from urllib.parse import quote, urlsplit
from urllib.request import Request, urlopen

from .packages import PackageError, PackageUnavailable
from .source_metadata import presentation_metadata, skill_metadata
from .source_packages import MANIFESTS, MARKETS, mcp_files, plugin_info, plugin_manifest, skill_paths
from .source_repositories import metadata_unavailable


class RepositoryCatalog:
    def __init__(self, cache):
        self.cache = cache

    def files(self, locator, paths, *, refresh=False):
        selected = self._tree(locator, refresh=refresh, contents=True)
        if selected["tree"].get("truncated"):
            raise PackageError("repository metadata index is incomplete")
        available = {item["path"] for item in selected["tree"]["tree"] if item["type"] == "blob"
                     and item.get("mode", "100644") in {"100644", "100755"}}
        return {"repository": selected["repository"], "revision": selected["revision"],
                "files": {path: self._file(selected, path) for path in paths if path in available}}

    def package(self, locator):
        selected = self._tree(locator, contents=True)
        if selected["tree"].get("truncated"):
            raise PackageError("repository metadata index is incomplete")
        root = PurePosixPath(selected["path"])
        files = {PurePosixPath(item["path"]).relative_to(root).as_posix()
                 for item in selected["tree"]["tree"] if item["type"] == "blob"
                 and item.get("mode", "100644") in {"100644", "100755"}
                 and PurePosixPath(item["path"]).is_relative_to(root)}

        def read(relative):
            return json.loads(self._file(selected, str(root / self.cache._relative(relative))))

        declaration = locator.get("declaration", {})
        manifest = plugin_manifest(next((read(name) for name in MANIFESTS if name in files), {}), declaration)
        if not manifest and not any(name in files for name in (".mcp.json", "mcp.json")):
            return None
        skills = set()
        for relative in skill_paths(manifest):
            path = PurePosixPath(self.cache._relative(relative))
            if path.name == "SKILL.md":
                if str(path) in files:
                    skills.add(str(path))
            else:
                skills.update(name for name in files if PurePosixPath(name).is_relative_to(path)
                              and PurePosixPath(name).name == "SKILL.md"
                              and len(PurePosixPath(name).relative_to(path).parts) in (1, 2))
        documents = {}
        for name, required in mcp_files(manifest).items():
            normalized = self.cache._relative(name)
            if normalized in files:
                documents[name] = read(normalized)
            elif required:
                raise PackageError(f"cannot read extension metadata {name}: file not found")
        name = root.name or urlsplit(selected["repository"]).path.rsplit("/", 1)[-1]
        return plugin_info(name, manifest, skills, files, documents, declared_skills=bool(declaration.get("skills")))

    def entries(self, locator, kind=None, limit=None, *, refresh=False):
        try:
            return self._entries(locator, kind, limit, refresh=refresh)
        except Exception as error:
            if metadata_unavailable(error):
                return None
            raise

    def _entries(self, locator, kind=None, limit=None, *, refresh=False):
        if urlsplit(locator["repository"]).hostname != "github.com":
            return None
        selected = self._tree(locator, refresh=refresh)
        if selected["tree"].get("truncated"):
            # An incomplete index cannot establish that a package is absent.
            # The existing complete snapshot reader handles this repository.
            return None
        files = {item["path"] for item in selected["tree"]["tree"] if item["type"] == "blob"
                 and item.get("mode", "100644") in {"100644", "100755"}}
        root = selected["path"]
        if root in files:
            root = str(PurePosixPath(root).parent)
            if root.endswith(".claude-plugin"):
                root = str(PurePosixPath(root).parent)
            elif root.endswith(".agents/plugins"):
                root = str(PurePosixPath(root).parent.parent)
        root = "" if root == "." else root

        def path(relative):
            return str(PurePosixPath(root) / relative)

        def read(relative):
            return self._file(selected, relative)

        market = next((path(name) for name in MARKETS if path(name) in files), None)
        candidates, seen, remote = [], set(), []

        def add(relative, declaration=None):
            relative = self.cache._relative(relative)
            declaration = declaration or {}
            is_skill = str(PurePosixPath(relative) / "SKILL.md") in files and not declaration.get("skills")
            manifest = next((str(PurePosixPath(relative) / name) for name in MANIFESTS
                             if str(PurePosixPath(relative) / name) in files), None)
            has_skills = any(name.startswith(relative + "/skills/" if relative else "skills/")
                             and name.endswith("/SKILL.md") for name in files)
            package_kind = "skill" if is_skill else "plugin" if (
                declaration.get("skills") or has_skills
                or manifest and PurePosixPath(manifest).name == "plugin.json"
            ) else "mcp"
            if relative in seen and not declaration or kind is not None and package_kind != kind:
                return
            if not (is_skill or manifest or declaration or any(
                    str(PurePosixPath(relative) / name) in files for name in (".mcp.json", "mcp.json"))):
                return
            seen.add(relative)
            candidates.append((relative, declaration, package_kind, manifest))

        if market:
            document = json.loads(read(market))
            for declaration in document.get("plugins", []):
                if not isinstance(declaration, dict):
                    continue
                source = declaration.get("source")
                if isinstance(source, str) or isinstance(source, dict) and source.get("source") == "local":
                    relative = source if isinstance(source, str) else source.get("path", "")
                    add(path(relative), declaration)
                elif isinstance(source, dict) and kind in (None, "plugin"):
                    remote.append(({
                        "name": declaration["name"], "description": declaration.get("description", ""),
                        "kind": "plugin", "version": declaration.get("version"),
                        **presentation_metadata(declaration),
                    }, {"remote_source": source, "declaration": declaration}))
        add(root)
        if kind in (None, "skill"):
            prefix = root + "/" if root else ""
            for marker in sorted(files):
                if not marker.startswith(prefix) or not marker.endswith("/SKILL.md"):
                    continue
                relative = PurePosixPath(marker[len(prefix):])
                if len(relative.parts) == 2 or (
                    relative.parts[0] == "skills" and len(relative.parts) in (3, 4)
                ):
                    add(str(PurePosixPath(marker).parent))

        def describe(candidate):
            relative, declaration, package_kind, manifest = candidate
            if package_kind == "skill":
                interface = str(PurePosixPath(relative) / "agents/openai.yaml")
                info = skill_metadata(read(str(PurePosixPath(relative) / "SKILL.md")),
                                      read(interface) if interface in files else None)
                info.setdefault("name", PurePosixPath(relative).name)
                info.update(kind="skill")
            else:
                value = json.loads(read(manifest)) if manifest else {}
                value.update({key: item for key, item in declaration.items() if key not in {"source", "strict"}})
                info = {"name": value.get("name", PurePosixPath(relative).name),
                        "description": value.get("description", ""), "kind": package_kind,
                        "version": value.get("version"), **presentation_metadata(value)}
            selection = {"path": relative}
            if declaration:
                selection["declaration"] = declaration
            return info, selection

        # Only independent HTTP metadata reads run in parallel. The caller owns
        # the single catalog transaction; worker threads never touch SQLite.
        wanted = len(candidates) + len(remote) if limit is None else limit
        with ThreadPoolExecutor(max_workers=8) as executor:
            entries = [*executor.map(describe, candidates[:wanted]),
                       *remote[:max(0, wanted - len(candidates))]]
        return {**{key: selected[key] for key in ("repository", "revision", "path")}, "entries": entries,
                "complete": wanted >= len(candidates) + len(remote)}

    def _snapshot_tree(self, locator, *, refresh=False):
        snapshot = self.cache.snapshot(locator, refresh=refresh)
        root = snapshot["root"]
        return {"repository": snapshot["repository"], "revision": snapshot["revision"],
                "path": snapshot["path"], "fetched_at": time.time(), "cache": root,
                "tree": {"tree": [{"path": item.relative_to(root).as_posix(), "type": "blob"}
                                  for item in root.rglob("*") if item.is_file()]}}

    def _tree(self, locator, *, refresh=False, contents=False):
        repository = locator["repository"]
        ref = locator.get("revision") or locator.get("ref") or "HEAD"
        path = self.cache._relative(locator.get("path", ""))
        directory = self.cache.root / hashlib.sha256(repository.encode()).hexdigest() / "metadata"
        if not self.cache.cache_only:
            directory.mkdir(parents=True, exist_ok=True)
        key = hashlib.sha256(json.dumps([ref, path, locator.get("_github_tail")]).encode()).hexdigest()
        selected_path = directory / (key + ".json")
        selected = self.cache._read(selected_path)
        fixed = bool(re.fullmatch(r"[0-9a-fA-F]{40,64}", str(ref)))
        if not selected or not fixed and not self.cache.cache_only and (refresh or time.time() - selected["fetched_at"] >= self.cache.ttl):
            if self.cache.cache_only and not fixed:
                return self._snapshot_tree(locator)
            try:
                revision, path = self.cache._github_version(locator, ref, path, fixed)
            except (PackageError, OSError, HTTPException) as error:
                if not contents or not metadata_unavailable(error):
                    raise
                return self._snapshot_tree(locator, refresh=refresh)
            selected = {"repository": repository, "revision": revision, "path": path, "fetched_at": time.time()}
            if not self.cache.cache_only:
                self.cache._write(selected_path, selected)
        tree_path = directory / (selected["revision"] + ".tree.json")
        tree = self.cache._read(tree_path)
        if tree is None:
            if self.cache.cache_only:
                return self._snapshot_tree({**locator, "revision": selected["revision"], "path": selected["path"]})
            slug = urlsplit(repository).path.strip("/")
            try:
                tree = self.cache._json_url(f"https://api.github.com/repos/{slug}/git/trees/{selected['revision']}?recursive=1",
                                            max_bytes=8 * 1024 * 1024)
            except (PackageError, OSError, HTTPException) as error:
                if not contents or not metadata_unavailable(error):
                    raise
                return self._snapshot_tree({**locator, "revision": selected["revision"], "path": selected["path"]})
            self.cache._write(tree_path, tree)
        return {**selected, "tree": tree, "cache": directory / selected["revision"]}

    def _file(self, selected, path):
        path = self.cache._relative(path)
        target = selected["cache"] / path
        if target.is_file():
            return target.read_bytes()
        if self.cache.cache_only:
            snapshot = self.cache.snapshot({"repository": selected["repository"], "revision": selected["revision"]})
            source = snapshot["root"] / path
            if not source.is_file():
                raise PackageError(f"cannot read extension metadata {path}: file not found")
            return source.read_bytes()
        slug = urlsplit(selected["repository"]).path.strip("/")
        url = f"https://raw.githubusercontent.com/{slug}/{selected['revision']}/" + quote(path, safe="/")
        request = Request(url, headers={"User-Agent": "Agentic-Research-OS"})
        try:
            with urlopen(request, timeout=self.cache.timeout) as response:
                content = response.read(1024 * 1024 + 1)
        except (OSError, HTTPException) as error:
            if not metadata_unavailable(error):
                raise PackageUnavailable(f"extension metadata could not be read: {error}") from error
            snapshot = self.cache.snapshot({"repository": selected["repository"], "revision": selected["revision"]})
            source = snapshot["root"] / path
            if not source.is_file():
                raise PackageError(f"cannot read extension metadata {path}: file not found") from error
            content = source.read_bytes()
        if len(content) > 1024 * 1024:
            raise PackageError("extension metadata exceeds 1 MiB")
        target.parent.mkdir(parents=True, exist_ok=True)
        with tempfile.NamedTemporaryFile(dir=target.parent, delete=False) as temporary:
            temporary.write(content)
        os.replace(temporary.name, target)
        return content

