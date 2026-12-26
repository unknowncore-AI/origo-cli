"""Public extension discovery and selected-source installation in one store."""
from __future__ import annotations

import base64
from http.client import HTTPException
import json
from pathlib import Path
import posixpath
import re
import tempfile
import time
from urllib.parse import urlparse, quote
from urllib.request import Request, urlopen
import uuid

from .bundles import bundled_catalog, install_bundle
from .packages import PackageError, PackageConflict, PackageUnavailable, _json
from .source_packages import MARKETS, child, package_info, repository_packages, materialize
from .source_repositories import RepositoryCache, SourceCacheMiss, metadata_unavailable
from .source_metadata import presentation_metadata
from .research_environments import SYSTEMS, environment_metadata, software_for_url, software_identity


DEFAULT_SOURCES = (
    # The final value declares environment content for the built-in catalogue;
    # None leaves installed/bundled content to its actual package manifests.
    ("installed", "Installed", "aros://installed", "installed", None),
    ("bundled", "Qiushi Engine", "aros://bundled", "bundled", None),
    ("huggingface-skills", "Hugging Face", "https://github.com/huggingface/skills", "repository", False),
    ("anthropic-skills", "Anthropic", "https://github.com/anthropics/skills", "repository", False),
    ("openai-skills", "OpenAI", "https://github.com/openai/skills/tree/main/skills/.curated", "repository", False),
    ("claude-plugins", "Claude Plugins", "https://github.com/anthropics/claude-plugins-official", "repository", False),
    ("seedenv", "SeedEnv", "https://github.com/" + SYSTEMS["seedenv"]["repository"], "research_software", True),
    ("hss-research", "HSS", "https://github.com/" + SYSTEMS["hss-research"]["repository"], "research_software", True),
    ("iop-lab", "IOP", "https://github.com/" + SYSTEMS["iop-lab"]["repository"], "research_software", True),
    ("optics-photonics", "Optics-Photonics-AI-Lab", "https://github.com/" + SYSTEMS["optics-photonics"]["repository"], "research_software", True),
    ("mcp-registry", "MCP Registry", "https://registry.modelcontextprotocol.io", "mcp_registry", False),
)
CACHE_SECONDS = 1800
CATALOG_FORMAT = 4
PRESENTATION_FIELDS = ("display_name", "icon_url", "publisher", "homepage")


def _identity(value):
    return uuid.uuid5(uuid.NAMESPACE_URL, value).hex


def _name(value):
    return re.sub(r"[^A-Za-z0-9_.-]+", "-", str(value)).strip("-.")[:128] or "extension"


def _public_source(source):
    result = {key: source[key] for key in ("source_id", "label", "url")}
    if (result["source_id"] == "bundled" and result["url"] == "aros://bundled"
            and result["label"] in ("AROS", "Origo")):
        result["label"] = "Qiushi Engine"
    software = software_for_url(result["url"])
    if software:
        result["url"] = "https://github.com/" + SYSTEMS[software]["repository"]
        label = str(result["label"]).strip()
        legacy_labels = {"iop-lab": {"IOP Runtime"}, "optics-photonics": {"Optics-Photonics AI Lab", "OP-AI-Lab"}}.get(software, set())
        if label in legacy_labels or software_for_url(label) == software or software_for_url("https://github.com/" + label) == software:
            result["label"] = SYSTEMS[software]["display_name"]
    return result


def _fetch_json(url):
    try:
        with urlopen(Request(url, headers={"User-Agent": "Agentic-Research-OS", "Accept": "application/json"}), timeout=25) as response:
            data = response.read(8 * 1024 * 1024 + 1)
    except (OSError, HTTPException) as error:
        raise PackageUnavailable(f"cannot read extension source: {error}") from error
    if len(data) > 8 * 1024 * 1024:
        raise PackageError("extension index exceeds 8 MiB")
    try:
        return json.loads(data)
    except ValueError as error:
        raise PackageError(f"cannot read extension source: {error}") from error


