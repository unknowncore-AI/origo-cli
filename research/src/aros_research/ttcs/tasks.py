"""Finite amendments to an existing Scaling task, without replaying old work."""
import json

from aros_research.loop_compat import metadata

from ._runs import Conflict, digest, encode, transaction
from .branches import admit_branches, configuration, configurations, dependencies, validate
from .workflow import MaterialWorkflow
from .status import unfinished_material_branches
from .materials import input_fields, restore_inputs, stage_inputs


def _load(db, task_id):
    row = db.execute("SELECT request FROM ttcs_tasks WHERE task_id=:task", {"task": task_id}).fetchone()
    if row is None:
        raise KeyError(task_id)
    request = metadata(json.loads(row["request"]))
    plan = db.execute("SELECT * FROM ttcs_material_plans WHERE task_id=:task", {"task": task_id}).fetchone()
    if plan is None:
        existing = db.execute("SELECT branch_id FROM auxiliary_runs WHERE owner=:owner", {"owner": "ttcs:" + task_id}).fetchall()
        MaterialWorkflow.initialize(db, task_id, request, existing)
        plan = db.execute("SELECT * FROM ttcs_material_plans WHERE task_id=:task", {"task": task_id}).fetchone()
    return request, plan, json.loads(plan["record"])


def _extend(db, task_id, request, plan, record, additions, command_id, feedback, fields, command):
    fingerprint = digest({"branches": additions, "feedback": feedback, **fields})
    changes = record.setdefault("changes", {})
    if command_id in changes:
        if changes[command_id] != fingerprint:
            raise Conflict("command_id identifies another task amendment")
        return
    if plan["control"] == "cancel":
        raise Conflict("A cancelled task cannot admit new research")
    request.setdefault("submission_hash", digest(request))
    existing_ids = {item["branch_id"] for item in configurations(request)}
    if any(item["branch_id"] in existing_ids for item in additions):
        raise Conflict("Follow-up branches need new identities; completed work is retained")
    integrator = request.get("integrator")
    new_integration = None
    if integrator and (record["branches"][integrator["branch_id"]]["frontier"] or fields or record.get("input_versions")):
        # Freeze the old integration's implicit dependencies before promotion.
        request.setdefault("branch_dependencies", {})[integrator["branch_id"]] = dependencies(request, integrator)
        request["branches"].append(integrator)
        new_integration = {**integrator, "branch_id": "integration-" + digest(command_id)[:16]}
        new_integration.pop("depends_on", None)
        request["integrator"] = new_integration
    request["branches"].extend(additions)
    validate(request)
    created = [*additions, *([new_integration] if new_integration else [])]
    state = "ready" if record["prepared"] else "preparing"
    requested = len(created)
    if plan["state"] == "failed":
        previous = {**plan, "record": record}
        requested += unfinished_material_branches(db, task_id, {**previous, "state": state}, previous=previous)
    admit_branches(db, request, requested)
    for branch in created:
        names = {tool["name"] for tool in branch["tools"]}
        if any(name not in names for name in branch["external_tools"]):
            raise ValueError("external_tools must be declared in tools")
        record["branches"][branch["branch_id"]] = {
            "role": branch["role"], "control": "resume", "frontier": [], "root": None, "level": 0, "error": None}
    version, manifest = stage_inputs(db, task_id, request, record, command_id, fields)
    by_id = {branch["branch_id"]: branch for branch in created}

    def bind(ident):
        progress = record["branches"][ident]
        if ident not in by_id or "input_versions" in progress:
            return progress.get("input_versions", [])
        inherited = [value for parent in dependencies(request, by_id[ident]) for value in bind(parent)]
        progress["input_versions"] = list(dict.fromkeys([*inherited, *([version] if version else [])]))
        return progress["input_versions"]

    for branch in created:
        bind(branch["branch_id"])
    record.setdefault("amendments", {})[command_id] = {"command": command, "inputs": manifest}
    record["integration_id"] = request.get("integrator", {}).get("branch_id")
    changes[command_id] = fingerprint
    if feedback:
        message = {"message_id": "scaling-feedback:" + digest([task_id, command_id]),
                   "role": "user", "content": [{"type": "text", "text": feedback}]}
        for branch in additions:
            db.execute("INSERT INTO ttcs_inputs(task_id,command_id,message,branch_id) VALUES(:task,:command,:message,:branch)",
                {"task": task_id, "command": encode(["extend", command_id, branch["branch_id"]]),
                 "message": encode(message), "branch": branch["branch_id"]})
    db.execute("UPDATE ttcs_tasks SET request=:request WHERE task_id=:task", {"task": task_id, "request": encode(request)})
    db.execute("UPDATE ttcs_material_plans SET record=:record,state=:state WHERE task_id=:task",
        {"task": task_id, "record": encode(record), "state": state})


