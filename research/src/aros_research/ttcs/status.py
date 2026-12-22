"""Transient status inputs from durable TTCS records, without their content."""
import json

from aros_research.loop_compat import metadata

from aros_research.storage.sql import json_bool, json_int, json_text
from ._runs import TERMINAL, binding_status, pending_binding
from .run_projection import uncreated_projection
from .results import trace_ref


def _entries(dialect, column, *keys, array=False):
    if dialect == "postgresql":
        # json_each retains the record's branch order; jsonb_each reorders keys.
        kind = "jsonb" if array else "json"
        field = f"CAST({column} AS {kind})" + (" #> '{" + ",".join(keys) + "}'" if keys else "")
        return f"{kind}_{'array_elements' if array else 'each'}({field})"
    return f"json_each({column},'${''.join('.' + key for key in keys)}')"


def request_identity(db, task_id):
    fields = ",".join(f"{json_text(db.dialect, 'request', key)} AS {key}" for key in ("goal", "scope", "parent"))
    integrator = json_text(db.dialect, "request", "integrator", "branch_id")
    row = db.execute(f"SELECT {fields},{integrator} AS integrator FROM ttcs_tasks WHERE task_id=:task",
                     {"task": task_id}).fetchone()
    if row is None:
        raise KeyError(task_id)
    branches = db.execute(f"""SELECT {json_text(db.dialect, 'b.value', 'branch_id')} AS branch_id,
        {json_text(db.dialect, 'b.value', 'role')} AS role FROM ttcs_tasks t,
        {_entries(db.dialect, 't.request', 'branches', array=True)} b WHERE t.task_id=:task""",
        {"task": task_id}).fetchall()
    return {"goal": row["goal"], "scope": json.loads(row["scope"]), "parent": metadata(json.loads(row["parent"])),
            "branches": [dict(branch) for branch in branches],
            "integrator": {"branch_id": row["integrator"], "role": "Integrator"} if row["integrator"] else None}


def material_progress(db, task_id):
    record = {"branches": {}, "input_versions": {}}
    for group, keys in (("branches", ("role", "control", "root", "error", "input_versions")),
                        ("input_versions", ("state", "error"))):
        selected = ",".join(f"{json_text(db.dialect, 'b.value', key)} AS {key}" for key in keys)
        for item in db.execute(f"""SELECT b.key,{selected} FROM ttcs_material_plans p,
            {_entries(db.dialect, 'p.record', group)} b WHERE p.task_id=:task""", {"task": task_id}):
            value = {key: item[key] for key in keys}
            if group == "branches":
                value["input_versions"] = json.loads(value["input_versions"] or "[]")
            record[group][item["key"]] = value
    return record


def task_status(outcomes):
    statuses = [item["status"] for item in outcomes]
    terminal = bool(statuses) and all(status in TERMINAL for status in statuses)
    if statuses and all(status == "completed" for status in statuses):
        return "completed", True
    if terminal:
        output = any(item.get("_has_output") or item.get("content") or item.get("assets")
                     or item.get("tool_results") or item.get("completed_parts") for item in outcomes)
        return ("partial" if output else "cancelled" if all(s == "cancelled" for s in statuses) else "failed"), True
    if "cancelling" in statuses:
        return "cancelling", False
    if any(status in {"running", "ready", "pending"} for status in statuses):
        return "running", False
    return ("paused" if all(status in TERMINAL | {"paused"} for status in statuses) else "waiting"), False


def pending_status(plan, progress, children):
    record = plan["record"]
    input_error = next((record["input_versions"][version]["error"]
        for version in progress.get("input_versions", [])
        if record["input_versions"][version]["state"] == "failed"), None)
    status = "pending"
    if plan["control"] == "cancel" or progress["control"] == "cancel":
        status = "cancelled" if all(c["status"] in TERMINAL for c in children) else "cancelling"
    elif plan["state"] == "failed" or progress.get("error") or input_error:
        status = "failed" if all(c["status"] in TERMINAL for c in children) else "running"
    elif plan["control"] == "pause" or progress["control"] == "pause":
        status = "paused"
    elif any(child["status"] in {"failed", "cancelled"} for child in children):
        status = "failed" if all(c["status"] in TERMINAL for c in children) else "running"
    elif children and not all(child["status"] == "completed" for child in children):
        status, _ = task_status(children)
    return status, progress.get("error") or input_error or plan["error"]


