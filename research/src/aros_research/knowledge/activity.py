"""Actual material attention, separate from search exposure or truth judgments.

Call ``record_read`` only after an authorized, user/agent-initiated content read.
Its page comes from the owning reader, never an HTTP client's supplied object.
Metadata probes, search snippets, list results and polling do not call it.
One operation is a reading episode: retries reuse it, and pages retain distinct
byte ranges without increasing the material's episode count.
"""
from __future__ import annotations

import base64
import json
import time

from ._storage import encoded, identity, normalize_scope, scope_filter, visible_scope
from .client import UniverseConflict, UniverseNotFound


def _ref(value):
    if (not isinstance(value, dict) or set(value) != {"origin", "object_id", "version_id"}
            or not all(isinstance(item, str) and item for item in value.values())):
        raise ValueError("Activity requires an exact Universe object version")
    return dict(value)


def _identifier(value, name, *, optional=False):
    if value is None and optional:
        return None
    if not isinstance(value, str) or not value.strip():
        raise ValueError(name + " must be a nonempty string")
    return value


def _tenant(scope):
    return identity([scope["user_id"], scope["workspace_id"]])


def material_ref(item):
    """Catalog hint from an immutable typed source record, without extra I/O.

    The recorder additionally checks the proposed original with Universe. An
    arbitrary source mention on another kind never attributes its attention.
    """
    kind = item.get("kind")
    sources = [source.get("ref") for source in item.get("sources", []) if isinstance(source, dict)]
    if kind in {"representation_part", "material_overview"}:
        proposed = item.get("metadata", {}).get("material_ref")
        if proposed in sources:
            return _ref(proposed)
    elif kind == "representation" and len(sources) == 1:
        return _ref(sources[0])
    return _ref(item["ref"])


def _empty(ref):
    return {"material_ref": ref, "read_count": 0, "read_page_count": 0,
            "cite_count": 0, "use_count": 0, "reader_count": 0,
            "session_count": 0, "last_used": None}


