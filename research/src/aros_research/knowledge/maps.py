"""Cumulative reading views over published material interpretations, not a graph store.

Overview receipts select the exact published versions, including reused results.
Universe remains authoritative for their summaries, scope and source references.
Session views contain that Session's completed interpretations; merely preparing
a request or mentioning a source does not establish knowledge of its contents.
"""
from __future__ import annotations

from copy import deepcopy
import json

from ..storage.sql import json_text
from ._storage import encoded, identity, normalize_scope, scope_filter
from .client import UniverseNotFound
from .overview_identity import fields as identity_fields


def _rows(knowledge, scope, session_id, before, through, limit):
    db = knowledge.db
    owner = {key: scope[key] for key in ("user_id", "workspace_id")}
    selected = owner if session_id and not knowledge.exact_scope else scope
    visible, values = scope_filter(db.dialect, "scope_json", selected, exact_scope=knowledge.exact_scope)
    if session_id:
        visible += f" AND {json_text(db.dialect, 'request_json', 'spec', 'domain', 'session_id')}=:session"
        values["session"] = session_id
    def ref(key):
        return json_text(db.dialect, "result_json", "overview_ref", key)
    refs = ",".join(ref(key) for key in ("origin", "object_id", "version_id"))
    # Cache reuse creates another receipt, not another material understanding.
    # Filter scope and the immutable completion cut before choosing its latest
    # receipt. Finishing an older pending request cannot displace an unread row.
    return db.execute(f"""WITH published AS (
        SELECT completion_seq,scope_json,result_json,
            ROW_NUMBER() OVER (PARTITION BY {refs} ORDER BY completion_seq DESC) AS occurrence
        FROM knowledge_overviews WHERE {visible} AND status IN ('ready','partial')
            AND {ref('version_id')} IS NOT NULL AND completion_seq<=:through)
        SELECT completion_seq,scope_json,result_json FROM published
        WHERE occurrence=1 AND completion_seq<:before
        ORDER BY completion_seq DESC LIMIT :limit""", {**values, "before": before, "through": through,
                                             "limit": limit + 1}).fetchall()


def _files(knowledge, items):
    # Reading a map must not need a live Host to rediscover a workspace root.
    if not knowledge.workspace_root or not items:
        return
    from .files import MaterialFiles
    files = MaterialFiles(knowledge.universe, knowledge.state_path, knowledge.workspace_root)
    originals = files.lookup_many(item[name + "_ref"] for item in items for name in ("material", "representation"))
    overviews = files.lookup_many((item["overview_ref"] for item in items), view="overview")
    for item in items:
        for name, bindings in (("material", originals), ("representation", originals), ("overview", overviews)):
            binding = bindings.get(encoded(item[name + "_ref"]))
            if binding:
                item[name + "_file"] = binding


def read(knowledge, *, scope, session_id=None, cursor=None, limit=20):
    """Read already published summaries, newest completed receipts first.

    Callers bind scope/session_id through their existing authorization owner.
    A Session keeps its own exact results after a project move; this never
    enumerates the previous project's other materials. No models or writes run.
    A filtered page may be empty with a next_cursor and must still be continued.
    """
    if knowledge.db.in_transaction:
        raise RuntimeError("Knowledge map I/O must run outside a database transaction")
    if not isinstance(limit, int) or isinstance(limit, bool) or not 1 <= limit <= 100:
        raise ValueError("limit must be between 1 and 100")
    scope = normalize_scope(scope)
    selection = identity(["overview-completion.v1", scope, session_id] + (["exact"] if knowledge.exact_scope else []))
    if cursor is not None:
        try:
            saved = json.loads(cursor)
        except (TypeError, ValueError):
            saved = None
        if not isinstance(saved, dict) or any(
                type(saved.get(key)) is not int or saved[key] < 0 for key in ("before", "through")):
            raise ValueError("Use the next_cursor returned by the Knowledge map")
        if saved.get("selection") != selection:
            raise ValueError("Knowledge map cursor belongs to a different selection")
        before, through = saved["before"], saved["through"]
    else:
        through = knowledge.db.execute("SELECT COALESCE(MAX(completion_seq),0) FROM knowledge_overviews").fetchone()[0]
        before = through + 1
    rows = _rows(knowledge, scope, session_id, before, through, limit)
    items, unavailable = [], 0
    for row in rows[:limit]:
        result = json.loads(row["result_json"])
        # A user-scoped request can have read a project-owned material. Check
        # the actual published scope, not just the request's broader scope.
        source_scope = json.loads(row["scope_json"]) if session_id and not knowledge.exact_scope else scope
        try:
            record = knowledge.universe.read(result["overview_ref"], scope=source_scope, limit=1)["object"]
        except UniverseNotFound:
            unavailable += 1
            continue
        meta = record["metadata"]
        items.append({"title": record["title"], "scope": record["scope"],
            "overview_ref": record["ref"], "material_ref": meta["material_ref"],
            "representation_ref": meta["representation_ref"], "summary": meta["summary"],
            **identity_fields(meta),
            "coverage": meta["coverage"], "sources": record["sources"],
            "applicability": {"detail": meta["detail"], "context_key": meta["context_key"],
                              "request_specific": meta["context_key"] != identity(None)},
            "read": {"action": "read", "ref": record["ref"]}})
    _files(knowledge, items)
    next_cursor = encoded({"selection": selection, "before": rows[limit - 1]["completion_seq"], "through": through}) if len(rows) > limit else None
    return {"schema": "research-knowledge-map.v1", "scope": scope, "session_id": session_id,
            "basis": "published_material_overviews", "aggregation": "per_material",
            "items": deepcopy(items), "next_cursor": next_cursor, "unavailable": unavailable}


def render(page):
    """Render complete saved summaries; source limitations remain alongside them."""
    label = "Session" if page["session_id"] else "Project" if page["scope"].get("project_id") else "User"
    lines = [f"# {label} Knowledge", "", "Published material interpretations; no cross-material synthesis.", ""]
    for item in page["items"]:
        lines.extend(["## " + " ".join(item["title"].split()), "", item["summary"], "",
                      "Coverage: `" + encoded(item["coverage"]) + "`", ""])
        for name in ("overview", "material", "representation"):
            binding = item.get(name + "_file")
            if binding:
                lines.append(f"[{name}]({binding['uri']})")
        lines.extend(["", "```json", json.dumps({key: item[key] for key in
            ("overview_ref", "material_ref", "representation_ref", "sources", "applicability")},
            ensure_ascii=False, indent=2), "```", ""])
    if page["unavailable"]:
        lines.extend([f"Unavailable in this scope: {page['unavailable']}.", ""])
    if page["next_cursor"]:
        lines.extend(["Continuation cursor:", "```json", page["next_cursor"], "```", ""])
    return "\n".join(lines)