def unfinished_material_branches(db, task_id, plan, *, previous=None):
    actual, children = {}, {}
    for row in db.execute(f"""SELECT u.branch_id,u.unit_id,{binding_status(db.dialect, control='r.control_data')} AS status
            FROM auxiliary_runs r JOIN ttcs_work_units u ON u.task_id=:task AND u.unit_id=r.branch_id
            WHERE r.owner=:owner""", {"task": task_id, "owner": "ttcs:" + task_id}):
        actual[row["unit_id"]] = row["status"]
        children.setdefault(row["branch_id"], []).append(row)

    def count(view):
        occupied = 0
        for ident, progress in view["record"]["branches"].items():
            if progress["root"] in actual:
                status = actual[progress["root"]]
            else:
                status, _ = pending_status(view, progress, children.get(ident, []))
            occupied += status not in TERMINAL
        return occupied

    return count(plan) - (count(previous) if previous else 0)


def session_occupancy(db, request):
    session = request["parent"]["session_id"]
    active = db.execute(f"""WITH open_work AS (
        SELECT substr(owner,length('ttcs:')+1) AS task_id FROM auxiliary_runs
        WHERE owner LIKE 'ttcs:%' AND {pending_binding(db.dialect)}
            AND COALESCE({binding_status(db.dialect)},'pending') NOT IN ('completed','failed','cancelled')
        UNION ALL SELECT task_id FROM ttcs_integrations i WHERE state='pending'
            AND NOT EXISTS(SELECT 1 FROM ttcs_material_plans p WHERE p.task_id=i.task_id)
        UNION ALL SELECT task_id FROM ttcs_material_plans WHERE control!='cancel' AND state IN ('preparing','ready','waiting')
        )
        SELECT t.task_id,p.state,p.control,p.error,w.direct
        FROM (SELECT task_id,count(*) AS direct FROM open_work GROUP BY task_id) w
        JOIN ttcs_tasks t ON t.task_id=w.task_id
        LEFT JOIN ttcs_material_plans p ON p.task_id=t.task_id
        WHERE {json_text(db.dialect, 't.request', 'parent', 'session_id')}=:session
          AND {json_text(db.dialect, 't.request', 'scope', 'user_id')}=:user_id
          AND {json_text(db.dialect, 't.request', 'scope', 'workspace_id')}=:workspace_id""",
        {"session": session, "user_id": request["scope"]["user_id"], "workspace_id": request["scope"]["workspace_id"]})
    occupied = 0
    for row in active:
        if row["state"] is None:
            occupied += row["direct"]
        else:
            plan = {**row, "record": material_progress(db, row["task_id"])}
            occupied += unfinished_material_branches(db, row["task_id"], plan)
    return occupied


def material_plan(db, task_id):
    fields = ",".join(f"{json_text(db.dialect, 't.request', key)} AS {key}"
                      for key in ("goal", "scope", "parent", "scaling_directory"))
    prepared = json_bool(db.dialect, "p.record", "prepared")
    integration = json_text(db.dialect, "p.record", "integration_id")
    has_integration = ("CAST(p.record AS jsonb) ? 'integration_id'" if db.dialect == "postgresql"
                       else "json_type(p.record,'$.integration_id') IS NOT NULL")
    row = db.execute(f"""SELECT p.state,p.control,p.error,t.rowid AS task_sequence,{fields},
        {prepared} AS prepared,{integration} AS integration_id,{has_integration} AS has_integration
        FROM ttcs_material_plans p JOIN ttcs_tasks t USING(task_id) WHERE p.task_id=:task""",
        {"task": task_id}).fetchone()
    if row is None:
        return None
    record = material_progress(db, task_id)
    record["prepared"] = bool(row["prepared"])
    if row["has_integration"]:
        record["integration_id"] = row["integration_id"]
    request = {"goal": row["goal"], "scope": json.loads(row["scope"]), "parent": metadata(json.loads(row["parent"]))}
    if row["scaling_directory"]:
        request["scaling_directory"] = row["scaling_directory"]
    return {"state": row["state"], "control": row["control"], "error": row["error"],
            "task_sequence": row["task_sequence"], "request": request, "record": record}


