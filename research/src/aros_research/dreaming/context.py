"""Select published understanding for a new context without advancing Dreaming."""
import json

from ..database import transaction
from ..ttcs._runs import digest, encode
from .sources import _scope


_CANDIDATES = 20
_BODY_BYTES = 65536
_NOTICE = "Published user/project understanding; preserve its conditions and source references:\n"
_REFERENCE = ('Publication body is not included in this context. Use '
              'knowledge(action="read", ref=...) with this exact ref to read the complete saved version.')


def _selections(service, scope, task, topic):
    values = {"scope": digest(scope)}
    if task and topic is None:
        with transaction(service.path) as db:
            mind = db.execute("""SELECT topic,object_id FROM dreaming_topics
                WHERE scope_key=:scope AND topic='mind'""", values).fetchone()
            others = db.execute("""SELECT 1 FROM dreaming_topics
                WHERE scope_key=:scope AND topic!='mind' LIMIT 1""", values).fetchone()
        if mind:
            yield dict(mind)
        if not others:
            return
        candidates = service.publisher.context_candidates(scope, task, limit=_CANDIDATES)
        if not candidates:
            return
        values.update({f"id{index}": item["ref"]["object_id"] for index, item in enumerate(candidates)})
        selected = ",".join(f":id{index}" for index in range(len(candidates)))
        with transaction(service.path) as db:
            topics = {row["object_id"]: row["topic"] for row in db.execute(f"""SELECT topic,object_id
                FROM dreaming_topics WHERE scope_key=:scope AND topic!='mind' AND object_id IN ({selected})""", values)}
        for item in candidates:
            if item["ref"]["object_id"] in topics:
                yield {"topic": topics[item["ref"]["object_id"]], "ref": item["ref"],
                       "size_bytes": item.get("size_bytes")}
        return
    condition = " AND topic=:topic" if topic is not None else ""
    if topic is not None:
        values["topic"] = topic
    with transaction(service.path) as db:
        rows = db.execute(f"""SELECT topic,object_id FROM dreaming_topics WHERE scope_key=:scope{condition}
            ORDER BY topic!='mind',topic""", values).fetchall()
    yield from (dict(row) for row in rows)


def context(service, scope, *, task=None, topic=None, exact_scope=False):
    """Mind first, relevant exact versions next, within the original 3K/2K limits.

    Explicit-topic and no-task reads preserve the existing management view.
    Task-directed reads hydrate at most one page of matching publications.
    """
    scope = _scope(scope)
    if service.count is None:
        return []
    scopes = [scope] if exact_scope else [{key: value for key, value in scope.items() if key != "project_id"}]
    if scope.get("project_id") and not exact_scope:
        scopes.append(scope)
    result = []
    for current_scope in scopes:
        limit, selected, merged = service._injection_limit(current_scope), [], set()
        for row in _selections(service, current_scope, task, topic):
            if row.get("ref") and encode(row["ref"]) in merged:
                continue
            if task and topic is None:
                try:
                    publication = service.publisher.read_context(row.get("ref") or {"object_id": row["object_id"]},
                        scope=current_scope, max_bytes=_BODY_BYTES, size_bytes=row.get("size_bytes"))
                except KeyError:
                    continue
            else:
                publication = service._current(row["object_id"], current_scope)
            if publication is None or encode(publication["ref"]) in merged:
                continue
            full = "text" in publication
            text = service._context_text(current_scope, row["topic"], publication["text"]) if full else _REFERENCE
            item = {"scope": current_scope, "topic": row["topic"], "ref": publication["ref"],
                    "text": text, "token_count": service.count(text)}
            if not full:
                item["representation"] = "reference_only"
            if service.count(_NOTICE + json.dumps([*selected, item], ensure_ascii=False)) + 2 > limit:
                item = {**item, "representation": "reference_only", "text": _REFERENCE,
                        "token_count": service.count(_REFERENCE)}
                if service.count(_NOTICE + json.dumps([*selected, item], ensure_ascii=False)) + 2 > limit:
                    continue
            selected.append(item)
            if row["topic"] == "mind" and item.get("representation") != "reference_only":
                with transaction(service.path) as db:
                    job = db.execute("""SELECT mature_refs FROM dreaming_jobs WHERE scope_key=:scope_key
                        AND topic='mind' AND status='published' AND publication_ref=:ref ORDER BY rowid DESC LIMIT 1""",
                        {"scope_key": digest(current_scope), "ref": encode(publication["ref"])}).fetchone()
                if job:
                    merged.update(encode(ref["ref"]) for ref in json.loads(job["mature_refs"]))
        result.extend(selected)
    return result
