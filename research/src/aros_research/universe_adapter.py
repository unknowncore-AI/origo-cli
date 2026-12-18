"""Bind scoped Universe versions to Dreaming's publication interface."""
from __future__ import annotations

import base64

from .knowledge.client import UniverseConflict, UniverseNotFound


class DreamingPublisher:
    def __init__(self, universe):
        self.universe = universe

    def read(self, ref):
        try:
            scope = ref.get("scope", self.universe.scope)
            if not ref.get("version_id"):
                page = self.universe.history(ref["object_id"], scope=scope, limit=1, origin=ref.get("origin"))
                if not page["items"]:
                    raise KeyError(ref["object_id"])
                ref = page["items"][0]["ref"]
            reference = {name: ref[name] for name in ("origin", "object_id", "version_id")}
            content = self.universe.read_bytes(reference, scope=scope).decode("utf-8")
            return {"ref": reference, "text": content}
        except UniverseNotFound as exc:
            raise KeyError(ref["object_id"]) from exc

    def publish_text(self, **request):
        from .ttcs._runs import Conflict
        try:
            return self.universe.publish_text(**request)
        except UniverseConflict as exc:
            raise Conflict(str(exc)) from exc

    def context_candidates(self, scope, task, *, limit=20):
        """Rank current publications with the existing literal task terms and FTS."""
        from .long_memory.retrieval import task_terms
        terms = dict.fromkeys(term for group in task_terms(task) for term in group)
        if not terms:
            return []
        query = " OR ".join('"' + term.replace('"', '""') + '"' for term in terms)
        # submit() gives Dreaming publications this stable namespace. The
        # context owner still checks the actual scoped topic registration.
        return self.universe.find(query, scope=scope, kind="memory_summary", exact_scope=True,
                                  object_id_prefix="dreaming-", limit=limit)["items"]

    def read_context(self, ref, *, scope, max_bytes=65536, size_bytes=None):
        """Read one complete bounded body, or return only its precise version."""
        try:
            if not ref.get("version_id"):
                page = self.universe.history(ref["object_id"], scope=scope, limit=1, origin=ref.get("origin"))
                if not page["items"]:
                    raise KeyError(ref["object_id"])
                record = page["items"][0]
                ref, size_bytes = record["ref"], record.get("size_bytes")
            reference = {name: ref[name] for name in ("origin", "object_id", "version_id")}
            if size_bytes is not None and size_bytes > max_bytes:
                return {"ref": reference}
            page = self.universe.read(reference, scope=scope, limit=max_bytes)
            if page["next_offset"] is not None:
                return {"ref": reference}
            return {"ref": reference, "text": base64.b64decode(page["data_base64"]).decode("utf-8")}
        except UniverseNotFound as exc:
            raise KeyError(ref["object_id"]) from exc
