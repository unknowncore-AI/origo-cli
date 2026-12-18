"""One JSON command per Rust Universe invocation; no Python object-store writer."""
from __future__ import annotations

import base64
from dataclasses import asdict
import json
import mimetypes
import os
from pathlib import Path
import subprocess
import time
from typing import Any, Iterable, Mapping, TypedDict

from ..storage.config import StorageConfig


class ObjectRef(TypedDict):
    origin: str
    object_id: str
    version_id: str


class UniverseError(RuntimeError):
    def __init__(self, code: str, message: str):
        super().__init__(message)
        self.code = code


class UniverseConflict(UniverseError):
    pass


class UniverseNotFound(UniverseError):
    pass


_SCOPED_READS = frozenset({
    "read", "read_batch", "search_excerpts", "search_field", "find", "history",
    "related", "related_batch", "discover", "changes", "select",
})
_READS = _SCOPED_READS | {
    "publication_receipt", "library_read", "library_collection_read", "library_collection_list",
    "collection_members", "bundle_refs", "citation_styles", "citation_render",
}


class UniverseClient:
    """Publish into an owner scope; read using a user/project visibility scope.

    User-level readers see their workspace's shared and project objects. Project
    readers see shared objects and their own project, never another project.
    Records always retain the object's owner scope. The host authenticates the
    caller; this local client supplies scope, not credentials or authentication.
    """

    def __init__(
        self, data_dir: str | Path, *, executable: str | Path = "aros-universe",
        origin: str | None = None, scope: Mapping[str, str] | None = None,
        timeout: float = 120, publication_timeout: float | None = None,
        storage: StorageConfig | None = None, exact_scope: bool = False,
    ):
        self.data_dir = Path(data_dir).absolute()
        self.executable = os.fspath(executable)
        self.origin = origin
        self.scope = dict(scope) if scope is not None else None
        self.timeout = timeout
        self.publication_timeout = publication_timeout
        self.storage = storage
        self.exact_scope = exact_scope

    def request(self, request: Mapping[str, Any]) -> dict[str, Any]:
        if self.exact_scope and request.get("op") in _SCOPED_READS:
            request = {**request, "exact_scope": True}
        command = [self.executable, "--data-dir", str(self.data_dir)]
        if self.origin is not None:
            command.extend(["--origin", self.origin])
        payload = json.dumps(request, ensure_ascii=False)
        environment = None
        if self.storage is not None:
            configuration = {key: value for key, value in asdict(self.storage).items() if value is not None}
            environment = {**os.environ, "AROS_RESEARCH_STORAGE_JSON": json.dumps(configuration)}
        file_publication = (request.get("op") == "publish" and request.get("text") is None
                            and isinstance(request.get("source_path"), str) and bool(request["source_path"]))
        timeout = self.publication_timeout if file_publication else self.timeout
        for attempt in range(4):
            try:
                result = subprocess.run(command, input=payload, capture_output=True,
                                        text=True, encoding="utf-8", timeout=timeout, env=environment)
            except subprocess.TimeoutExpired as error:
                if request.get("op") not in _READS:
                    raise
                raise UniverseError("timeout", "Universe read timed out.") from error
            try:
                response = json.loads(result.stdout)
            except (ValueError, TypeError) as error:
                raise UniverseError("transport_error", "Universe did not return a JSON response") from error
            detail = response.get("error", {})
            if (not response.get("ok") and detail.get("code") == "database_error"
                    and detail.get("message") in {"database is locked", "database table is locked"} and attempt < 3):
                time.sleep(0.025 * 2 ** attempt)
                continue
            break
        if not response.get("ok"):
            detail = response.get("error", {})
            code = detail.get("code", "transport_error")
            error_type = {"conflict": UniverseConflict, "not_found": UniverseNotFound}.get(code, UniverseError)
            raise error_type(code, detail.get("message", "Universe request failed"))
        if result.returncode:
            raise UniverseError("transport_error", "Universe exited unsuccessfully after a success response")
        return response["result"]

    def _scope(self, scope: Mapping[str, str] | None) -> dict[str, str]:
        chosen = scope if scope is not None else self.scope
        if chosen is None:
            raise ValueError("provide scope explicitly or bind it on UniverseClient")
        return dict(chosen)

    def discover(self, query, *, scope=None, kind=None, category=None, cursor=None, limit=20,
                 include_history=False, library_filter=None, terms=None):
        return self.request({"op": "discover", "scope": self._scope(scope), "query": query,
            "kind": kind, "category": category, "cursor": cursor, "limit": limit,
            "include_history": include_history,
            **({"terms": list(terms)} if terms is not None else {}),
            **({"library_filter": dict(library_filter)} if library_filter is not None else {})})

    def changes(self, *, scope=None, after=0, limit=50, searchable_only=False, include_count=True, include_structured=False):
        return self.request({"op": "changes", "scope": self._scope(scope), "after": after, "limit": limit,
                             "searchable_only": searchable_only, "include_count": include_count,
                             **({"include_structured": True} if include_structured else {})})

    def search_field(self, ref, *, scope=None, ordinal=0, offset=0, limit=65536):
        return self.request({"op": "search_field", "scope": self._scope(scope), "ref": dict(ref),
                             "ordinal": ordinal, "offset": offset, "limit": limit})

    def search_excerpts(self, locations, *, scope=None, limit=1000):
        """Read retained scientific fields at the search selection's exact locations."""
        return self.request({"op": "search_excerpts", "scope": self._scope(scope),
                             "locations": list(locations), "limit": limit})

    def select(self, refs, *, scope=None, through=None, include_history=False, kind=None, category=None,
               library_filter=None):
        return self.request({"op": "select", "scope": self._scope(scope), "refs": list(refs),
            "through": through, "include_history": include_history, "kind": kind, "category": category,
            **({"library_filter": dict(library_filter)} if library_filter is not None else {})})

    def publish(
        self, *, command_id: str, scope: Mapping[str, str] | None = None,
        kind: str, title: str, text: str | None = None, source_path: str | Path | None = None,
        object_id: str | None = None, expected_version: str | None = None,
        metadata: Mapping[str, Any] | None = None, sources: Iterable[Mapping[str, Any]] = (),
        relations: Iterable[Mapping[str, Any]] = (), media_type: str | None = None,
    ) -> dict[str, Any]:
        if (text is None) == (source_path is None):
            raise ValueError("provide exactly one of text or source_path")
        path = str(Path(source_path).absolute()) if source_path is not None else None
        if media_type is None:
            media_type = (mimetypes.guess_type(path)[0] or "application/octet-stream") if path else "text/plain; charset=utf-8"
        return self.request({
            "op": "publish", "command_id": command_id, "scope": self._scope(scope),
            "kind": kind, "title": title, "text": text, "source_path": path,
            "media_type": media_type, "object_id": object_id, "expected_version": expected_version,
            "metadata": dict(metadata or {}), "sources": list(sources), "relations": list(relations),
        })

    def publish_text(
        self, scope: Mapping[str, str], kind: str, title: str, text: str,
        sources: Iterable[Mapping[str, Any]] = (), object_id: str | None = None,
        base_version: str | None = None, *, operation_id: str,
    ) -> ObjectRef:
        return self.publish(
            command_id=operation_id, scope=scope, kind=kind, title=title, text=text,
            sources=sources, object_id=object_id, expected_version=base_version,
        )["ref"]

    def read(
        self, ref: ObjectRef, *, scope: Mapping[str, str] | None = None,
        offset: int = 0, limit: int = 65536, include_object: bool = True,
    ) -> dict[str, Any]:
        return self.request({"op": "read", "ref": ref, "scope": self._scope(scope), "offset": offset, "limit": limit,
                             **({"include_object": False} if not include_object else {})})

    def read_ranges(
        self, ranges: Iterable[Mapping[str, Any]], *, scope: Mapping[str, str] | None = None,
        include_object: bool = True,
    ) -> dict[str, Any]:
        """Read up to 100 independent byte ranges (at most 64 KiB each), in order."""
        return self.request({"op": "read_batch", "ranges": list(ranges), "scope": self._scope(scope),
                             **({"include_object": False} if not include_object else {})})

    def publication_receipt(self, command_id: str, *, scope: Mapping[str, str] | None = None) -> dict[str, Any] | None:
        return self.request({"op": "publication_receipt", "command_id": command_id, "scope": self._scope(scope)})

    def read_bytes(self, ref: ObjectRef, *, scope: Mapping[str, str] | None = None,
                   first_page: Mapping[str, Any] | None = None) -> bytes:
        page = first_page if first_page is not None else self.read(ref, scope=scope, include_object=False)
        chunks = [base64.b64decode(page["data_base64"], validate=True)]
        while page["next_offset"] is not None:
            page = self.read(ref, scope=scope, offset=page["next_offset"], include_object=False)
            chunks.append(base64.b64decode(page["data_base64"], validate=True))
        return b"".join(chunks)

    def read_bytes_many(self, refs: Iterable[ObjectRef], *, scope: Mapping[str, str] | None = None) -> list[bytes]:
        """One process per bounded source page; keep per-source continuation."""
        references = list(refs)
        content = []
        for start in range(0, len(references), 100):
            page = self.request({"op": "read_batch", "refs": references[start:start + 100],
                                 "scope": self._scope(scope), "limit": 65536, "include_object": False})
            content.extend(self.read_bytes(item["ref"], scope=scope, first_page=item) for item in page["items"])
        return content

    def find(
        self, query: str = "", *, scope: Mapping[str, str] | None = None,
        kind: str | None = None, cursor: str | None = None, limit: int = 20, category: str | None = None,
        current_sources_only: bool = False, exact_scope: bool = False, library_filter=None,
        object_id_prefix: str | None = None,
    ) -> dict[str, Any]:
        request = {"op": "find", "scope": self._scope(scope), "query": query, "kind": kind, "cursor": cursor, "limit": limit}
        if category is not None:
            request["category"] = category
        if current_sources_only:
            request["current_sources_only"] = True
        if exact_scope:
            request["exact_scope"] = True
        if library_filter is not None:
            request["library_filter"] = dict(library_filter)
        if object_id_prefix is not None:
            request["object_id_prefix"] = object_id_prefix
        return self.request(request)

    def library_read(self, ref, *, scope=None):
        return self.request({"op": "library_read", "scope": self._scope(scope), "ref": ref})

    def library_update(self, ref, *, scope=None, command_id, **changes):
        return self.request({"op": "library_update", "scope": self._scope(scope),
                             "ref": ref, "command_id": command_id, **changes})

    def library_collection_read(self, ref, *, scope=None):
        return self.request({"op": "library_collection_read", "scope": self._scope(scope),
                             "ref": ref, "exact_scope": self.exact_scope})

    def library_collection_list(self, *, scope=None, parent_ref=None, member_ref=None,
                                cursor=None, limit=50, library_filter=None):
        return self.request({"op": "library_collection_list", "scope": self._scope(scope),
            "parent_ref": parent_ref, "member_ref": member_ref, "cursor": cursor, "limit": limit,
            "library_filter": library_filter, "exact_scope": self.exact_scope})

    def library_collection_save(self, *, scope=None, command_id, title, description,
                                parent_ref, base_ref=None):
        return self.request({"op": "library_collection_save", "scope": self._scope(scope),
            "command_id": command_id, "title": title, "description": description,
            "parent_ref": parent_ref, "base_ref": base_ref})

    def library_member_update(self, *, scope=None, command_id, collection_ref,
                              member_ref, present, expected_revision=None):
        return self.request({"op": "library_member_update", "scope": self._scope(scope),
            "command_id": command_id, "collection_ref": collection_ref, "member_ref": member_ref,
            "present": present, "expected_revision": expected_revision, "exact_scope": self.exact_scope})

    def history(
        self, object_id: str, *, scope: Mapping[str, str] | None = None,
        cursor: str | None = None, limit: int = 20, origin: str | None = None,
    ) -> dict[str, Any]:
        return self.request({"op": "history", "scope": self._scope(scope), "object_id": object_id,
                             "origin": origin, "cursor": cursor, "limit": limit})

    def related(
        self, ref: ObjectRef, *, scope: Mapping[str, str] | None = None,
        predicate: str | None = None, cursor: str | None = None, limit: int = 20,
        direction: str = "out", through: int | None = None, target_history: bool = False,
        reference_scope: Mapping[str, str] | None = None,
    ) -> dict[str, Any]:
        request = {"op": "related", "ref": ref, "scope": self._scope(scope), "predicate": predicate, "cursor": cursor, "limit": limit}
        if direction != "out":
            request["direction"] = direction
        if through is not None:
            request["through"] = through
        if target_history:
            request["target_history"] = True
        if reference_scope is not None:
            request["reference_scope"] = self._scope(reference_scope)
        return self.request(request)

    def related_many(
        self, refs: Iterable[ObjectRef], *, scope: Mapping[str, str] | None = None,
        predicate: str | None = None, limit: int = 20, direction: str = "out",
        through: int | None = None, target_history: bool = False,
    ) -> dict[str, Any]:
        """Open ordinary relation pages at one cut in a single Native request."""
        return self.request({"op": "related_batch", "refs": list(refs), "scope": self._scope(scope),
                             "predicate": predicate, "limit": limit, "direction": direction,
                             "through": through, "target_history": target_history})