def extend(service, task_id, *, branches, command_id, feedback, context=(), context_files=(), materials=()):
    if not command_id.strip() or not branches or not isinstance(feedback, str):
        raise ValueError("A follow-up needs a command_id, branches and textual feedback")
    if any(not branch.branch_id.strip() or branch.role not in {"Generator", "Verifier", "Reviewer"} for branch in branches):
        raise ValueError("Follow-ups require named Generator/Verifier/Reviewer contributions")
    additions = [configuration(branch) for branch in branches]
    fields = input_fields(context, context_files, materials)
    with service.branch_transaction(task_id) as db:
        request, plan, record = _load(db, task_id)
        _extend(db, task_id, request, plan, record, additions, command_id, feedback, fields,
                {"operation": "extend", "branches": additions, "feedback": feedback})
    return service.get(task_id)


def continue_task(service, task_id, *, command_id, text, branches, context=(), context_files=(), materials=()):
    if not isinstance(command_id, str) or not command_id.strip() or not isinstance(text, str) or not text.strip():
        raise ValueError("A continuation needs a command_id and nonempty text")
    if branches is not None and (not isinstance(branches, (list, tuple)) or not branches):
        raise ValueError("branches must be a nonempty list of contribution requests")
    fields = input_fields(context, context_files, materials)
    intent = digest({"text": text, "branches": branches, **fields})
    with service.branch_transaction(task_id) as db:
        request, plan, record = _load(db, task_id)
        continuations = record.setdefault("continuations", {})
        if command_id in continuations:
            if continuations[command_id] != intent:
                raise Conflict("command_id identifies another continuation")
        else:
            if command_id in record.get("changes", {}):
                raise Conflict("command_id identifies another task amendment")
            current = ([request["integrator"]["branch_id"]] if request.get("integrator")
                       else [branch["branch_id"] for branch in request["branches"]])
            # A pending integration will include the additions; use its existing
            # predecessors so the default continuation cannot introduce a loop.
            if (request.get("integrator") and not record["branches"][current[0]]["frontier"]
                    and not fields and not record.get("input_versions")):
                current = dependencies(request, request["integrator"])
            selected = branches if branches is not None else [{
                "branch_id": "followup-" + digest([task_id, command_id])[:16],
                "role": request["branches"][0]["role"]}]
            additions = []
            for branch in selected:
                if (not isinstance(branch, dict) or set(branch) - {"branch_id", "role", "goal", "depends_on"}
                        or not isinstance(branch.get("branch_id"), str) or not branch["branch_id"].strip()
                        or branch.get("role") not in {"Generator", "Verifier", "Reviewer"}):
                    raise ValueError("Each continuation branch needs branch_id, role and optional goal/depends_on")
                profile = next((item for item in request["branches"] if item["role"] == branch["role"]), None)
                if profile is None:
                    raise ValueError(f"No retained {branch['role']} profile; Main must delegate with an explicit role configuration")
                additions.append({**profile, **branch, "goal": branch.get("goal", text),
                                  "depends_on": branch.get("depends_on", current)})
            continuations[command_id] = intent
            _extend(db, task_id, request, plan, record, additions, command_id, text, fields,
                    {"operation": "continue", "text": text, "branches": branches})
    return service.get(task_id)


def read_amendment(service, task_id, command_id):
    with transaction(service.path) as db:
        row = db.execute("SELECT record FROM ttcs_material_plans WHERE task_id=:task", {"task": task_id}).fetchone()
        if row is None or command_id not in json.loads(row[0]).get("amendments", {}):
            raise KeyError(command_id)
        saved = json.loads(row[0])["amendments"][command_id]
        return {"command_id": command_id, **saved["command"], **restore_inputs(db, task_id, saved["inputs"])}
