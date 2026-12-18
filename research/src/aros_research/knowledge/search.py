"""Configured network discovery, distinct from local Universe full-text query."""
from __future__ import annotations

from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager, nullcontext
from dataclasses import dataclass, field
from datetime import datetime, timezone
from http.client import HTTPException
import json
import math
import os
from pathlib import Path
import time
from urllib.error import HTTPError, URLError
from urllib.parse import urlencode, urlsplit
from urllib.request import Request
from xml.etree import ElementTree

from ..database import connect, local_path, migrate, transaction
from ..client import NetworkError
from ..storage.locks import OperationBusy
from ..storage.sql import json_text
from ._storage import atomic_json, encoded, identity, normalize_scope as _scope, operation_lock, scope_filter
from .client import UniverseConflict
from .download import normalize_url
from ..network import open_request
from . import search_providers
from . import wikimedia


ENDPOINTS = {"tavily": "https://api.tavily.com/search", "exa": "https://api.exa.ai/search",
             "serper": "https://google.serper.dev/search", "arxiv": "https://export.arxiv.org/api/query",
             "deepseek": "https://api.deepseek.com/v1/tools/search",
             **{kind: value[0] for kind, value in search_providers.CATALOGS.items()}}
KEY_ENV = {"tavily": "TAVILY_API_KEY", "exa": "EXA_API_KEY", "serper": "SERPER_API_KEY", "deepseek": "DEEPSEEK_API_KEY"}


@dataclass(frozen=True)
class SearchProvider:
    """Host-owned configuration. Never accept this object from a tool call."""
    kind: str
    name: str = ""
    endpoint: str = ""
    api_key: str = field(default="", repr=False)
    api_key_env: str = field(default="", repr=False)
    api_key_file: str = field(default="", repr=False)
    timeout: float = 20
    max_response_bytes: int = 2 * 1024 * 1024
    min_interval: float | None = None
    default: bool = True
    language: str = ""

    def __post_init__(self):
        if self.kind not in ENDPOINTS:
            raise ValueError("Unknown search provider; choose " + ", ".join(ENDPOINTS))
        endpoint = self.endpoint
        if self.kind in wikimedia.PROVIDERS:
            language = wikimedia.source_language(self.language, endpoint if self.kind == "wikipedia" else "")
            object.__setattr__(self, "language", language)
            if self.kind == "wikipedia" and not endpoint:
                endpoint = f"https://{language}.wikipedia.org/w/api.php"
        object.__setattr__(self, "name", self.name or self.kind)
        object.__setattr__(self, "endpoint", normalize_url(endpoint or ENDPOINTS[self.kind]))
        if urlsplit(self.endpoint).query or urlsplit(self.endpoint).fragment:
            raise ValueError("Provider endpoint must not contain query parameters or credentials")
        if self.timeout <= 0 or self.max_response_bytes <= 0 or (self.min_interval is not None and self.min_interval < 0):
            raise ValueError("Invalid provider timeout, response limit or interval")
        if sum(bool(item) for item in (self.api_key, self.api_key_env, self.api_key_file)) > 1:
            raise ValueError("Configure one credential source per search provider")

    def public_config(self):
        return {"kind": self.kind, "name": self.name, "endpoint": self.endpoint,
                "timeout": self.timeout, "max_response_bytes": self.max_response_bytes,
                "min_interval": self.min_interval if self.min_interval is not None else 3.0 if self.kind == "arxiv" else 0.0,
                **({"language": self.language} if self.kind in wikimedia.PROVIDERS else {})}

    def description(self):
        subject = search_providers.CATALOGS.get(self.kind, ("", "Research preprints" if self.kind == "arxiv" else "General web"))[1]
        return {**self.public_config(), "default": self.default, "subject": subject}

    def credential(self):
        if self.kind == "arxiv":
            return ""
        if self.api_key_file:
            return Path(self.api_key_file).read_text(encoding="utf-8").strip()
        variable = self.api_key_env or KEY_ENV.get(self.kind) or search_providers.OPTIONAL_KEYS.get(self.kind, "")
        return self.api_key or os.environ.get(variable, "").strip()


def _text(value, secret, limit=1500):
    value = value if isinstance(value, str) else ""
    return (value.replace(secret, "[redacted]") if secret else value)[:limit]


