"""Bounded organization views derived from material contributions and owned Runs."""
import json

from ..storage.sql import json_bool, json_text
from ._storage import identity, visible_scope


def acquisition_key(tasks, row):
    request = json.loads(row["request_json"])
    reader = json.loads(row["scope_json"])
    scope = request.get("acquisition_scope", reader)
    key = identity([scope, request["acquisition_id"]])
    if not visible_scope(scope, reader, exact_scope=tasks.knowledge.exact_scope) or not tasks.db.execute(
            "SELECT 1 FROM knowledge_acquisitions WHERE key=:key", {"key": key}).fetchone():
        raise KeyError(request["acquisition_id"])
    return key


def progress(tasks, row):
    db = tasks.db
    request = json.loads(row["request_json"])
    total = (len(request["materials"]) if "materials" in request else
             db.execute("SELECT COUNT(*) FROM knowledge_acquisition_items WHERE task_key=:key",
                        {"key": acquisition_key(tasks, row)}).fetchone()[0])
    counts = db.execute("""SELECT COUNT(contribution_json) AS processed,
        SUM(CASE WHEN contribution_json IS NULL AND child_task_id IS NOT NULL THEN 1 ELSE 0 END) AS active
        FROM knowledge_organization_items WHERE task_key=:key""", {"key": row["key"]}).fetchone()
    return {"total": total, "processed": counts["processed"],
            "remaining": max(0, total - counts["processed"]), "active": counts["active"] or 0}


def members(tasks, row, task_id):
    return [dict(item) for item in tasks.db.execute("""SELECT * FROM knowledge_organization_items
        WHERE task_key=:key AND child_task_id=:task ORDER BY ordinal""", {"key": row["key"], "task": task_id})]


def child_result(tasks, row, task_id):
    from .organization import _incomplete_reason
    value = tasks.knowledge.tasks().get(task_id, scope=json.loads(row["scope_json"]))
    result = {name: value[name] for name in ("task_id", "run_id", "planned_run_id", "native_created", "waiting_reason",
        "result_ref", "content", "assets", "documents", "organization", "error") if name in value}
    result["status"] = {"completed": "ready", "ready": "running", "paused": "waiting"}.get(value["status"], value["status"])
    if result["status"] == "ready":
        inputs = [json.loads(item["source_json"]) for item in members(tasks, row, task_id)]
        reason = _incomplete_reason(inputs, value.get("documents", []))
        if reason:
            result.update(status="partial", incomplete_reason=reason)
    failure = tasks.db.execute(f"""SELECT contribution_json FROM knowledge_organization_items
        WHERE task_key=:key AND child_task_id=:task
          AND {json_text(tasks.db.dialect, 'contribution_json', 'status')}='failed'
          AND {json_text(tasks.db.dialect, 'contribution_json', 'run_id')}=:run
        ORDER BY ordinal LIMIT 1""", {"key": row["key"], "task": task_id,
            "run": value.get("run_id") or value.get("planned_run_id")}).fetchone()
    if failure and result["status"] != "cancelled":
        result.update(status="failed", error=json.loads(failure[0]).get("error") or result.get("error"))
    if result["status"] == "failed" and not result.get("error"):
        error = tasks.db.execute(f"""SELECT {json_text(tasks.db.dialect, 'r.control_data', 'snapshot', 'error')}
            FROM knowledge_agent_tasks t JOIN knowledge_tasks n ON n.task_id=t.current_task_id
            JOIN auxiliary_runs r ON r.run_id=n.run_id WHERE t.task_id=:task""", {"task": task_id}).fetchone()
        if error and error[0]:
            result["error"] = json.loads(error[0])
    result["run_ids"] = [value["run_id"]] if value.get("run_id") else []
    return result


def current_child(tasks, row, *, incomplete_first=False):
    incomplete = (f"MIN(CASE WHEN {json_text(tasks.db.dialect, 'contribution_json', 'status')}='ready' "
                  "THEN 1 ELSE 0 END),") if incomplete_first else ""
    item = tasks.db.execute(f"""SELECT child_task_id,MIN(ordinal) AS first_ordinal,
        MIN(CASE WHEN contribution_json IS NULL THEN 0 ELSE 1 END) AS finished,
        MIN(CASE WHEN {json_text(tasks.db.dialect, 'contribution_json', 'status')}='cancelled' THEN 0 ELSE 1 END) AS uncancelled
        FROM knowledge_organization_items WHERE task_key=:key AND child_task_id IS NOT NULL
        GROUP BY child_task_id ORDER BY finished,uncancelled,{incomplete}first_ordinal DESC LIMIT 1""", {"key": row["key"]}).fetchone()
    return item["child_task_id"] if item else None