class ExtensionSources:
    def __init__(self, store, *, source_workspace=None, cache_only=False):
        if store.read_only and not cache_only:
            raise PackageError("extension discovery requires a writable metadata cache")
        self.store, self.db = store, store.db
        self.cache = RepositoryCache(store.root / ".sources", workspace=store.working_root,
                                     source_workspace=source_workspace, cache_only=cache_only)
        if cache_only:
            tables = {row[0] for row in self.db.execute("SELECT name FROM sqlite_master WHERE type='table'")}
            if not {"extension_sources", "extension_source_entries", "extension_source_operations",
                    "extension_source_http_cache"}.issubset(tables):
                raise SourceCacheMiss("extension source catalogue")
            return
        self.db.executescript("""
            CREATE TABLE IF NOT EXISTS extension_sources(
                source_id TEXT PRIMARY KEY,url TEXT UNIQUE NOT NULL,label TEXT NOT NULL,
                kind TEXT NOT NULL,enabled INTEGER NOT NULL,builtin INTEGER NOT NULL,
                fetched REAL,catalog TEXT,error TEXT);
            CREATE TABLE IF NOT EXISTS extension_source_entries(
                entry_id TEXT PRIMARY KEY,source_id TEXT NOT NULL,value TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS extension_source_operations(
                operation_id TEXT PRIMARY KEY,request TEXT NOT NULL,result TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS extension_source_http_cache(
                url TEXT PRIMARY KEY,fetched REAL NOT NULL,value TEXT NOT NULL);
        """)
        with self.store._transaction():
            self.db.execute("UPDATE extension_sources SET label='Optics-Photonics-AI-Lab' WHERE source_id='optics-photonics' "
                            "AND builtin=1 AND label IN ('Optics-Photonics AI Lab','OP-AI-Lab')")
            self.db.execute("UPDATE extension_sources SET label='IOP' WHERE source_id='iop-lab' AND builtin=1 AND label='IOP Runtime'")
            for sid, label, url, kind, _environment in DEFAULT_SOURCES:
                if kind == "research_software":
                    existing = [row for row in self.db.execute("SELECT source_id,url,kind,label FROM extension_sources").fetchall()
                                if software_for_url(row["url"]) == sid]
                    if existing:
                        for row in existing:
                            # Preserve subscription IDs, labels and removal. A
                            # duplicate historical URL remains a lookup alias;
                            # all public links and release discovery are canonical.
                            canonical = url if not self.db.execute(
                                "SELECT 1 FROM extension_sources WHERE url=? AND source_id<>?", (url, row["source_id"])
                            ).fetchone() else row["url"]
                            normalized_label = _public_source(row)["label"]
                            if row["url"] != canonical or row["kind"] != kind or row["label"] != normalized_label:
                                self.db.execute("UPDATE extension_sources SET url=?,kind=?,label=?,fetched=NULL,catalog=NULL,error=NULL WHERE source_id=?",
                                                (canonical, kind, normalized_label, row["source_id"]))
                        continue
                self.db.execute("INSERT OR IGNORE INTO extension_sources(source_id,url,label,kind,enabled,builtin) VALUES(?,?,?,?,1,1)",
                                (sid, url, label, kind))

    def list(self):
        return {"sources": [self._source(row) for row in self.db.execute("SELECT * FROM extension_sources WHERE enabled=1 ORDER BY rowid")]}

    @staticmethod
    def _source(row):
        return {**_public_source(row), "kind": row["kind"], "enabled": bool(row["enabled"]), "builtin": bool(row["builtin"])}

    def _describe(self, url, label=None):
        url = str(url).strip().rstrip("/")
        if not url:
            raise PackageError("provide an extension source URL")
        parsed = urlparse(url)
        if parsed.password or parsed.username and parsed.scheme != "ssh":
            raise PackageError("use an extension URL without embedded credentials")
        if parsed.hostname == "raw.githubusercontent.com":
            pieces = parsed.path.strip("/").split("/")
            if len(pieces) >= 4:
                url = "https://github.com/" + "/".join(pieces[:2]) + "/blob/" + "/".join(pieces[2:])
        from .release_packages import is_archive_url
        software = software_for_url(url)
        if software:
            kind = "research_software"
            url = "https://github.com/" + SYSTEMS[software]["repository"]
        elif is_archive_url(url):
            kind = "archive"
        elif "registry.modelcontextprotocol.io" == urlparse(url).hostname or url.endswith("/v0.1/servers"):
            kind = "mcp_registry"
            url = url.removesuffix("/v0.1/servers")
        elif urlparse(url).path.endswith(".json") and "github.com" != urlparse(url).hostname:
            kind = "marketplace"
        elif urlparse(url).scheme in {"http", "https"} and urlparse(url).hostname not in {"github.com", "www.github.com", "gitlab.com", "bitbucket.org"} and not urlparse(url).path.endswith(".git"):
            kind = "mcp"
        else:
            kind = "repository"
        prior = self.db.execute("SELECT * FROM extension_sources WHERE url=?", (url,)).fetchone()
        if not prior and software:
            prior = next((row for row in self.db.execute("SELECT * FROM extension_sources ORDER BY builtin DESC,rowid")
                          if software_for_url(row["url"]) == software), None)
        if prior:
            source = self._source(prior)
            if label:
                source["label"] = label
            return source
        return {"source_id": "source-" + _identity(url), "label": label or urlparse(url).path.strip("/").removesuffix(".git") or urlparse(url).hostname or url,
                "url": url, "kind": kind, "enabled": True, "builtin": False}

    def _change(self, request, operation_id, action):
        with self.store._transaction():
            if operation_id:
                previous = self.db.execute("SELECT request,result FROM extension_source_operations WHERE operation_id=?", (operation_id,)).fetchone()
                if previous:
                    if previous["request"] != _json(request):
                        raise PackageConflict("operation_id belongs to another source change")
                    return json.loads(previous["result"])
            result = action()
            if operation_id:
                self.db.execute("INSERT INTO extension_source_operations VALUES(?,?,?)", (operation_id, _json(request), _json(result)))
            return result

    def add(self, url, label=None, operation_id=None):
        source = self._describe(url, label)
        source["enabled"] = True
        def action():
            self.db.execute("INSERT INTO extension_sources(source_id,url,label,kind,enabled,builtin) VALUES(?,?,?,?,1,?) "
                            "ON CONFLICT(source_id) DO UPDATE SET enabled=1,label=excluded.label",
                            (source["source_id"], source["url"], source["label"], source["kind"], int(source["builtin"])))
            return {"source": source}
        return self._change({"action": "add", "url": str(url).strip().rstrip("/"), "label": label}, operation_id, action)

    def remove(self, source_id, operation_id=None):
        if source_id == "installed":
            raise PackageError("installed extensions are managed by their package actions")
        def action():
            changed = self.db.execute("UPDATE extension_sources SET enabled=0 WHERE source_id=? AND enabled=1", (source_id,)).rowcount
            return {"source_id": source_id, "removed": bool(changed)}
        return self._change({"action": "remove", "source_id": source_id}, operation_id, action)

    def _remember(self, source, info, locator):
        identity = _json({"source": source["source_id"], "locator": locator, "name": info["name"]})
        entry_id = "external-" + _identity(identity)
        entry = {"entry_id": entry_id, "name": _name(info["name"]), "description": info.get("description", ""),
                 "kind": info["kind"], "url": info.get("url", source["url"]), "source": _public_source(source)}
        if info.get("version"):
            entry["version"] = str(info["version"])
        entry.update({key: info[key] for key in PRESENTATION_FIELDS if isinstance(info.get(key), str) and info[key]})
        entry.update(environment_metadata(info))
        if info.get("_icon_path") and locator.get("repository") and locator.get("ref"):
            repository = urlparse(locator["repository"])
            icon = posixpath.normpath(posixpath.join(locator.get("path", ""), info["_icon_path"]))
            if repository.hostname == "github.com" and not icon.startswith(("/", "../")):
                entry["icon_url"] = "https://raw.githubusercontent.com" + repository.path.removesuffix(".git") + "/" + locator["ref"] + "/" + quote(icon, safe="/")
        previous = self.db.execute("SELECT value FROM extension_source_entries WHERE entry_id=?", (entry_id,)).fetchone()
        if self.cache.cache_only and previous is None:
            raise SourceCacheMiss(entry_id)
        value = {**(json.loads(previous[0]) if previous else {}), **entry, "_locator": locator}
        value.pop("installed", None)
        if "environment" not in entry:
            value.pop("environment", None)
        if not self.cache.cache_only:
            self.db.execute("INSERT INTO extension_source_entries VALUES(?,?,?) ON CONFLICT(entry_id) DO UPDATE SET value=excluded.value",
                            (entry_id, source["source_id"], _json(value)))
        return value

    def _remember_many(self, source, selections):
        if self.cache.cache_only:
            return [self._remember(source, info, locator) for info, locator in selections]
        with self.store._transaction():
            return [self._remember(source, info, locator) for info, locator in selections]

    def _entry(self, entry_id):
        row = self.db.execute("SELECT value FROM extension_source_entries WHERE entry_id=?", (entry_id,)).fetchone()
        if not row:
            raise PackageError("extension selection was not found; search or inspect its source again")
        return json.loads(row[0])

    def _view(self, entry):
        value = {key: item for key, item in entry.items() if not key.startswith("_") and key != "installed"}
        value.update(environment_metadata(entry))
        value["source"] = _public_source(entry["source"])
        software = software_for_url(value.get("url"))
        if software:
            value["url"] = "https://github.com/" + SYSTEMS[software]["repository"]
        locator = entry["_locator"]
        selected = (entry.get("installed") or {}).get("ref", {})
        if selected.get("kind") == entry["kind"]:
            receipt = self.store.current(selected["kind"], selected["name"])
            if receipt and (locator["type"] != "research_software" or self._installed_software(receipt) == locator["software"]):
                value["installed"] = self._installed_view(receipt)
                return value
        if locator["type"] == "installed":
            receipt = self.store.current(locator["kind"], locator["name"])
            if receipt:
                value["installed"] = self._installed_view(receipt)
        elif locator["type"] == "bundled":
            item = next((item for item in bundled_catalog(self.store)["items"] if item["bundle_id"] == locator["bundle_id"]), None)
            if item and item.get("installed"):
                value["installed"] = item["installed"]
        row = self.db.execute("SELECT i.receipt FROM installed i JOIN operations o ON json_extract(o.result,'$.revision')=json_extract(i.receipt,'$.revision') "
                              "WHERE i.kind=? AND json_extract(o.request,'$.source')=? LIMIT 1", (entry["kind"], "external:" + entry["entry_id"])).fetchone()
        if row:
            value["installed"] = self._installed_view(json.loads(row[0]))
        elif locator["type"] == "repository":
            row = self.db.execute(
                "SELECT i.receipt FROM installed i JOIN operations o "
                "ON json_extract(o.result,'$.revision')=json_extract(i.receipt,'$.revision') "
                "AND json_extract(o.result,'$.name')=i.name AND json_extract(o.result,'$.kind')=i.kind "
                "JOIN extension_source_entries e ON json_extract(o.request,'$.source')='external:'||e.entry_id "
                "WHERE i.kind=? AND e.source_id=? AND json_extract(e.value,'$.name')=? "
                "AND json_extract(e.value,'$._locator.type')='repository' "
                "AND json_extract(e.value,'$._locator.repository')=? "
                "AND COALESCE(json_extract(e.value,'$._locator.path'),'')=? "
                "ORDER BY i.name=? DESC,i.name LIMIT 1",
                (entry["kind"], entry["source"]["source_id"], entry["name"], locator["repository"],
                 locator.get("path", ""), entry["name"])).fetchone()
            if row:
                value["installed"] = self._installed_view(json.loads(row[0]))
        elif locator["type"] == "research_software":
            # Keep the catalogue card associated with its installed software
            # when a new release appears, including user-chosen package names.
            for installed in self.db.execute("SELECT receipt FROM installed WHERE kind='plugin' ORDER BY name=? DESC,name",
                                             (entry["name"],)).fetchall():
                receipt = json.loads(installed[0])
                if self._installed_software(receipt) == locator["software"]:
                    value["installed"] = self._installed_view(receipt)
                    break
        return value

    def _installed_software(self, receipt):
        if receipt["kind"] != "plugin":
            return None
        source = self.store.installation_source(receipt)
        if source and source.startswith("external:"):
            row = self.db.execute("SELECT value FROM extension_source_entries WHERE entry_id=?", (source.removeprefix("external:"),)).fetchone()
            software = software_identity(json.loads(row[0])) if row else None
            if software:
                return software
        return software_identity(self.store._catalog_item(receipt))

    def _installed_view(self, receipt):
        view = self.store._view(receipt, None)
        metadata = self.store._catalog_item(receipt)
        for key in ("has_mcp_services", "environment"):
            if key in metadata:
                view[key] = metadata[key]
        return view

    def _repository_entries(self, source, kind=None, limit=None, *, refresh=False):
        from .source_catalog import RepositoryCatalog
        selected = self._local_scope(self.cache.resolve(source["url"]))
        snapshot = RepositoryCatalog(self.cache).entries(selected, kind, limit, refresh=refresh)
        if snapshot is None:
            snapshot = self._market_root(self.cache.snapshot(selected, refresh=refresh), source["url"])
            entries = repository_packages(snapshot)
        else:
            entries = snapshot["entries"]
        selections = []
        for info, selection in entries:
            locator = {"type": "repository", "repository": snapshot["repository"], "ref": snapshot["revision"], **selection}
            info["url"] = self._package_url(snapshot["repository"], snapshot["revision"], selection.get("path", ""))
            selections.append((info, locator))
        return self._remember_many(source, selections), snapshot.get("complete", True)

    @staticmethod
    def _market_root(snapshot, url):
        if urlparse(url).path.endswith("/marketplace.json"):
            path = Path(snapshot.get("path", ""))
            if path.name == ".claude-plugin":
                path = path.parent
            elif path.parts[-2:] == (".agents", "plugins"):
                path = path.parent.parent
            return {**snapshot, "path": "" if str(path) == "." else path.as_posix()}
        return snapshot

    @staticmethod
    def _package_url(repository, revision, path):
        if urlparse(repository).hostname == "github.com":
            return repository.removesuffix(".git") + "/tree/" + revision + ("/" + path if path and path != "." else "")
        return repository

    def _local_scope(self, locator):
        parsed = urlparse(locator["repository"])
        if parsed.scheme == "file":
            path = self.cache.local_path(locator["repository"]).resolve()
            if not path.is_relative_to(self.store.working_root.resolve()):
                raise PackageError("local extension sources must be inside the research workspace")
        return locator

    def _marketplace_entries(self, source):
        document = self._fetch_json(source["url"])
        items = []
        for declaration in document.get("plugins", []):
            if document.get("format") == 1:
                versions = declaration.get("versions", [])
                latest = declaration.get("dist-tags", {}).get("latest")
                version = next((v for v in versions if v.get("version") == latest), versions[0] if versions else None)
                if not version:
                    continue
                raw = version["source"]
                remote = ({"source": "npm", "package": declaration["name"], "version": version["version"], "registry": raw.get("registry")} if raw["type"] == "npm"
                          else {"source": "git-subdir", "url": raw["url"], "ref": raw["commit"], "path": raw.get("path", "")})
                description = declaration.get("description", "")
                if isinstance(description, dict):
                    description = description.get("en", next(iter(description.values()), ""))
                info = {"name": declaration["name"], "description": description, "version": version["version"], "kind": "plugin"}
            else:
                remote = declaration.get("source")
                if not isinstance(remote, dict) or remote.get("source") == "local":
                    raise PackageError("relative marketplace packages require the repository URL")
                info = {"name": declaration["name"], "description": declaration.get("description", ""), "version": declaration.get("version"), "kind": "plugin"}
            info.update(presentation_metadata(declaration))
            items.append((info, {"type": "remote", "remote_source": remote, "declaration": declaration}))
        return self._remember_many(source, items)

    def _catalog(self, source, kind=None, limit=None, *, refresh=False):
        row = self.db.execute("SELECT fetched,catalog FROM extension_sources WHERE source_id=?", (source["source_id"],)).fetchone()
        catalog = json.loads(row["catalog"]) if row and row["catalog"] else {}
        catalog = catalog if isinstance(catalog, dict) and catalog.get("format") == CATALOG_FORMAT else {}
        key = kind or "all"
        cached = catalog.get(key) or (catalog.get("all") if source["kind"] == "research_software" else None)
        if not refresh and source["kind"] == "research_software" and cached:
            return [self._entry(eid) for eid in cached["entries"]], cached["complete"]
        if (not refresh and source["kind"] != "research_software" and cached
                and (self.cache.cache_only or time.time() - cached["fetched"] < CACHE_SECONDS) and row["fetched"]
                and (cached["complete"] or limit is not None and len(cached["entries"]) >= limit)):
            return [self._entry(eid) for eid in cached["entries"]], cached["complete"]
        if self.cache.cache_only:
            raise SourceCacheMiss(source["source_id"])
        complete = True
        if source["kind"] == "research_software":
            from .research_software import catalogue, discover, software_for_url
            software = software_for_url(source["url"])
            if refresh:
                selections = discover(software, lambda url: self._cached_json(url, refresh=True), repository_cache=self.cache)
                previous = [self._entry(eid) for eid in cached["entries"]] if cached else []
                selections = [({**next((entry for entry in previous if entry["_locator"] == locator), {}), **info}, locator)
                              for info, locator in selections]
            else:
                selections = catalogue(software)
            items = self._remember_many(source, selections)
        elif source["kind"] == "archive":
            from .release_packages import release_asset
            locator = release_asset(source["url"], lambda url: self._cached_json(url, refresh=refresh))
            info = package_info(self._package_root(locator))
            if not info:
                raise PackageError("archive has no installable Skill, MCP or plugin package")
            items = self._remember_many(source, [(info, locator)])
        elif source["kind"] == "mcp":
            from .registry import direct_remote
            server = direct_remote(source["url"])
            items = [self._remember(source, {"name": server["name"], "description": server["description"], "kind": "mcp", "url": source["url"]}, {"type": "registry", "server": server})]
        else:
            if source["kind"] == "marketplace":
                items = self._marketplace_entries(source)
            else:
                items, complete = self._repository_entries(source, kind, limit, refresh=refresh)
        with self.store._transaction():
            row = self.db.execute("SELECT catalog FROM extension_sources WHERE source_id=?", (source["source_id"],)).fetchone()
            catalog = json.loads(row[0]) if row and row[0] else {}
            if refresh or not isinstance(catalog, dict) or catalog.get("format") != CATALOG_FORMAT:
                catalog = {"format": CATALOG_FORMAT}
            now = time.time()
            catalog[key] = {"fetched": now, "entries": [item["entry_id"] for item in items], "complete": complete}
            if source["kind"] == "research_software":
                catalog["all"] = catalog[key]
            self.db.execute("UPDATE extension_sources SET fetched=?,catalog=?,error=NULL WHERE source_id=?", (now, _json(catalog), source["source_id"]))
        return items, complete

    def _fetch_json(self, url):
        if self.cache.source_workspace is not None and urlparse(url).scheme == "file":
            self._local_scope({"repository": url})
            url = self.cache.local_path(url).as_uri()
        return _fetch_json(url)

    def _cached_json(self, url, *, refresh=False):
        row = self.db.execute("SELECT fetched,value FROM extension_source_http_cache WHERE url=?", (url,)).fetchone()
        if row and (self.cache.cache_only or not refresh and time.time() - row["fetched"] < CACHE_SECONDS):
            return json.loads(row["value"])
        if self.cache.cache_only:
            raise SourceCacheMiss(url)
        value = self._fetch_json(url)
        self.db.execute("INSERT INTO extension_source_http_cache VALUES(?,?,?) ON CONFLICT(url) DO UPDATE SET fetched=excluded.fetched,value=excluded.value",
                        (url, time.time(), _json(value)))
        self.db.commit()
        return value

    def search(self, query="", kind=None, source_id=None, cursor=None, limit=30, environment=None, refresh=False):
        if query is None:
            query = ""
        if not isinstance(query, str):
            raise PackageError("query must be text")
        if kind not in (None, "skill", "plugin", "mcp"):
            raise PackageError("kind must be skill, plugin or mcp")
        if type(limit) is not int or not 1 <= limit <= 100:
            raise PackageError("limit must be an integer from 1 to 100")
        if environment is not None and not isinstance(environment, bool):
            raise PackageError("environment must be true or false")
        if source_id is not None and (not isinstance(source_id, str) or not source_id.strip()):
            raise PackageError("source_id must name a source or be omitted")
        if cursor is not None and not isinstance(cursor, str):
            raise PackageError("cursor must be the next_cursor from a search")
        if not isinstance(refresh, bool):
            raise PackageError("refresh must be true or false")
        sources = [source for source in self.list()["sources"] if source_id is None or source["source_id"] == source_id]
        if source_id and not sources:
            raise PackageError("extension source was not found")
        if source_id is None:
            if environment is not None:
                declared = {url: supports_environment for _, _, url, _, supports_environment in DEFAULT_SOURCES}
                sources = [source for source in sources
                           if declared.get(source["url"]) in (None, environment)]
            if environment is True:
                sources = [source for source in sources if source["kind"] not in {"mcp", "mcp_registry"}]
            preferred = {"skill": ("openai-skills", "huggingface-skills", "anthropic-skills"),
                         "plugin": ("seedenv", "hss-research", "iop-lab", "optics-photonics", "claude-plugins", "anthropic-skills", "huggingface-skills"),
                         "mcp": ("mcp-registry",)}.get(kind, ())
            sources.sort(key=lambda source: (
                source["kind"] in {"installed", "bundled"},
                preferred.index(source["source_id"]) if source["source_id"] in preferred else len(preferred),
                kind == "mcp" and source["kind"] not in {"mcp_registry", "mcp"},
            ))
        signature = [CATALOG_FORMAT, query, kind, source_id, environment, [source["source_id"] for source in sources]]
        position = {"index": 0, "offset": 0, "signature": signature}
        if refresh:
            position["refresh"] = True
        if cursor:
            try:
                position = json.loads(base64.urlsafe_b64decode(cursor))
                if (position["signature"] != signature
                        or type(position["index"]) is not int or not 0 <= position["index"] < len(sources)
                        or type(position["offset"]) is not int or position["offset"] < 0):
                    raise ValueError()
            except (ValueError, KeyError, TypeError):
                raise PackageError("extension sources changed or search cursor is invalid; search again") from None
        refresh = position.get("refresh", False)
        if self.cache.cache_only and refresh:
            raise SourceCacheMiss("source refresh")
        items, errors = [], []
        while position["index"] < len(sources) and len(items) < limit:
            source = sources[position["index"]]
            refresh_source = refresh and position["offset"] == 0
            try:
                if source["kind"] == "mcp_registry":
                    if kind not in (None, "mcp") or environment is True:
                        page = {"items": []}
                    else:
                        from .registry import RegistrySource

                        def registry_json(url):
                            try:
                                return self._cached_json(url, refresh=refresh_source)
                            except (PackageError, OSError, ValueError) as error:
                                row = self.db.execute("SELECT value FROM extension_source_http_cache WHERE url=?", (url,)).fetchone() if refresh else None
                                if not row:
                                    raise
                                errors.append({"source_id": source["source_id"], "error": str(error)})
                                return json.loads(row[0])

                        page = RegistrySource(source["url"], source_id=source["source_id"], label=source["label"],
                            fetch_json=registry_json).search(
                                query=query, cursor=position.get("remote"), limit=100)
                    selected = page["items"][position["offset"]:position["offset"] + limit - len(items)]
                    entries = self._remember_many(source, [(item, {"type": "registry", "server": item["_registry"]}) for item in selected])
                    items.extend(self._view(entry) for entry in entries)
                    position["offset"] += len(selected)
                    if position["offset"] < len(page["items"]):
                        break
                    if page.get("next_cursor"):
                        position["remote"] = page["next_cursor"]
                        position["offset"] = 0
                        if items:
                            break
                        continue
                else:
                    complete = True
                    if source["kind"] == "installed":
                        entries = []
                        for row in self.db.execute("SELECT kind,name,receipt FROM installed ORDER BY kind,name").fetchall():
                            receipt = json.loads(row["receipt"])
                            _, root = self.store._package(row["kind"], row["name"], None)
                            info = package_info(root) or {"name": row["name"], "kind": row["kind"], "description": ""}
                            if row["kind"] == "plugin":
                                metadata = self.store._catalog_item(receipt)
                                info.update({key: metadata[key] for key in ("environment", "display_name", "has_mcp_services") if key in metadata})
                            info.update(name=row["name"], kind=row["kind"], url="workspace:///" + root.relative_to(self.store.working_root).as_posix())
                            entry = self._remember(source, info, {"type": "installed", "kind": row["kind"], "name": row["name"], "revision": receipt["revision"]})
                            installed = self.store._view(receipt, None)
                            if "has_mcp_services" in info:
                                installed["has_mcp_services"] = info["has_mcp_services"]
                            entries.append({**entry, "installed": installed})
                    elif source["kind"] == "bundled":
                        entries = []
                        for info in bundled_catalog(self.store)["items"]:
                            entry = self._remember(source, {**info, "url": source["url"]}, {"type": "bundled", "bundle_id": info["bundle_id"], "version": info["version"]})
                            entries.append({**entry, "installed": info.get("installed")})
                    else:
                        try:
                            entries, complete = self._catalog(source, kind,
                                None if query.strip() or environment is not None else position["offset"] + limit - len(items),
                                refresh=refresh_source)
                        except (PackageError, OSError, ValueError) as error:
                            if not refresh:
                                raise
                            row = self.db.execute("SELECT catalog FROM extension_sources WHERE source_id=?", (source["source_id"],)).fetchone()
                            cached = json.loads(row[0]) if row and row[0] else {}
                            cached = (cached.get(kind or "all") or cached.get("all")) if isinstance(cached, dict) else None
                            if not cached:
                                raise
                            errors.append({"source_id": source["source_id"], "error": str(error)})
                            entries, complete = [self._entry(eid) for eid in cached["entries"]], True
                    words = query.casefold().split()
                    entries = [item for item in entries if (kind is None or item["kind"] == kind) and all(word in " ".join(item.get(field, "") for field in ("name", "description", "display_name", "publisher")).casefold() for word in words)]
                    if environment is not None:
                        entries = [item for item in entries if ("environment" in environment_metadata(item)) == environment]
                    count = min(max(0, len(entries) - position["offset"]), limit - len(items))
                    items.extend(self._view(item) for item in entries[position["offset"]:position["offset"] + count])
                    position["offset"] += count
                    if position["offset"] < len(entries) or not complete:
                        break
            except (PackageError, OSError, ValueError) as error:
                errors.append({"source_id": source["source_id"], "error": str(error)})
            position = {"index": position["index"] + 1, "offset": 0, "signature": signature}
            if refresh:
                position["refresh"] = True
            next_kind = sources[position["index"]]["kind"] if position["index"] < len(sources) else None
            if items and next_kind not in {"installed", "bundled"} and not (
                    source["kind"] == "research_software" and next_kind == "research_software"):
                break
        result = {"items": items}
        if position["index"] < len(sources):
            result["next_cursor"] = base64.urlsafe_b64encode(_json(position).encode()).decode()
        if errors:
            result["errors"] = errors
        return result

    def _resolve_remote(self, entry, *, refresh=False):
        locator = entry["_locator"]
        if refresh and locator["type"] == "research_software":
            locator = {"type": "research_software", "software": locator["software"]}
            entry = {**entry, "_locator": locator}
        if locator["type"] == "installed":
            receipt = self.store.current(locator["kind"], locator["name"])
            software = self._installed_software(receipt) if receipt else None
            if software:
                from .research_software import catalogue
                info, latest = catalogue(software)[0]
                source = self._describe(info["url"])
                resolved = self._resolve_remote(self._remember(source, info, latest), refresh=refresh)
                return {**resolved, "installed": self._installed_view(receipt)}
            source = self.store.installation_source(receipt) if receipt else None
            if source and source.startswith("external:"):
                original = self._entry(source.removeprefix("external:"))
                return self._resolve_remote(original, refresh=refresh)
        if locator["type"] == "research_software" and not (locator.get("release") or locator.get("ref")):
            from .research_software import resolve
            selected = resolve(locator, lambda url: self._cached_json(url, refresh=refresh),
                               repository_cache=self.cache, refresh=refresh)
            if refresh and selected.get("ref"):
                selected["follow_branch"] = True
            return self._remember(entry["source"], {**entry, "version": selected["version"]}, selected)
        if entry.get("_resolved"):
            return self._entry(entry["_resolved"])
        remote = locator.get("remote_source")
        if not remote:
            return entry
        kind = remote.get("source")
        if kind == "archive":
            from .release_packages import release_asset
            locator = release_asset(remote["url"], self._cached_json)
            info = package_info(self._package_root(locator), entry["_locator"].get("declaration"))
            if not info:
                raise PackageError("archive has no reusable Skill or plugin package")
            locator["declaration"] = entry["_locator"].get("declaration", {})
            resolved = self._remember(entry["source"], {**info, "url": locator["url"]}, locator)
            return self._pin_resolution(entry, resolved)
        if kind == "npm":
            if self.cache.cache_only:
                raise SourceCacheMiss(entry["entry_id"])
            registry = (remote.get("registry") or "https://registry.npmjs.org").rstrip("/")
            package = remote.get("package", entry["name"])
            metadata = _fetch_json(registry + "/" + quote(package, safe="@"))
            selected = remote.get("version") or "latest"
            selected = metadata.get("dist-tags", {}).get(selected, selected)
            version = metadata.get("versions", {}).get(selected)
            if not version:
                raise PackageError("npm source requires a published version or distribution tag")
            locator = {"type": "npm", "url": version["dist"]["tarball"], "version": version["version"], "declaration": locator.get("declaration", {})}
            info = package_info(self._package_root(locator), locator.get("declaration"))
            if not info:
                raise PackageError("npm package has no reusable Skill or plugin components")
            info.update(version=version["version"], url=entry["url"])
            resolved = self._remember(entry["source"], info, locator)
            return self._pin_resolution(entry, resolved)
        repository = "https://github.com/" + remote["repo"] if kind == "github" else remote.get("url")
        if kind not in {"github", "url", "git-subdir"} or not repository:
            raise PackageError(f"unsupported marketplace source: {kind}")
        if "://" not in repository:
            repository = "https://github.com/" + repository
        selected = {"repository": repository, "ref": remote.get("sha", remote.get("ref")), "path": remote.get("path", "")}
        snapshot = self.cache.snapshot(self._local_scope(selected))
        info = package_info(child(snapshot["root"], snapshot.get("path", "")), locator.get("declaration"))
        if not info:
            raise PackageError("marketplace entry has no reusable package")
        resolved = self._remember(entry["source"], {**info, "url": self._package_url(snapshot["repository"], snapshot["revision"], snapshot["path"])},
                                  {"type": "repository", "repository": snapshot["repository"], "ref": snapshot["revision"], "path": snapshot["path"], "declaration": locator.get("declaration", {})})
        return self._pin_resolution(entry, resolved)

    def _pin_resolution(self, original, resolved):
        if self.cache.cache_only:
            return resolved
        with self.store._transaction():
            current = self._entry(original["entry_id"])
            if current.get("_resolved"):
                return self._entry(current["_resolved"])
            current["_resolved"] = resolved["entry_id"]
            self.db.execute("UPDATE extension_source_entries SET value=? WHERE entry_id=?", (_json(current), current["entry_id"]))
        return resolved

    def _package_root(self, locator):
        if locator["type"] == "installed":
            return self.store._package(locator["kind"], locator["name"], locator["revision"])[1]
        if locator["type"] == "archive":
            from .release_packages import archive_root
            return archive_root(self.store.root / ".sources", locator, cache_only=self.cache.cache_only)
        if locator["type"] == "npm":
            from .source_repositories import fetch_archive
            path = self.store.root / ".sources" / "npm" / _identity(locator["url"])
            if not path.exists():
                if self.cache.cache_only:
                    raise SourceCacheMiss(locator["url"])
                path.parent.mkdir(parents=True, exist_ok=True)
                return fetch_archive(locator["url"], path)
            return path
        snapshot = self.cache.snapshot(locator)
        return child(snapshot["root"], locator.get("path", ""))

    def _environment_catalogue(self, locator, environment):
        resource = next((item for item in environment.get("resources", [])
                         if isinstance(item, dict) and item.get("kind") == "catalogue"), None)
        if resource is None:
            return None
        relative = resource.get("repository_path")
        if relative and locator["type"] in {"repository", "research_software"}:
            from .source_catalog import RepositoryCatalog
            relative = self.cache._relative(relative)
            repository = locator.get("repository")
            if locator["type"] == "research_software":
                repository = "https://github.com/" + SYSTEMS[locator["software"]]["repository"]
            selection = {"repository": repository, "ref": locator.get("ref") or locator.get("release")}
            if urlparse(repository).hostname == "github.com":
                content = RepositoryCatalog(self.cache).files(selection, [relative])["files"].get(relative)
                if content is None:
                    raise PackageError("The selected environment catalogue is absent from this source")
            else:
                root = self.cache.snapshot(selection)["root"]
                content = child(root, relative).read_bytes()
        else:
            relative = resource.get("package_path")
            if not relative or locator["type"] == "research_software":
                return None
            path = child(self._package_root(locator), relative)
            if not path.is_file():
                raise PackageError("The selected environment catalogue is not a readable file")
            content = path.read_bytes()
        value = json.loads(content)
        if not isinstance(value, dict):
            raise PackageError("An environment catalogue must be an object")
        return value

    def inspect(self, url=None, entry_id=None, connection=None, include_catalogue=False):
        if not isinstance(include_catalogue, bool):
            raise PackageError("include_catalogue must be true or false")
        if bool(url) == bool(entry_id):
            raise PackageError("provide one extension URL or entry_id")
        if url:
            source = self._describe(url)
            if source["kind"] == "mcp_registry" and "/servers/" in urlparse(url).path:
                value = self._cached_json(url)
                server = value.get("server", value)
                entry = self._remember(source, {"name": server["name"], "description": server.get("description", ""), "version": server["version"], "kind": "mcp", "url": url}, {"type": "registry", "server": server})
                return self.inspect(entry_id=entry["entry_id"], connection=connection,
                                    include_catalogue=include_catalogue)
            if source["kind"] in {"marketplace", "mcp_registry", "research_software"}:
                return {"action": "subscribe", "source": source, "requirements": [], "components": [], "unsupported_components": []}
            parsed = urlparse(url)
            if source["kind"] == "archive":
                from .release_packages import release_asset
                locator = release_asset(url, self._cached_json)
                info = package_info(self._package_root(locator))
                if not info:
                    raise PackageError("archive has no installable Skill, MCP or plugin package")
                entry = self._remember(source, {**info, "url": url}, locator)
            elif source["kind"] == "mcp":
                from .registry import direct_remote
                server = direct_remote(url)
                entry = self._remember(source, {"name": _name(parsed.hostname or "remote-mcp"), "kind": "mcp", "description": "", "url": url}, {"type": "registry", "server": server})
            else:
                snapshot = self.cache.snapshot(self._local_scope(self.cache.resolve(url)))
                snapshot = self._market_root(snapshot, url)
                root = child(snapshot["root"], snapshot.get("path", ""))
                if root.is_file() and root.name in {"SKILL.md", "plugin.json", "manifest.json"}:
                    root = root.parent
                info = package_info(root)
                if info is None or any((root / filename).is_file() for filename in MARKETS):
                    return {"action": "subscribe", "source": source, "requirements": [], "components": [], "unsupported_components": []}
                entry = self._remember(source, {**info, "url": url}, {"type": "repository", "repository": snapshot["repository"], "ref": snapshot["revision"], "path": root.relative_to(snapshot["root"]).as_posix()})
        else:
            entry = self._entry(entry_id)
        original_entry_id = entry["entry_id"]
        locator = entry["_locator"]
        follow_branch = locator.get("follow_branch") and not connection
        if follow_branch and self.cache.cache_only:
            raise SourceCacheMiss(original_entry_id)
        refresh = follow_branch or locator["type"] != "research_software" or not (locator.get("release") or locator.get("ref"))
        try:
            entry = self._resolve_remote(entry, refresh=refresh)
        except (PackageError, OSError, HTTPException) as error:
            if not follow_branch or not metadata_unavailable(error):
                raise
            refresh = False
        locator = entry["_locator"]
        if locator["type"] == "research_software":
            from .research_software import inspect, configuration_defaults
            defaults = configuration_defaults(self.store, locator, self._view(entry).get("installed"))
            if connection:
                defaults["deployment"] = connection
            detail = inspect(self.store.root / ".sources", locator, defaults.get("deployment"), repository_cache=self.cache)
            detail["requirements"] = [{**field, **({"default": defaults[field["name"]]} if field["name"] in defaults else {})}
                                      for field in detail["requirements"]]
            installed = entry.get("installed")
            entry = self._remember(entry["source"], {**entry, **{key: detail[key]
                for key in (*PRESENTATION_FIELDS, "description", "environment") if key in detail}}, locator)
            if installed:
                entry["installed"] = installed
            row = self.db.execute("SELECT catalog FROM extension_sources WHERE source_id=? AND kind='research_software'",
                                  (entry["source"]["source_id"],)).fetchone()
            if row and not self.cache.cache_only:
                catalog = json.loads(row["catalog"]) if row["catalog"] else {"format": CATALOG_FORMAT}
                for page in catalog.values():
                    if isinstance(page, dict) and "entries" in page and (refresh or any(
                        eid in {original_entry_id, entry["entry_id"]} for eid in page["entries"]
                    )):
                        page["entries"] = [entry["entry_id"]]
                if "all" not in catalog:
                    catalog["all"] = {"entries": [entry["entry_id"]], "complete": True, "fetched": time.time()}
                self.db.execute("UPDATE extension_sources SET catalog=? WHERE source_id=?",
                                (_json(catalog), entry["source"]["source_id"]))
        elif locator["type"] == "registry":
            from .registry import inspect_registry_entry
            detail = inspect_registry_entry(locator["server"], {"connection": connection} if connection else None)
        elif locator["type"] == "bundled":
            detail = {"requirements": [], "components": [entry["kind"]], "unsupported_components": []}
        elif (locator["type"] == "repository" and "environment" in entry
              and urlparse(locator["repository"]).hostname == "github.com"):
            from .source_catalog import RepositoryCatalog
            detail = RepositoryCatalog(self.cache).package(locator)
            if detail is None:
                raise PackageError("The selected environment has no installable package")
        else:
            detail = package_info(self._package_root(locator), locator.get("declaration"))
        components = sorted({item if isinstance(item, str) else item["kind"] for item in detail["components"]})
        result = {"entry": self._view(entry), "action": "install", "requirements": detail["requirements"],
                  "components": components, "unsupported_components": detail["unsupported_components"]}
        if "environment" in detail:
            result["environment"] = detail["environment"]
            result["entry"]["environment"] = detail["environment"]
            if include_catalogue:
                catalogue = self._environment_catalogue(locator, detail["environment"])
                if catalogue is not None:
                    result["catalogue"] = catalogue
        return result

    def install(self, entry_id, operation_id, name=None, expected_revision=None, configuration=None):
        entry = self._resolve_remote(self._entry(entry_id))
        locator = entry["_locator"]
        if locator["type"] == "bundled":
            return install_bundle(self.store, locator["bundle_id"], operation_id=operation_id, expected_revision=expected_revision)
        prior = self.db.execute("SELECT request,result FROM operations WHERE operation_id=?", (operation_id,)).fetchone()
        if not name and locator["type"] in {"research_software", "repository"}:
            name = (json.loads(prior["request"]).get("name") if prior and prior["result"]
                    else self._view(entry).get("installed", {}).get("ref", {}).get("name"))
        name = name or entry["name"]
        if prior and prior["result"]:
            request = json.loads(prior["request"])
            if request.get("source") != "external:" + entry["entry_id"] or request.get("name") != name or request.get("expected_revision") != expected_revision:
                raise PackageConflict("operation_id belongs to another installation")
            return json.loads(prior["result"])
        if locator["type"] == "installed":
            return self.store.current(locator["kind"], locator["name"])
        if locator["type"] == "research_software":
            # Fail an edited/stale target before downloading or deploying a
            # native runtime. The shared installer checks again at publication.
            from .packages import validate_package
            prior = self.store.current("plugin", name)
            if expected_revision != (prior["revision"] if prior else None):
                raise PackageConflict("expected_revision does not match the installed package")
            if prior:
                self.store._check_working(prior)
                target = self.store._package("plugin", name, None)[1]
                if validate_package(target, kind="plugin", name=name)["digest"] != prior["digest"]:
                    raise PackageConflict("installed package has user changes; files were preserved")
            elif (self.store.working_root / "Plugins" / name).exists():
                raise PackageConflict("untracked package exists; files were preserved")
        with tempfile.TemporaryDirectory(prefix="external-", dir=self.store.root / ".staging") as temporary:
            destination = Path(temporary) / "package"
            if locator["type"] == "research_software":
                from .research_software import install, configuration_defaults
                installed = self.store._view(prior, None) if prior else None
                configuration = {**configuration_defaults(self.store, locator, installed), **(configuration or {})}
                install(self.store, locator, destination, name, configuration)
            elif locator["type"] == "registry":
                from .registry import materialize_mcp
                materialize_mcp(locator["server"], destination, name, configuration)
            else:
                materialize(self._package_root(locator), destination, name, locator.get("declaration"), configuration)
            return self.store.install(destination, kind=entry["kind"], name=name, operation_id=operation_id,
                                      expected_revision=expected_revision, source_identity="external:" + entry["entry_id"])