def run_states(db, task_id, *, material=False, summary=True):
    dialect = db.dialect
    if summary:
        content = json_bool(dialect, 'r.control_data', 'snapshot', 'has_content')
        assets = json_bool(dialect, 'r.control_data', 'snapshot', 'has_assets')
        tools = json_bool(dialect, 'r.control_data', 'observations', 'has_assets' if material else 'has_tools')
        extra = f"CASE WHEN {content} OR {assets} OR {tools} THEN 1 ELSE 0 END AS has_output"
    else:
        used = json_bool(dialect, 'r.control_data', 'observations', 'has_usage')
        observed = json_text(dialect, 'r.control_data', 'observations', 'usage')
        final = json_text(dialect, 'r.control_data', 'snapshot', 'result_usage')
        extra = f"CASE WHEN {used} THEN {observed} ELSE {final} END AS usage"
    join = "JOIN ttcs_work_units u ON u.task_id=:task AND u.unit_id=r.branch_id" if material else ""
    unit = "u.branch_id AS logical_branch_id,u.stage," if material else ""
    order = "u.level,u.position,u.unit_id" if material else "r.rowid"
    fields = (f"{binding_status(dialect, control='r.control_data')} AS status,"
              f"{json_text(dialect, 'r.control_data', 'snapshot', 'waiting_reason')} AS waiting_reason")
    rows = db.execute(f"""SELECT r.run_id,r.branch_id,r.cursor,{unit}{fields},
        {json_int(dialect, 'r.control_data', 'snapshot', 'revision')} AS revision,
        {json_int(dialect, 'r.control_data', 'snapshot', 'last_event_seq')} AS last_event_seq,
        {uncreated_projection(dialect, control='r.control_data')} AS not_created,
        {extra} FROM auxiliary_runs r {join}
        WHERE r.owner=:owner ORDER BY {order}""", {"task": task_id, "owner": "ttcs:" + task_id}).fetchall()
    return [{"branch_id": row["branch_id"],
             **({"logical_branch_id": row["logical_branch_id"], "stage": row["stage"]} if material else {}),
             "run_id": None if row["not_created"] else row["run_id"],
             **({"planned_run_id": row["run_id"], "native_created": False} if row["not_created"] else {}),
             "status": row["status"] or "pending",
             "revision": row["revision"] or 0, "event_cursor": row["cursor"], "waiting_reason": row["waiting_reason"],
             "events_complete": bool(row["not_created"]) or row["last_event_seq"] is not None and row["cursor"] >= row["last_event_seq"],
             **({"partial": row["status"] != "completed", "_has_output": bool(row["has_output"]), "usage": {}}
                if summary else {"usage": json.loads(row["usage"] or "{}")})} for row in rows]


def project_status(value):
    """Keep existing branch/Run identities, including never-created attempts."""
    def outcome(item):
        fields = ("branch_id", "logical_branch_id", "role", "stage", "run_id", "planned_run_id", "native_created",
                  "status", "revision", "event_cursor", "events_complete", "waiting_reason", "partial",
                  "completed_parts", "work_units")
        return {**{key: item[key] for key in fields if key in item},
                "partial": item.get("partial", item["status"] != "completed"),
                "trace_ref": trace_ref(value["task_id"], item)}

    result = {key: value[key] for key in ("task_id", "goal", "scope", "parent", "status", "terminal")}
    result.update(branches=[outcome(item) for item in value["branches"]],
                  integration=outcome(value["integration"]) if value.get("integration") else None,
                  runs=[outcome(item) for item in value["runs"]])
    outcomes = [*result["branches"], *result["runs"], *([result["integration"]] if result["integration"] else [])]
    return {**result, "partial": result["status"] != "completed",
            "events_complete": all(item["events_complete"] for item in outcomes)}