def result(tasks, row):
    tally = progress(tasks, row)
    task_id = current_child(tasks, row)
    value = child_result(tasks, row, task_id) if task_id else {"run_ids": [], "documents": []}
    if value.get("status") == "cancelled":
        return {**value, "progress": tally}
    # Only the current/recent batch body travels with the task header. Earlier
    # native results remain available through the paged batch references.
    if tally["remaining"]:
        if tally["active"]:
            status = value.get("status", "pending")
            if status in {"ready", "partial", "cancelled"}:
                status = "pending"
        else:
            saved = json.loads(row["result_json"]) if row["result_json"] else {}
            status = "waiting" if row["status"] == "waiting" else "pending"
            value["waiting_reason"] = saved.get("waiting_reason") if status == "waiting" else None
        return {**value, "status": status, "progress": tally}
    status_expr = json_text(tasks.db.dialect, "contribution_json", "status")
    linked = json_bool(tasks.db.dialect, "contribution_json", "linked")
    complete = json_bool(tasks.db.dialect, "contribution_json", "reading_complete")
    counts = tasks.db.execute(f"""SELECT
        SUM(CASE WHEN {status_expr}<>'ready' THEN 1 ELSE 0 END) AS incomplete,
        SUM(CASE WHEN {linked} IS FALSE THEN 1 ELSE 0 END) AS missing,
        SUM(CASE WHEN {complete} IS FALSE THEN 1 ELSE 0 END) AS limited
        FROM knowledge_organization_items WHERE task_key=:key""", {"key": row["key"]}).fetchone()
    if counts["incomplete"]:
        from .organization import _coverage_reason
        value["incomplete_reason"] = (_coverage_reason(tally["total"], counts["missing"], counts["limited"])
            or f"{counts['incomplete']} material contributions did not finish.")
        if not value.get("error"):
            failure = tasks.db.execute(f"""SELECT child_task_id,contribution_json FROM knowledge_organization_items
                WHERE task_key=:key AND {json_text(tasks.db.dialect, 'contribution_json', 'error')} IS NOT NULL
                ORDER BY ordinal LIMIT 1""", {"key": row["key"]}).fetchone()
            if failure:
                value["error"] = {**json.loads(failure["contribution_json"])["error"], "task_id": failure["child_task_id"]}
    else:
        value.pop("incomplete_reason", None)
    return {**value, "status": "partial" if counts["incomplete"] else "ready", "progress": tally}


def batches(tasks, row, *, before=None, limit=50):
    if type(limit) is not int or not 1 <= limit <= 100 or before is not None and (type(before) is not int or before < 0):
        raise ValueError("Use limit 1..100 and a nonnegative before cursor")
    values = {"key": row["key"], "scope": row["scope_json"], "limit": limit + 1}
    having = ""
    if before is not None:
        having = "HAVING MIN(ordinal)<:before"
        values["before"] = before
    field = lambda column, *path: json_text(tasks.db.dialect, column, *path)
    status = f"COALESCE({field('t.result_json', 'status')},{field('r.control_data', 'snapshot', 'status')},'pending')"
    uncreated = json_bool(tasks.db.dialect, 't.result_json', 'native_created')
    rows = tasks.db.execute(f"""WITH selected AS (
        SELECT child_task_id,MIN(ordinal) AS cursor,COUNT(*) AS material_count,
            COUNT(contribution_json) AS processed,
            SUM(CASE WHEN {field('contribution_json', 'status')}<>'ready' THEN 1 ELSE 0 END) AS incomplete
        FROM knowledge_organization_items WHERE task_key=:key AND child_task_id IS NOT NULL
        GROUP BY child_task_id {having} ORDER BY cursor DESC LIMIT :limit
    ) SELECT b.*,{field('i.source_json', 'material', 'title')} AS title,
        {status} AS status,CASE WHEN {uncreated} IS FALSE THEN NULL ELSE n.run_id END AS run_id,
        {field('t.result_json', 'result_ref')} AS result_ref,
        COALESCE({field('t.result_json', 'waiting_reason')},{field('r.control_data', 'snapshot', 'waiting_reason')}) AS waiting_reason,
        COALESCE({field('t.result_json', 'error')},{field('r.control_data', 'snapshot', 'error')}) AS error,
        (SELECT f.contribution_json FROM knowledge_organization_items f
         WHERE f.task_key=:key AND f.child_task_id=b.child_task_id
           AND {field('f.contribution_json', 'status')}='failed'
           AND {field('f.contribution_json', 'run_id')}=n.run_id
         ORDER BY f.ordinal LIMIT 1) AS failure
        FROM selected b JOIN knowledge_organization_items i ON i.task_key=:key AND i.ordinal=b.cursor
        JOIN knowledge_agent_tasks t ON t.task_id=b.child_task_id AND t.scope_json=:scope AND t.session_id IS NULL
        JOIN knowledge_tasks n ON n.task_id=t.current_task_id
        LEFT JOIN auxiliary_runs r ON r.run_id=n.run_id
        ORDER BY b.cursor DESC""", values).fetchall()
    items = []
    for saved in rows[:limit]:
        status = {"ready": "running", "paused": "waiting"}.get(saved["status"], saved["status"])
        if status == "completed":
            # The original organizer saves material coverage after collecting the
            # Run. Until then, its deterministic finalization is still pending.
            status = ("running" if not saved["result_ref"] or saved["processed"] < saved["material_count"]
                      else "partial" if saved["incomplete"] else "ready")
        if saved["failure"] and status != "cancelled":
            status = "failed"
        failure = json.loads(saved["failure"]) if saved["failure"] else {}
        error = failure.get("error") or (json.loads(saved["error"]) if saved["error"] else None)
        item = {"cursor": saved["cursor"], "task_id": saved["child_task_id"], "run_id": saved["run_id"],
            "status": status, "material_count": saved["material_count"],
            "result_ref": json.loads(saved["result_ref"]) if saved["result_ref"] else None}
        if saved["title"]:
            item["title"] = saved["title"]
        if saved["waiting_reason"]:
            item["waiting_reason"] = saved["waiting_reason"]
        if error:
            item["error"] = error
        items.append(item)
    return {"items": items, "next_before": items[-1]["cursor"] if len(rows) > limit else None}
