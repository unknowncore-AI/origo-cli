"""Advance ready parts of one import through the existing finite Knowledge tasks."""
from copy import deepcopy
import json

from ..storage.sql import json_text
from ._storage import encoded, identity
from .client import UniverseNotFound
from .execution import configure, prepare_workspace
from .overview_prompt import input_capacity
from .organization_views import acquisition_key, child_result, current_child, members, result


def _candidates(tasks, row, scope):
    from .automatic import annotate
    from .organization import _material_inputs
    request = json.loads(row["request_json"])
    if "materials" in request:
        from .organization_selection import candidates
        saved = {item[0] for item in tasks.db.execute(
            "SELECT ordinal FROM knowledge_organization_items WHERE task_key=:key", {"key": row["key"]})}
        return candidates(tasks, row, scope, saved)
    source_scope = request.get("acquisition_scope", scope)
    key = acquisition_key(tasks, row)
    header = tasks.db.execute(f"""SELECT scope_json,
        {json_text(tasks.db.dialect, 'interpretation_json', 'scope')} AS reading_scope
        FROM knowledge_acquisitions WHERE key=:key""", {"key": key}).fetchone()
    reading_scope = json.loads(header["reading_scope"] or header["scope_json"])
    reading_id = ":reading_prefix || CAST(i.ordinal AS TEXT)"
    terminal = "('ready','partial','failed','cancelled','unavailable')"
    rows = tasks.db.execute(f"""SELECT i.ordinal,i.result_json FROM knowledge_acquisition_items i
        LEFT JOIN knowledge_organization_items m ON m.task_key=:task AND m.ordinal=i.ordinal
        LEFT JOIN knowledge_user_tasks r ON r.operation_id={reading_id} AND r.scope_json=:scope
        LEFT JOIN knowledge_overviews o ON o.operation_id={reading_id} AND o.scope_json=:scope
        WHERE i.task_key=:acquisition_key AND i.done=1 AND i.interpretation_ready=1 AND m.ordinal IS NULL
          AND (r.key IS NULL OR r.status IN {terminal}) AND (o.key IS NULL OR o.status IN {terminal})
        ORDER BY i.ordinal LIMIT 50""", {"task": row["key"], "acquisition_key": key,
            "reading_prefix": request["acquisition_id"] + ":material-overview:", "scope": encoded(reading_scope)}).fetchall()
    page = annotate(tasks.knowledge, {"operation_id": request["acquisition_id"], "scope": source_scope,
        "items": [json.loads(item["result_json"]) for item in rows]}, include_organization=False)
    return _material_inputs(page["items"])[0]


def _save_unavailable(tasks, row, items, check):
    if not items:
        return
    check()
    with tasks.db.transaction(write=True, owner=("knowledge-user-task", row["key"])):
        for item in items:
            tasks.db.execute("""INSERT INTO knowledge_organization_items
                (task_key,ordinal,source_json,contribution_json) VALUES(:key,:ordinal,:source,:result)
                ON CONFLICT(task_key,ordinal) DO NOTHING""", {"key": row["key"], "ordinal": item["ordinal"],
                    "source": encoded(item), "result": encoded({"status": "failed", "linked": False,
                        "reading_complete": False, "error": item.get("error")})})


def _select(tasks, row, spec, candidates, check):
    from .organization_dependencies import prepare
    capacity = (input_capacity(spec) or 100000) // 2
    selected, size = [], 0
    for item in candidates:
        length = len(encoded(item).encode("utf-8"))
        if selected and size + length > capacity:
            break
        selected.append(item)
        size += length
    check()
    with tasks.db.transaction(write=True, owner=("knowledge-user-task", row["key"])):
        tasks.db.executemany("""INSERT INTO knowledge_organization_items(task_key,ordinal,source_json)
            VALUES(:key,:ordinal,:source)""", [{"key": row["key"], "ordinal": item["ordinal"],
                "source": encoded(prepare(item))} for item in selected])


def _selected(tasks, row):
    return [dict(item) for item in tasks.db.execute("""SELECT ordinal,source_json FROM knowledge_organization_items
        WHERE task_key=:key AND child_task_id IS NULL AND contribution_json IS NULL ORDER BY ordinal""",
        {"key": row["key"]})]


