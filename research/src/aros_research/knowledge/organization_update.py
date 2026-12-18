"""One finite source revision, executed by the existing Knowledge task owner."""
from copy import deepcopy
import json

from ..storage.sql import json_text
from ._storage import encoded, normalize_scope
from .execution import configure, prepare_workspace
from .overview import _ref


def request(value):
    if set(value) - {"topic_ref", "source_updates", "title"}:
        raise ValueError("A topic revision contains its document and changed source versions")
    updates = value.get("source_updates")
    if not isinstance(updates, list) or not 1 <= len(updates) <= 50:
        raise ValueError("A topic revision batch needs 1..50 changed source versions")
    result = deepcopy(value)
    result["topic_ref"] = _ref(result.get("topic_ref"))
    selected = set()
    for update in result["source_updates"]:
        if not isinstance(update, dict) or set(update) - {
                "ref", "scope", "title", "kind", "previous_refs", "neutral_overview_ref"}:
            raise ValueError("Each source update contains exact reading references")
        update["ref"] = _ref(update.get("ref"))
        update["scope"] = normalize_scope(update.get("scope"))
        update["previous_refs"] = [_ref(ref) for ref in update.get("previous_refs", [])]
        if update.get("neutral_overview_ref") is not None:
            update["neutral_overview_ref"] = _ref(update["neutral_overview_ref"])
        key = (update["ref"]["origin"], update["ref"]["object_id"])
        if key in selected:
            raise ValueError("A topic revision selects one version of each changed source")
        selected.add(key)
    if "title" in result and (not isinstance(result["title"], str) or not result["title"].strip()):
        raise ValueError("title must be nonempty text")
    return result


def _inputs(saved):
    return [{"ordinal": ordinal, "status": "ready",
        "material": {name: item[name] for name in ("ref", "scope", "title", "kind") if name in item},
        "previous_refs": item["previous_refs"],
        **({"semantic_representation": {"overview_ref": item["neutral_overview_ref"]}}
           if item.get("neutral_overview_ref") else {})}
        for ordinal, item in enumerate(saved["source_updates"])]


def result(tasks, row):
    scope, saved = json.loads(row["scope_json"]), json.loads(row["request_json"])
    task_id = tasks._child_id(row)
    total = len(saved["source_updates"])
    if not tasks.knowledge.tasks().has(task_id, scope=scope, session_id=None):
        return {"status": row["status"], "run_ids": [], "documents": [],
                "progress": {"total": total, "processed": 0, "remaining": total, "active": 0}}
    value = tasks.knowledge.tasks().get(task_id, scope=scope)
    status = {"completed": "ready", "ready": "running", "paused": "waiting"}.get(value["status"], value["status"])
    projected = {name: value[name] for name in (
        "task_id", "run_id", "planned_run_id", "native_created", "waiting_reason", "result_ref",
        "content", "assets", "documents", "organization", "error") if name in value}
    if status == "ready":
        receipt = json_text(tasks.db.dialect, "source_json", "_result_ref")
        rows = [item for item in tasks.db.execute(f"""SELECT contribution_json,{receipt} AS result_ref
            FROM knowledge_organization_items WHERE task_key=:key AND contribution_json IS NOT NULL""", {"key": row["key"]})
            if item["result_ref"] and json.loads(item["result_ref"]) == value.get("result_ref")]
        missing = sum(not json.loads(item[0])["linked"] for item in rows)
        if len(rows) < total:
            return {**projected, "status": "pending", "waiting_reason": "source_links",
                "run_ids": [value["run_id"]] if value.get("run_id") else [],
                "progress": {"total": total, "processed": len(rows), "remaining": total - len(rows), "active": 0}}
        if missing:
            status = "partial"
            projected["incomplete_reason"] = f"{missing} changed sources are not linked to a saved or read version of this topic."
    terminal = status in {"ready", "partial", "failed", "cancelled"}
    return {**projected, "status": status, "run_ids": [value["run_id"]] if value.get("run_id") else [],
        "progress": {"total": total, "processed": total if terminal else 0,
                     "remaining": 0 if terminal else total, "active": 0 if terminal else total}}