def _url(value, secret):
    if not isinstance(value, str) or (secret and secret in value):
        return ""
    try:
        return normalize_url(value)
    except ValueError:
        return ""


def _results(data, provider, secret, limit):
    kind = provider.kind
    incomplete = False
    if kind == "arxiv":
        root = ElementTree.fromstring(data)
        ns = {"a": "http://www.w3.org/2005/Atom"}
        if root.tag != "{http://www.w3.org/2005/Atom}feed":
            raise ValueError("Expected Atom feed")
        rows = []
        for entry in root.findall("a:entry", ns):
            url = entry.findtext("a:id", "", ns)
            if "/api/errors" in url:
                raise ValueError("arXiv error entry")
            links = entry.findall("a:link", ns)
            rows.append({"url": url, "title": entry.findtext("a:title", "", ns),
                         "snippet": entry.findtext("a:summary", "", ns),
                         "authors": ", ".join(author.findtext("a:name", "", ns) for author in entry.findall("a:author", ns)),
                         "published_at": entry.findtext("a:published", "", ns),
                         "pdf_url": next((link.get("href", "") for link in links if link.get("type") == "application/pdf" or link.get("title") == "pdf"), "")})
    elif kind in search_providers.CATALOGS:
        payload = json.loads(data)
        rows = search_providers.rows(kind, payload, language=provider.language or "en")
        incomplete = kind == "github" and payload.get("incomplete_results") is True
    else:
        payload = json.loads(data)
        field = "organic" if kind == "serper" else "results"
        if not isinstance(payload, dict) or payload.get("error") or payload.get("success") is False or not isinstance(payload.get(field), list):
            raise ValueError("Invalid search response")
        rows = payload[field]
    results, dropped = [], 0
    for rank, row in enumerate(rows[:limit], 1):
        if not isinstance(row, dict):
            dropped += 1
            continue
        url = _url(row.get("link") if kind == "serper" else row.get("url"), secret)
        title = _text(row.get("title"), secret, 500).strip()
        if not url or not title:
            dropped += 1
            continue
        snippet = row.get({"tavily": "content", "exa": "text"}.get(kind, "snippet"), "")
        if kind == "deepseek":
            snippet = row.get("summary") or snippet
            row = {**row, "published_at": row.get("date"), "source_metadata": {
                "provider": "deepseek",
                **{name: row[name] for name in ("rerank_score", "authority")
                   if type(row.get(name)) in (int, float) and math.isfinite(row[name])},
            }}
        results.append({"title": title, "url": url, "pdf_url": _url(row.get("pdf_url"), secret),
                        "snippet": _text(search_providers.plain_snippet(snippet), secret), "authors": _text(row.get("author", row.get("authors")), secret, 500),
                        "published_at": _text(row.get("publishedDate", row.get("published_at")), secret, 100),
                        "source": provider.name, "sources": [provider.name], "object_type": row.get("object_type", "paper" if kind == "arxiv" else "web"),
                        "rank": rank, "content_status": "discovered_not_fetched",
                        **({"source_metadata": row["source_metadata"]} if kind in wikimedia.PROVIDERS or kind == "deepseek" else {})})
    return results, dropped, incomplete


def _request(provider, query, limit, secret):
    headers = {"Accept": "application/atom+xml" if provider.kind == "arxiv" else "application/json",
               "Accept-Encoding": "identity", "User-Agent": "AROS-Knowledge/1"}
    if provider.kind in search_providers.CATALOGS:
        return search_providers.request(provider, query, limit, secret, headers)
    if provider.kind == "arxiv":
        params = {"search_query": f"all:{query}", "start": 0, "max_results": limit,
                  "sortBy": "relevance", "sortOrder": "descending"}
        return Request(provider.endpoint + "?" + urlencode(params), headers=headers)
    if provider.kind == "tavily":
        payload = {"api_key": secret, "query": query, "search_depth": "basic",
                   "max_results": limit, "include_raw_content": False}
    elif provider.kind == "exa":
        headers["Authorization"] = "Bearer " + secret
        payload = {"query": query, "numResults": limit, "type": "auto", "contents": {"text": {"maxCharacters": 1500}}}
    elif provider.kind == "deepseek":
        headers["Authorization"] = "Bearer " + secret
        payload = {"query": query, "count": limit, "need_content": False}
    else:
        headers["X-API-KEY"] = secret
        payload = {"q": query, "num": limit}
    headers["Content-Type"] = "application/json"
    return Request(provider.endpoint, data=json.dumps(payload).encode(), headers=headers, method="POST")