def _dependencies(tasks, row, scope, selected, check):
    from .organization_dependencies import advance
    sources = [json.loads(item["source_json"]) for item in selected]
    changed = {}
    for _ in range(16):
        index = next((index for index, item in enumerate(sources) if "_dependency_scan" in item), None)
        if index is None:
            break
        sources[index] = advance(tasks.knowledge, sources[index], scope)
        changed[index] = sources[index]
    if changed:
        check()
        with tasks.db.transaction(write=True, owner=("knowledge-user-task", row["key"])):
            tasks.db.executemany("""UPDATE knowledge_organization_items SET source_json=:source
                WHERE task_key=:key AND ordinal=:ordinal""", [{"key": row["key"], "ordinal": item["ordinal"],
                    "source": encoded(item)} for item in changed.values()])
    return sources


def _prepare(tasks, row, scope, spec, selected, check):
    from .organization import INSTRUCTIONS, _materials_message
    task_id = tasks._child_id(row) + ":batch:" + str(selected[0]["ordinal"])
    command = task_id + ":create"
    spec = configure(tasks.knowledge, deepcopy(spec))
    spec.update(run_id=task_id, domain={"kind": "research_task", "id": task_id}, messages=[
        {"message_id": task_id + ":role", "role": "system", "content": [{"type": "text", "text":
            INSTRUCTIONS + "\nThis is one selected material batch. Complete only these materials; other batches advance separately."}]},
        {"message_id": task_id + ":materials", "role": "user", "content": []}])
    prepare_workspace(spec, f"organize-{row['sequence']:06d}/batch-{selected[0]['ordinal']}")
    spec["messages"][1]["content"] = [{"type": "text", "text":
        _materials_message(tasks.knowledge, row, spec, selected, suffix=str(selected[0]["ordinal"]))}]
    check()
    with tasks.db.transaction(write=True, owner=("knowledge-user-task", row["key"]), owners=(
            ("knowledge-task", task_id), ("knowledge-run", task_id), ("knowledge-command", command))):
        tasks.knowledge.tasks().prepare(task_id, spec, operation_id=command, own_workspace=False)
        for item in selected:
            tasks.db.execute("""UPDATE knowledge_organization_items SET child_task_id=:task,source_json=:source
                WHERE task_key=:key AND ordinal=:ordinal""", {"key": row["key"], "ordinal": item["ordinal"],
                    "task": task_id, "source": encoded(item)})
    return task_id


def _collect(tasks, row, scope, task_id, check, *, error=None):
    from .organization import _coverage, _coverage_reason
    value = child_result(tasks, row, task_id)
    if error is not None and value["status"] != "cancelled":
        value.update(status="failed", error=value.get("error") or error)
    if (value["status"] not in {"ready", "partial", "failed", "cancelled"}
            or value["status"] in {"ready", "partial"} and not value.get("result_ref")):
        return False
    outcomes = []
    for item in members(tasks, row, task_id):
        source = json.loads(item["source_json"])
        missing, limited = _coverage([source], value.get("documents", []))
        reason = _coverage_reason(1, missing, limited)
        status = "partial" if reason else "ready"
        contribution = {"status": status if value["status"] in {"ready", "partial"} else value["status"],
                        "linked": not missing, "reading_complete": not limited}
        if contribution["status"] == "failed":
            contribution["run_id"] = value.get("run_id") or value.get("planned_run_id")
        if value.get("error"):
            contribution["error"] = value["error"]
        if reason:
            contribution["incomplete_reason"] = reason
        outcomes.append({"key": row["key"], "ordinal": item["ordinal"], "result": encoded(contribution)})
    check()
    with tasks.db.transaction(write=True, owner=("knowledge-user-task", row["key"])):
        tasks.db.executemany("""UPDATE knowledge_organization_items SET contribution_json=:result
            WHERE task_key=:key AND ordinal=:ordinal AND contribution_json IS NULL""", outcomes)
    return True


def _advance_child(tasks, row, scope, task_id, check):
    try:
        tasks.knowledge.tasks().advance(task_id, scope=scope)
    except (ValueError, UniverseNotFound) as error:
        # The child request already exists. A rejected creation belongs to this
        # batch, and does not manufacture a native result or retry the request.
        _collect(tasks, row, scope, task_id, check,
                 error={"code": getattr(error, "code", type(error).__name__), "message": str(error)})
    else:
        _collect(tasks, row, scope, task_id, check)