def advance(tasks, row, scope, check):
    spec = tasks._freeze(row, scope, check)
    if spec is None:
        return
    task_id = tasks._child_id(row)
    child = tasks.knowledge.tasks()
    if not child.has(task_id, scope=scope, session_id=None):
        from .organization import _materials_message
        saved = json.loads(row["request_json"])
        spec = configure(tasks.knowledge, deepcopy(spec))
        spec.update(run_id=task_id, domain={"kind": "research_task", "id": task_id}, messages=[
            {"message_id": task_id + ":role", "role": "system", "content": [{"type": "text", "text":
                "Update the supplied document for these source changes, preserving human contributions, conditions and disagreements.\n\n"
                "Use document.read and the exact material versions to compare the current complete text with the changes; "
                "reuse retained readings. If the document already incorporates them, read and reuse it.\n\n"
                "Save through knowledge(save) with the document's base_ref and exact sources. "
                "Retain still-relevant sources and relations when replacing those lists. "
                "Return the revised or reused document and any unresolved source differences."}]},
            {"message_id": task_id + ":sources", "role": "user", "content": []}])
        prepare_workspace(spec, f"organize-{row['sequence']:06d}/update")
        body = json.loads(_materials_message(tasks.knowledge, row, spec, _inputs(saved)))
        body["document"] = {"read": {"action": "read", "ref": saved["topic_ref"], "scope": scope}}
        spec["messages"][1]["content"] = [{"type": "text", "text": encoded(body)}]
        check()
        child.prepare(task_id, spec, operation_id=task_id + ":create", own_workspace=False)
    child.advance(task_id, scope=scope)
    _collect_links(tasks, row, scope, check)
    value = result(tasks, row)
    check()
    tasks._save(row["key"], value["status"], result=value, error=value.get("error"))


def _collect_links(tasks, row, scope, check):
    """Verify retained links through the same dependency reader, without a model."""
    from .organization import _coverage
    from .organization_dependencies import advance as dependency_page, prepare as dependency_input
    value = tasks.knowledge.tasks().get(tasks._child_id(row), scope=scope)
    if value["status"] != "completed" or not value.get("result_ref"):
        return
    request = json.loads(row["request_json"])
    target = request["topic_ref"]
    documents = [item for item in value.get("documents", []) if all(
        item["ref"][name] == target[name] for name in ("origin", "object_id"))]
    saved = {item["ordinal"]: dict(item) for item in tasks.db.execute("""SELECT ordinal,source_json,contribution_json
        FROM knowledge_organization_items WHERE task_key=:key""", {"key": row["key"]})}
    changes, pages = [], 16
    for item in _inputs(request):
        old = saved.get(item["ordinal"])
        source = json.loads(old["source_json"]) if old else None
        if source is not None and source.get("_result_ref") != value["result_ref"]:
            source = None
        if source is not None and old["contribution_json"]:
            continue
        if source is None:
            direct = not _coverage([item], documents)[0]
            if direct or not documents:
                source, linked = item, direct
            else:
                source = dependency_input(item, track_current=True, documents=[document["ref"] for document in documents])
                linked = None
            source["_result_ref"] = value["result_ref"]
        else:
            linked = None
        while "_dependency_scan" in source and pages:
            source = dependency_page(tasks.knowledge, source, scope)
            pages -= 1
        if "_dependency_scan" not in source and linked is None:
            linked = any(document.get("current_source") for document in source.get("affected_documents", []))
        changes.append({"key": row["key"], "ordinal": item["ordinal"], "task": tasks._child_id(row),
            "source": encoded(source), "result": encoded({"linked": linked}) if linked is not None else None})
        if pages == 0:
            break
    if changes:
        check()
        with tasks.db.transaction(write=True, owner=("knowledge-user-task", row["key"])):
            tasks.db.executemany("""INSERT INTO knowledge_organization_items
                (task_key,ordinal,child_task_id,source_json,contribution_json)
                VALUES(:key,:ordinal,:task,:source,:result) ON CONFLICT(task_key,ordinal) DO UPDATE SET
                    source_json=excluded.source_json,contribution_json=excluded.contribution_json""", changes)
