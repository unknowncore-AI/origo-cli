"""Scaling reads follow the saved assignment, independent of the caller's tool arguments."""
import json

from aros_research.storage.sql import json_text
from ._runs import transaction
from .branches import input_sources
from .results import report_origin


def _assigned_run(db, task_id, branch_id, run_id):
    # A partition and its synthesis have distinct native Runs but one logical owner.
    keys = ("branches", "branch_dependencies", "integrator")
    fields = ",".join(f"{json_text(db.dialect, 't.request', key)} AS {key}" for key in keys)
    row = db.execute(f"""SELECT COALESCE(u.branch_id,r.branch_id) AS target,{fields}
        FROM ttcs_tasks t JOIN auxiliary_runs r ON r.owner='ttcs:' || t.task_id
        LEFT JOIN ttcs_work_units u ON u.task_id=t.task_id AND u.unit_id=r.branch_id
        WHERE t.task_id=:task AND r.run_id=:run""", {"task": task_id, "run": run_id}).fetchone()
    if row is None:
        return False
    request = {key: json.loads(row[key]) for key in keys if row[key]}
    return row["target"] in input_sources(request, branch_id)


def _supplied(ref, args):
    if ref.get("task_id") != args["task_id"]:
        return False
    if args.get("run_id"):
        return (ref.get("kind") == "ttcs_run" and ref.get("run_id") == args["run_id"]
                and all(key not in ref or ref[key] == args.get(key) for key in ("revision", "event_cursor")))
    return ref.get("kind") == "ttcs_material" and ref.get("source_id") == args["source_id"]


def _unassigned_sources(db, task_id, branch_id):
    # Original sources are shared. Only the plan binds later sources to a version.
    # An authored reference can itself include an unrelated input_version field.
    row = db.execute(f"""SELECT {json_text(db.dialect, 'record', 'branches')} AS branches,
        {json_text(db.dialect, 'record', 'input_versions')} AS versions
        FROM ttcs_material_plans WHERE task_id=:task""", {"task": task_id}).fetchone()
    assigned = set(json.loads(row["branches"])[branch_id].get("input_versions", []))
    return {source for version, batch in json.loads(row["versions"] or "{}").items()
            if version not in assigned for source in batch["sources"]}


def check_branch_read(path, spec, args):
    domain = spec["domain"]
    if domain["kind"] != "research_task" or not domain["id"].startswith("ttcs:"):
        return
    task_id, branch_id = report_origin(path, spec)
    local = task_id == args["task_id"]
    with transaction(path) as db:
        if local and args.get("run_id") and _assigned_run(db, task_id, branch_id, args["run_id"]):
            return

        # Most pages name the branch's frozen source directly. Use its primary key
        # before looking for a reference that Main supplied through another source.
        unassigned = None
        if local and args.get("source_id") and db.execute(
                "SELECT 1 FROM ttcs_material_sources WHERE task_id=:task AND source_id=:source",
                {"task": task_id, "source": args["source_id"]}).fetchone():
            unassigned = _unassigned_sources(db, task_id, branch_id)
            if args["source_id"] not in unassigned:
                return

        for row in db.execute(f"""SELECT source_id,reference FROM ttcs_material_sources
                WHERE task_id=:task AND {json_text(db.dialect, 'reference', 'task_id')}=:target""",
                {"task": task_id, "target": args["task_id"]}):
            if not _supplied(json.loads(row["reference"]), args):
                continue
            if unassigned is None:
                unassigned = _unassigned_sources(db, task_id, branch_id)
            if row["source_id"] not in unassigned:
                return
    raise ValueError("This Scaling branch can read only its own work and inputs assigned by Main")
