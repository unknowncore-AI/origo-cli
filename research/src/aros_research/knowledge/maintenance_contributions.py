"""Observe existing task contributions that arrived after their source changed."""
import json

from ..storage.sql import json_array_length, json_text
from ._storage import encoded, normalize_scope
from .organization_dependencies import advance as dependency_page, prepare_sources


def _handled(maintenance, scope, document, source):
    db = maintenance.db
    topic = {name: json_text(db.dialect, "u.request_json", "topic_ref", name) for name in ("origin", "object_id")}
    updates = json_text(db.dialect, "u.request_json", "source_updates")
    if db.dialect == "postgresql":
        values = f"jsonb_array_elements(CAST({updates} AS jsonb)) AS source(value)"
    else:
        values = f"json_each({updates}) AS source"
    ref = " AND ".join(f"{json_text(db.dialect, 'source.value', 'ref', name)}=:{name}"
                       for name in ("origin", "object_id", "version_id"))
    return db.execute(f"""SELECT 1 FROM knowledge_user_tasks u WHERE u.scope_json=:scope AND u.kind='organize'
        AND {topic['origin']}=:topic_origin AND {topic['object_id']}=:topic_object
        AND EXISTS(SELECT 1 FROM {values} WHERE {ref}) LIMIT 1""", {
            "scope": encoded(scope), "topic_origin": document["origin"], "topic_object": document["object_id"],
            **source}).fetchone() is not None


def _events(db):
    topic = json_text(db.dialect, "u.request_json", "topic_ref")
    return f"""FROM knowledge_task_events e JOIN knowledge_agent_tasks t ON t.task_id=e.task_id
        LEFT JOIN knowledge_user_tasks u ON u.key=substr(e.task_id,16)
        WHERE e.kind='result' AND t.scope_json=:scope AND {topic} IS NULL
          AND e.sequence>:after"""


def pending(maintenance, scope, after):
    db = maintenance.db
    documents = json_array_length(db.dialect, "e.payload_json", "documents")
    return db.execute(f"SELECT 1 {_events(db)} AND {documents}>0 LIMIT 1",
                      {"scope": encoded(scope), "after": after}).fetchone() is not None


def _event(maintenance, scope, after, through):
    db = maintenance.db
    documents = json_text(db.dialect, "e.payload_json", "documents")
    return db.execute(f"""SELECT e.sequence,{documents} AS documents {_events(db)}
        AND e.sequence<=:through ORDER BY e.sequence LIMIT 20""",
        {"scope": encoded(scope), "after": after, "through": through}).fetchall()


def _update(maintenance, key, scope, item, cursor, check):
    universe = maintenance.knowledge.universe
    # Retain the actual contribution even if a human has since edited it.
    # The original maintenance admission rechecks that topic's current links.
    current = universe.select([item["document"]["ref"]], scope=scope,
                              include_history=True, library_filter={"state": "active"})["items"]
    if not current or normalize_scope(current[0]["scope"]) != scope:
        return True
    after = item.get("source_offset", 0)
    if after >= len(item["source_origins"]):
        return True
    entry = item["source_origins"][after]
    before = entry["material"]
    latest = universe.history(before["ref"]["object_id"], origin=before["ref"]["origin"],
                              scope=before["scope"], limit=1)["items"][0]
    if (latest["ref"] not in entry.get("versions", [before["ref"]]) and latest.get("library", {}).get("state") == "active"
            and not _handled(maintenance, scope, item["document"]["ref"], latest["ref"])):
        maintenance._enqueue(key, {"material": latest, "affected_documents": [{
            "ref": item["document"]["ref"], "source_refs": entry["source_refs"]}]}, cursor, check)
    item["source_offset"] = after + 1
    return item["source_offset"] == len(item["source_origins"])


def advance(maintenance, key, scope, cursor, scan, check, limit):
    """Page actual result receipts; never treat arbitrary document edits as inputs."""
    through = scan.get("result_through")
    if through is None:
        through = maintenance.db.execute("SELECT COALESCE(MAX(sequence),0) FROM knowledge_task_events").fetchone()[0]
        scan["result_through"] = through
    for _ in range(limit):
        item = scan.get("contribution")
        if item is not None:
            if "_dependency_scan" in item:
                item = dependency_page(maintenance.knowledge, item, scope)
                scan["contribution"] = item
            else:
                if _update(maintenance, key, scope, item, cursor, check):
                    scan.pop("contribution")
                else:
                    scan["contribution"] = item
            maintenance._save(key, cursor, scan, check)
            continue
        event = scan.get("result_event")
        if event is not None:
            if event["documents"]:
                scan["contribution"] = prepare_sources(event["documents"].pop(0))
            else:
                scan["result_cursor"] = event["sequence"]
                scan.pop("result_event")
            maintenance._save(key, cursor, scan, check)
            continue
        after = scan.get("result_cursor", 0)
        page = _event(maintenance, scope, after, through)
        selected = next((event for event in page if event["documents"] and json.loads(event["documents"])), None)
        if selected is not None:
            scan["result_event"] = {"sequence": selected["sequence"],
                "documents": [{"ref": document["ref"]} for document in json.loads(selected["documents"])]}
        else:
            scan["result_cursor"] = page[-1]["sequence"] if page else through
            if scan["result_cursor"] >= through:
                scan.pop("result_through")
                maintenance._save(key, cursor, scan, check)
                return True
        maintenance._save(key, cursor, scan, check)
    return False