def advance(tasks, row, scope, check):
    spec = tasks._freeze(row, scope, check)
    if spec is None:
        return
    active = tasks.db.execute("""SELECT child_task_id,MIN(ordinal) AS first_ordinal
        FROM knowledge_organization_items WHERE task_key=:key AND contribution_json IS NULL AND child_task_id IS NOT NULL
        GROUP BY child_task_id ORDER BY first_ordinal LIMIT 1""", {"key": row["key"]}).fetchone()
    candidates, selected = [], []
    preparing = False
    if active:
        task_id = active["child_task_id"]
        _advance_child(tasks, row, scope, task_id, check)
    else:
        selected = _selected(tasks, row)
        if not selected:
            candidates = _candidates(tasks, row, scope)
            _save_unavailable(tasks, row, [item for item in candidates if not item.get("material")], check)
            candidates = [item for item in candidates if item.get("material")]
            if candidates:
                _select(tasks, row, spec, candidates, check)
                selected = _selected(tasks, row)
        if selected:
            sources = _dependencies(tasks, row, scope, selected, check)
            preparing = any("_dependency_scan" in item for item in sources)
        if selected and not preparing:
            task_id = _prepare(tasks, row, scope, spec, sources, check)
            _advance_child(tasks, row, scope, task_id, check)
    value = result(tasks, row)
    if preparing:
        value.update(status="pending", waiting_reason=None)
    if not active and not candidates and not selected and not value["progress"]["active"] and value["progress"]["remaining"]:
        acquiring = "materials" not in json.loads(row["request_json"]) and tasks.db.execute("""SELECT 1 FROM knowledge_acquisition_items
            WHERE task_key=:key AND done=0 LIMIT 1""", {"key": acquisition_key(tasks, row)}).fetchone()
        value.update(status="waiting", waiting_reason="material_acquisition" if acquiring else "material_reading")
    check()
    tasks._save(row["key"], value["status"], result=value, error=value.get("error"))


def continue_task(tasks, row, scope, command_id, check):
    child = tasks.knowledge.tasks()
    key = identity([scope, row["operation_id"], "continue_organization", command_id])
    accepted = tasks.db.execute("SELECT request_json,result_json FROM knowledge_user_commands WHERE key=:key", {"key": key}).fetchone()
    if accepted and accepted["result_json"]:
        return tasks.get(row["operation_id"], scope=scope)
    task_id = (json.loads(accepted["request_json"])["task_id"] if accepted
               else current_child(tasks, row, incomplete_first=True))
    if accepted is None:
        check()
        with tasks.db.transaction(write=True, owner=("knowledge-user-task", row["key"])):
            tasks.db.execute("""INSERT INTO knowledge_user_commands(key,scope_json,operation,request_json)
                VALUES(:key,:scope,'continue_organization',:request)""", {"key": key,
                    "scope": encoded(scope), "request": encoded({"task_id": task_id})})
    if task_id is not None:
        value = child.get(task_id, scope=scope)
        if value["status"] in {"completed", "failed", "cancelled"} and not value.get("result_ref"):
            # The actual terminal receipt is still owned by KnowledgeTasks.
            # Finish its publication before asking that owner for a successor.
            value = child.advance(task_id, scope=scope)
        command = command_id + ":" + task_id
        saved = child._command_event(task_id, command)
        if saved and saved["kind"] == "continuation_requested":
            original = json.loads(saved["payload_json"])["request"]
            child.continue_task(task_id, original["message"], scope=scope, command_id=command,
                                source_run_id=original["source_run_id"])
        elif saved or not value.get("result_ref"):
            child.control(task_id, "resume", scope=scope, command_id=command)
        else:
            message = {"message_id": task_id + ":continue:" + command_id, "role": "user", "content": [{"type": "text", "text":
                "Continue this material batch from its saved documents and tool results. Complete remaining integration "
                "without repeating finished work; retain any remaining reading limits."}]}
            child.continue_task(task_id, message, scope=scope, command_id=command,
                                source_run_id=value.get("run_id") or value["planned_run_id"])
        check()
        with tasks.db.transaction(write=True, owner=("knowledge-user-task", row["key"])):
            tasks.db.execute("""UPDATE knowledge_organization_items SET contribution_json=NULL
                WHERE task_key=:key AND child_task_id=:task""", {"key": row["key"], "task": task_id})
    check()
    with tasks.db.transaction(write=True, owner=("knowledge-user-task", row["key"])):
        tasks.db.execute("UPDATE knowledge_user_commands SET result_json=:receipt WHERE key=:key",
                         {"key": key, "receipt": encoded({"task_id": task_id})})
    advance(tasks, row, scope, check)
    return tasks.get(row["operation_id"], scope=scope)