class KnowledgeActivity:
    def __init__(self, knowledge):
        self.knowledge, self.db = knowledge, knowledge.db
        self.exact_scope = knowledge.exact_scope

    def record_read(self, page, *, scope, operation_id, session_id=None, run_id=None, reader_id=None):
        """Persist the exact bytes returned by an already authorized reader.

        A Session's retained source grant can legitimately read an old project
        after a move. The page's source scope and the current activity scope
        stay separate; this method does not create or broaden that grant.
        """
        if not isinstance(page, dict) or page.get("error") or page.get("is_error"):
            raise ValueError("Activity requires a successful content page")
        source = page["object"]
        ref = _ref(page["ref"])
        if ref != _ref(source["ref"]):
            raise ValueError("Read page and object versions differ")
        if page.get("data_base64") is not None:
            data = base64.b64decode(page["data_base64"], validate=True)
        elif isinstance(page.get("text"), str):
            data = page["text"].encode("utf-8")
        else:
            raise ValueError("Activity requires returned content bytes")
        offset, total = page["offset"], page["total_bytes"]
        if (type(offset) is not int or type(total) is not int or offset < 0
                or offset + len(data) > total):
            raise ValueError("Read range is outside its source")
        pointer = page.get("pointer")
        if pointer is not None and (not isinstance(pointer, str) or (pointer and not pointer.startswith("/"))):
            raise ValueError("Read pointer must be a JSON Pointer")
        if not data:
            return None
        extent = {"offset": offset, "end_offset": offset + len(data),
                  "byte_length": len(data), "total_bytes": total, "pointer": pointer}
        return self._record(source, scope=scope, operation_id=operation_id, action="read", extent=extent,
                            session_id=session_id, run_id=run_id, reader_id=reader_id)

    def record(self, ref, *, scope, operation_id, action, session_id=None, run_id=None, reader_id=None):
        """Record a real caller's explicit cite/use; never infer it from reading."""
        if action not in {"cite", "use"}:
            raise ValueError("Explicit material activity must be cite or use")
        scope = normalize_scope(scope)
        source = self.knowledge.universe.read(_ref(ref), scope=scope, limit=1)["object"]
        return self._record(source, scope=scope, operation_id=operation_id, action=action, extent=None,
                            session_id=session_id, run_id=run_id, reader_id=reader_id)

    def _record(self, source, *, scope, operation_id, action, extent, session_id, run_id, reader_id):
        from .session_sources import source_scope as retained_scope

        scope, source_scope = normalize_scope(scope), normalize_scope(source["scope"])
        if _tenant(scope) != _tenant(source_scope):
            raise UniverseNotFound("not_found", "Material activity is outside the reader's workspace")
        if (self.exact_scope and scope != source_scope and
                (action != "read" or not session_id or
                 retained_scope(self.knowledge, scope, session_id, source["ref"]) != source_scope)):
            raise UniverseNotFound("not_found", "Material activity is outside the reader's workspace")
        operation_id = _identifier(operation_id, "operation_id")
        session_id = _identifier(session_id, "session_id", optional=True)
        run_id = _identifier(run_id, "run_id", optional=True)
        reader_id = _identifier(reader_id, "reader_id", optional=True)
        source_ref = _ref(source["ref"])
        reader = ({"kind": "actor", "id": reader_id} if reader_id else
                  {"kind": "session", "id": session_id} if session_id else
                  {"kind": "run", "id": run_id} if run_id else
                  {"kind": "user", "id": scope["user_id"]})
        episode_key = identity([scope, operation_id])
        key = identity([episode_key, action, source_ref, extent])
        event = {"operation_id": operation_id, "action": action, "scope": scope,
                 "source_ref": source_ref, "source_scope": source_scope, "source_kind": source["kind"],
                 "session_id": session_id, "run_id": run_id, "reader": reader, "range": extent}
        if action == "read":
            row = self.db.execute("SELECT rowid,* FROM knowledge_activity WHERE key=:key", {"key": key}).fetchone()
            if row is not None:
                return self._replay(row, event)
        original_ref = material_ref(source)
        original = source
        original_read_scope = source_scope
        if original_ref != source_ref:
            if self.exact_scope and action == "read" and session_id:
                original_read_scope = retained_scope(self.knowledge, scope, session_id, original_ref) or source_scope
            try:
                original = self.knowledge.universe.read(original_ref, scope=original_read_scope, limit=1)["object"]
            except UniverseNotFound:
                if action != "read":
                    raise
                original_ref, original, original_read_scope = source_ref, source, source_scope
            if original["kind"] != "material" and not original.get("category"):
                original_ref, original, original_read_scope = source_ref, source, source_scope
        original_scope = normalize_scope(original["scope"])
        if not visible_scope(original_scope, original_read_scope, exact_scope=self.exact_scope):
            raise UniverseNotFound("not_found", "Material source is outside the reader's scope")
        event.update(material_ref=original_ref, material_scope=original_scope)
        values = {"key": key, "tenant": _tenant(scope), "scope": encoded(scope),
                  "source_scope": encoded(source_scope), "material_scope": encoded(original_scope),
                  "material": identity(original_ref), "source": identity(source_ref),
                  "episode": episode_key, "action": action, "reader": identity([_tenant(scope), reader]),
                  "session": session_id, "event": encoded(event),
                  "recorded": time.time_ns() // 1_000_000}
        with self.db.transaction(write=True, owner=("knowledge-activity", key)):
            row = self.db.execute("SELECT rowid,* FROM knowledge_activity WHERE key=:key", {"key": key}).fetchone()
            if row is None:
                self.db.execute("""INSERT INTO knowledge_activity
                    (key,tenant_key,scope_json,source_scope_json,material_scope_json,material_key,source_key,
                     episode_key,action,reader_key,session_id,event_json,recorded_at)
                    VALUES(:key,:tenant,:scope,:source_scope,:material_scope,:material,:source,
                           :episode,:action,:reader,:session,:event,:recorded)""", values)
                row = self.db.execute("SELECT rowid,* FROM knowledge_activity WHERE key=:key", {"key": key}).fetchone()
            else:
                return self._replay(row, event)
            return self._event(row)

    def _replay(self, row, event):
        saved, proposed = json.loads(row["event_json"]), dict(event)
        if event["action"] == "read":
            # Later source access does not change an already recorded reading.
            for value in (saved, proposed):
                value.pop("material_ref", None)
                value.pop("material_scope", None)
        if saved != proposed:
            raise UniverseConflict("conflict", "Material activity operation has different reader or source details")
        return self._event(row)

    @staticmethod
    def _event(row):
        return {**json.loads(row["event_json"]), "sequence": row["rowid"], "recorded_at": row["recorded_at"]}

    def _visibility(self, scope):
        scope = normalize_scope(scope)
        parts, values = ["tenant_key=:tenant"], {"tenant": _tenant(scope)}
        for column in ("scope_json", "source_scope_json", "material_scope_json"):
            expression, parameters = scope_filter(self.db.dialect, column, scope, exact_scope=self.exact_scope)
            parts.append("(" + expression + ")")
            values.update(parameters)
        return " AND ".join(parts), values

    def summaries(self, refs, *, scope):
        """Batch exact original material versions; zeros are explicit, never truth scores.

        The catalog supplies ``material_ref(item)`` for parsed/overview records.
        At most 100 originals are aggregated in one bounded SQL result. Counts
        represent reading episodes; individual ranges remain in ``list``.
        """
        refs = list(refs)
        if len(refs) > 100:
            raise ValueError("Activity summaries require at most 100 material versions")
        result = {encoded(_ref(ref)): _empty(_ref(ref)) for ref in refs}
        if not result:
            return result
        keys = {identity(ref): encoded(ref) for ref in refs}
        where, parameters = self._visibility(scope)
        selected = []
        for index, key in enumerate(keys):
            parameter = "material_" + str(index)
            parameters[parameter] = key
            selected.append(":" + parameter)
        rows = self.db.execute(f"""SELECT material_key,
            COUNT(DISTINCT CASE WHEN action='read' THEN episode_key END) AS read_count,
            SUM(CASE WHEN action='read' THEN 1 ELSE 0 END) AS read_page_count,
            COUNT(DISTINCT CASE WHEN action='cite' THEN episode_key END) AS cite_count,
            COUNT(DISTINCT CASE WHEN action='use' THEN episode_key END) AS use_count,
            COUNT(DISTINCT CASE WHEN action='read' THEN reader_key END) AS reader_count,
            COUNT(DISTINCT CASE WHEN action='read' THEN session_id END) AS session_count,
            MAX(recorded_at) AS last_used
            FROM knowledge_activity WHERE {where} AND material_key IN ({','.join(selected)})
            GROUP BY material_key""", parameters)
        for row in rows:
            summary = result[keys[row["material_key"]]]
            summary.update({name: row[name] for name in summary if name != "material_ref"})
        return result

    def list(self, ref, *, scope, before=None, limit=50):
        """Newest first, with bounded keyset pagination over exact-version events."""
        ref = _ref(ref)
        if type(limit) is not int or not 1 <= limit <= 100:
            raise ValueError("Activity limit must be 1..100")
        if before is not None and (type(before) is not int or before < 1):
            raise ValueError("Activity before must be a positive sequence")
        where, parameters = self._visibility(scope)
        parameters.update(material=identity(ref), limit=limit + 1)
        if before is not None:
            where += " AND rowid < :before"
            parameters["before"] = before
        rows = self.db.execute(f"""SELECT rowid,* FROM knowledge_activity
            WHERE {where} AND material_key=:material ORDER BY rowid DESC LIMIT :limit""", parameters).fetchall()
        items = [self._event(row) for row in rows[:limit]]
        return {"items": items, "next_before": items[-1]["sequence"] if len(rows) > limit else None}