def search_provider(provider, query, limit, *, gateway=None):
    """One provider attempt. No silent fallback, model call, or credential logs."""
    result = {"provider": provider.name, "kind": provider.kind, "results": [],
              "observed_at": datetime.now(timezone.utc).isoformat(), "status": "failed"}
    if provider.kind == "deepseek" and len(query) > 128:
        return {**result, "error": {"code": "query_too_long"}}
    try:
        secret = provider.credential()
    except (OSError, UnicodeError):
        return {**result, "status": "not_configured", "error": {"code": "credential_unavailable"}}
    if provider.kind in KEY_ENV and not secret:
        return {**result, "status": "not_configured", "error": {"code": "missing_api_key"}}
    try:
        request = _request(provider, query, limit, secret)
        with open_request(request, timeout=provider.timeout, gateway=gateway) as response:
            if response.status != 200:
                return {**result, "error": {"code": "http_status", "http_status": response.status}}
            body, size = [], 0
            deadline = time.monotonic() + provider.timeout
            while True:
                if time.monotonic() > deadline:
                    raise TimeoutError()
                block = response.read1(min(65536, provider.max_response_bytes - size + 1))
                if not block:
                    break
                size += len(block)
                if size > provider.max_response_bytes:
                    return {**result, "error": {"code": "response_limit"}}
                body.append(block)
        results, dropped, incomplete = _results(b"".join(body), provider, secret, limit)
        return {**result, "status": "partial" if dropped or incomplete else "completed", "results": results,
                "dropped_results": dropped, "http_status": 200,
                **({"incomplete_results": True} if incomplete else {})}
    except HTTPError as error:
        with error:
            retry = error.headers.get("Retry-After", "")
            rate_limited = error.code == 429 or (error.code == 403 and provider.kind == "github" and
                (error.headers.get("X-RateLimit-Remaining") == "0" or retry.isdigit()))
            code = "rate_limited" if rate_limited else "auth_failed" if error.code in {401, 403} else "redirect_blocked" if 300 <= error.code < 400 else "http_error"
            if rate_limited and not retry.isdigit():
                reset = error.headers.get("X-RateLimit-Reset", "")
                if reset.isdigit():
                    retry = str(max(0, int(reset) - int(time.time())))
            return {**result, "error": {"code": code, "http_status": error.code,
                    "retry_after_seconds": min(int(retry), 86400) if retry.isdigit() else None}}
    except NetworkError as error:
        return {**result, "error": {"code": error.code}}
    except (TimeoutError, URLError, OSError, HTTPException):
        return {**result, "error": {"code": "transport_error"}}
    except wikimedia.APIError as error:
        return {**result, "error": {"code": "rate_limited" if error.code in {"maxlag", "ratelimited"} else "provider_error",
                                    "provider_code": error.code}}
    except (ValueError, ElementTree.ParseError):
        return {**result, "error": {"code": "invalid_response"}}


class SearchService:
    def __init__(self, state_path, providers, *, exact_scope=False, gateway=None):
        self.exact_scope = exact_scope
        self.gateway = gateway
        self.state_path = state_path
        path = local_path(state_path).absolute()
        self.root = path.with_name(path.name + ".search")
        self.providers = {provider.name: provider for provider in providers}
        if len(self.providers) != len(providers):
            raise ValueError("Search provider names must be unique")
        self.root.mkdir(parents=True, exist_ok=True)
        db = connect(state_path)
        try:
            migrate(db, "knowledge_0001")
            self.dialect = db.dialect
        finally:
            db.close()

    @contextmanager
    def _db(self, *, write=False, owner=None):
        with transaction(self.state_path, write=write, owner=owner) as db:
            yield db

    @staticmethod
    def _queries(query, queries):
        if isinstance(query, str) and not query.strip():
            query = None
        if isinstance(queries, list) and not queries:
            queries = None
        if (query is None) == (queries is None):
            raise ValueError("Search accepts either query or queries")
        values = [query] if queries is None else queries
        if (not isinstance(values, list) or not values or any(
                not isinstance(value, str) or not value.strip() or len(value) > 4096 for value in values)):
            raise ValueError("Search requires nonempty queries of at most 4096 characters each")
        return ({"query": query} if queries is None else
                {"queries": list(dict.fromkeys(value.strip() for value in values))})

    def _request(self, query=None, providers=None, limit=5, *, queries=None):
        inputs = self._queries(query, queries)
        if type(limit) is not int or not 1 <= limit <= 10:
            raise ValueError("Search limit must be 1..10 per query and provider")
        selected = [name for name, provider in self.providers.items() if provider.default] if providers is None else list(providers)
        if len(set(selected)) != len(selected) or any(name not in self.providers for name in selected):
            raise ValueError("Select unique configured provider names")
        return {**inputs, "limit": limit, "selection": providers,
                "providers": [self.providers[name].public_config() for name in selected]}

    @staticmethod
    def _matches_request(saved, query, providers, limit, *, queries=None):
        providers = None if providers is None else list(providers)
        # Older receipts did not distinguish default vs explicit names. Replay
        # retains their frozen default or compares their captured explicit names.
        selection = saved.get("selection", None if providers is None else
                              [config["name"] for config in saved["providers"]])
        inputs = SearchService._queries(query, queries)
        return ({name: saved[name] for name in ("query", "queries") if name in saved} == inputs
                and saved["limit"] == limit and selection == providers)

    @staticmethod
    def _save_request(db, key, scope, operation_id, request):
        row = db.execute("SELECT request_json FROM knowledge_searches WHERE key=:key", {"key": key}).fetchone()
        if row and row[0] != encoded(request):
            raise UniverseConflict("conflict", "Search identity already has a different request")
        db.execute("""INSERT INTO knowledge_searches(key,operation_id,scope_json,request_json)
            VALUES(:key,:operation_id,:scope,:request) ON CONFLICT(key) DO NOTHING""",
            dict(key=key, operation_id=operation_id, scope=encoded(scope), request=encoded(request)))

    def prepare(self, query=None, *, queries=None, scope, operation_id, providers=None, limit=5):
        scope = _scope(scope)
        if not operation_id:
            raise ValueError("operation_id is required")
        self._queries(query, queries)
        if type(limit) is not int or not 1 <= limit <= 10:
            raise ValueError("Search limit must be 1..10 per query and provider")
        providers = None if providers is None else list(providers)
        key = identity([scope, operation_id])
        with self._db(write=True, owner=("knowledge-search", key)) as db:
            row = db.execute("SELECT request_json FROM knowledge_searches WHERE key=:key", {"key": key}).fetchone()
            if row:
                saved = json.loads(row[0])
                # The caller owns query/selection; host defaults and endpoint
                # settings were frozen when the command was first accepted.
                if not self._matches_request(saved, query, providers, limit, queries=queries):
                    raise UniverseConflict("conflict", "Search identity already has a different request")
            else:
                request = self._request(query, providers, limit, queries=queries)
                self._save_request(db, key, scope, operation_id, request)
        return self.get(operation_id, scope=scope)

    def search(self, query=None, *, queries=None, scope, operation_id, providers=None, limit=5):
        self.prepare(query, queries=queries, scope=scope, operation_id=operation_id, providers=providers, limit=limit)
        return self.resume(operation_id, scope=scope, wait=True)

    @staticmethod
    def _attempts(request):
        if "queries" not in request:
            return [(config, request) for config in request["providers"]]
        return [(config, {"query": query, "query_index": index, "limit": request["limit"]})
                for index, query in enumerate(request["queries"]) for config in request["providers"]]

    @staticmethod
    def _attempt_name(config, request):
        # Legacy provider slots retain their original command identity. Batched
        # slots use the same attempt owner, keyed by the frozen query/provider pair.
        return (config["name"] if "query_index" not in request else
                encoded([request["query_index"], config["name"]]))

    @staticmethod
    def _result_key(item, *, batch):
        if batch:
            from .material_identity import url_identifiers
            for found in url_identifiers(item["url"]):
                if found["scheme"] == "doi":
                    return "doi", found["value"]
        return "url", item["url"]

    def get(self, operation_id, *, scope):
        scope = _scope(scope)
        with self._db() as db:
            row = db.execute("SELECT * FROM knowledge_searches WHERE key=:key", {"key": identity([scope, operation_id])}).fetchone()
            if row is None:
                raise KeyError(operation_id)
            if row["result_json"]:
                return json.loads(row["result_json"])
            attempts = {item["provider"]: json.loads(item["result_json"]) for item in db.execute(
                "SELECT * FROM knowledge_search_attempts WHERE task_key=:key", {"key": row["key"]})}
        request = json.loads(row["request_json"])
        reports = [attempts.get(self._attempt_name(config, attempt), {
            "provider": config["name"], "status": "pending", "results": [],
            **({"query": attempt["query"], "query_index": attempt["query_index"]} if "query_index" in attempt else {})})
            for config, attempt in self._attempts(request)]
        results = {}
        ranked = [(report, item) for report in reports for item in report["results"]]
        if "queries" in request:
            # Stable sorting interleaves each query/provider's rank, independent
            # of completion order. Equal ranks retain the frozen caller order.
            ranked.sort(key=lambda pair: pair[1]["rank"])
        for report, item in ranked:
            result_key = self._result_key(item, batch="queries" in request)
            previous = results.get(result_key)
            evidence = {"provider": item["source"], "rank": item["rank"], "observed_at": report["observed_at"],
                        **({"url": item["url"], "query": report["query"], "query_index": report["query_index"]}
                           if "query_index" in report else {})}
            if previous is not None:
                if "queries" not in request or item["source"] not in previous["sources"]:
                    previous["sources"].append(item["source"])
                previous["discovery"].append(evidence)
                for field in ("pdf_url", "authors", "published_at"):
                    if not previous[field]:
                        previous[field] = item[field]
            else:
                results[result_key] = {**item, "sources": list(item["sources"]), "discovery": [evidence]}
        status = "pending" if any(report["status"] == "pending" for report in reports) else "completed" if reports and all(report["status"] == "completed" for report in reports) else "partial" if any(report["status"] in {"completed", "partial"} for report in reports) else "failed" if reports else "not_configured"
        return {"operation_id": operation_id, "scope": scope, "status": status,
                **{name: request[name] for name in ("query", "queries") if name in request},
                "providers": reports, "results": list(results.values()), "retrieval": "network_discovery",
                "content_status": "discovered_not_fetched"}

    def pending(self):
        with self._db() as db:
            return [{"operation_id": row["operation_id"], "scope": json.loads(row["scope_json"])}
                    for row in db.execute("SELECT operation_id,scope_json FROM knowledge_searches WHERE result_json IS NULL ORDER BY rowid")]

    def list(self, *, scope, before=None, limit=50):
        scope = _scope(scope)
        if not 1 <= limit <= 200 or (before is not None and before < 1):
            raise ValueError("limit must be 1..200 and before a positive cursor")
        with self._db() as db:
            where, values = scope_filter(db.dialect, "scope_json", scope, exact_scope=self.exact_scope)
            if before is not None:
                where += " AND rowid<:before"
                values["before"] = before
            rows = db.execute(f"""SELECT rowid AS cursor,operation_id,scope_json,
                {json_text(db.dialect, 'request_json', 'query')} AS query,
                {json_text(db.dialect, 'request_json', 'queries')} AS queries,
                COALESCE({json_text(db.dialect, 'result_json', 'status')},'pending') AS status
                FROM knowledge_searches WHERE {where}
                ORDER BY rowid DESC LIMIT :limit""", {**values, "limit": limit + 1}).fetchall()
        items = [{"cursor": row["cursor"], "operation_id": row["operation_id"], "scope": json.loads(row["scope_json"]),
                  **({"queries": json.loads(row["queries"])} if row["queries"] is not None else {"query": row["query"]}),
                  "status": row["status"]} for row in rows[:limit]]
        return {"items": items, "next_before": items[-1]["cursor"] if len(rows) > limit else None}

    def resume(self, operation_id, *, scope, wait=False):
        scope = _scope(scope)
        key = identity([scope, operation_id])
        try:
            with operation_lock(self.state_path, self.root / f"task-{key}.lock", "search-task", key,
                                blocking=wait) as check_lock:
                with self._db() as db:
                    row = db.execute("SELECT * FROM knowledge_searches WHERE key=:key", {"key": key}).fetchone()
                    if row is None:
                        raise KeyError(operation_id)
                    if row["result_json"]:
                        return json.loads(row["result_json"])
                    completed = {item[0] for item in db.execute("SELECT provider FROM knowledge_search_attempts WHERE task_key=:key", {"key": key})}
                request = json.loads(row["request_json"])
                outstanding = [(config, attempt) for config, attempt in self._attempts(request)
                               if self._attempt_name(config, attempt) not in completed]
                with ThreadPoolExecutor(max_workers=max(1, min(8, len(outstanding))), thread_name_prefix="knowledge-search") as workers:
                    futures = [workers.submit(self._attempt, key, config, attempt, wait=wait) for config, attempt in outstanding]
                    for future in futures:
                        future.result()
                result = self.get(operation_id, scope=scope)
                if result["status"] != "pending":
                    check_lock()
                    with self._db(write=True, owner=("knowledge-search", key)) as db:
                        db.execute("UPDATE knowledge_searches SET result_json=:result WHERE key=:key", dict(result=encoded(result), key=key))
                return result
        except OperationBusy:
            if wait:
                raise
            return self.get(operation_id, scope=scope)

    def _attempt(self, key, config, request, *, wait=False):
        attempt_name = self._attempt_name(config, request)
        attempt_key = identity([key, attempt_name])
        try:
            with operation_lock(self.state_path, self.root / f"attempt-{attempt_key}.lock", "search-attempt", attempt_key,
                                blocking=wait) as check_lock:
                with self._db() as db:
                    if db.execute("SELECT 1 FROM knowledge_search_attempts WHERE task_key=:key AND provider=:provider",
                                  dict(key=key, provider=attempt_name)).fetchone():
                        return
                result = self._attempt_result(config, request, wait=wait)
                if result is None:
                    return
                if "query_index" in request:
                    result = {**result, "query": request["query"], "query_index": request["query_index"]}
                check_lock()
                with self._db(write=True, owner=("knowledge-search-attempt", attempt_key)) as db:
                    db.execute("""INSERT INTO knowledge_search_attempts(task_key,provider,result_json)
                        VALUES(:key,:provider,:result) ON CONFLICT(task_key,provider) DO NOTHING""",
                        dict(key=key, provider=attempt_name, result=encoded(result)))
        except OperationBusy:
            if wait:
                raise

    def _attempt_result(self, config, request, *, wait=False):
        provider = self.providers.get(config["name"])
        if provider is None or provider.public_config() != config:
            result = {"provider": config["name"], "kind": config["kind"], "status": "not_configured",
                      "results": [], "error": {"code": "provider_configuration_changed"}}
        else:
            provider_key = identity([config["kind"], config["endpoint"]])
            capacity = operation_lock(self.state_path, self.root / f"capacity-{provider_key}.lock",
                "search-provider-capacity", provider_key, blocking=wait) if provider.kind == "crossref" else nullcontext(lambda: None)
            with capacity as check_capacity:
                if not self._admit_provider(config, provider_key, wait=wait):
                    return None
                result = search_provider(provider, request["query"], request["limit"], gateway=self.gateway)
                check_capacity()
        return result

    def _admit_provider(self, config, provider_key, *, wait):
        interval = config["min_interval"]
        if not interval:
            return True
        gate = self.root / ("provider-" + provider_key)
        while True:
            with operation_lock(self.state_path, gate.with_suffix(".lock"), "search-provider-interval", provider_key,
                                blocking=wait) as check_lock:
                now = time.time()
                if self.dialect == "postgresql":
                    with self._db(write=True, owner=("knowledge-search-provider", provider_key)) as db:
                        row = db.execute("SELECT next_at FROM knowledge_search_throttles WHERE key=:key", {"key": provider_key}).fetchone()
                        delay = max(0, (row[0] if row else 0) - now)
                        if not delay:
                            check_lock()
                            db.execute("""INSERT INTO knowledge_search_throttles(key,next_at) VALUES(:key,:next_at)
                                ON CONFLICT(key) DO UPDATE SET next_at=excluded.next_at""",
                                dict(key=provider_key, next_at=now + interval))
                else:
                    saved = json.loads(gate.read_text()) if gate.exists() else 0
                    delay = max(0, saved - now)
                    if not delay:
                        atomic_json(gate, now + interval)
            if not delay:
                return True
            if not wait:
                return False
            time.sleep(delay)
