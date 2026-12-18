"""Logical research dependencies, separate from material partition dependencies."""
from dataclasses import asdict
import json


def configuration(branch):
    value = asdict(branch)
    # Keep existing submissions replayable when the new optional fields are absent.
    if value.get("goal") is None:
        value.pop("goal", None)
    if not value.get("depends_on"):
        value.pop("depends_on", None)
    return value


def configurations(request):
    return [*request["branches"], *([request["integrator"]] if request.get("integrator") else [])]


def dependencies(request, branch):
    if branch["branch_id"] in request.get("branch_dependencies", {}):
        return list(request["branch_dependencies"][branch["branch_id"]])
    if "depends_on" in branch:
        return list(branch["depends_on"])
    if request.get("integrator", {}).get("branch_id") == branch["branch_id"]:
        return [item["branch_id"] for item in request["branches"]]
    return []


def validate(request):
    branches = configurations(request)
    by_id = {branch["branch_id"]: branch for branch in branches}
    if len(by_id) != len(branches):
        raise ValueError("branch_id must be unique within the task")
    for branch in branches:
        if "goal" in branch and (not isinstance(branch["goal"], str) or not branch["goal"].strip()):
            raise ValueError("A branch goal must be nonempty text")
        parents = branch.get("depends_on", ())
        if isinstance(parents, str) or any(not isinstance(item, str) or item not in by_id for item in parents):
            raise ValueError("depends_on must identify branches in the same task")
        if len(set(parents)) != len(parents):
            raise ValueError("depends_on must not repeat a branch")
    remaining = {ident: set(dependencies(request, branch)) for ident, branch in by_id.items()}
    while remaining:
        ready = {ident for ident, parents in remaining.items() if not parents}
        if not ready:
            raise ValueError("Research branch dependencies must be acyclic")
        remaining = {ident: parents - ready for ident, parents in remaining.items() if ident not in ready}


def input_recipients(request, branch_id):
    """Corrections follow declared dependencies, never unrelated branches."""
    if branch_id is None:
        return [branch["branch_id"] for branch in configurations(request)]
    branches = configurations(request)
    if branch_id not in {branch["branch_id"] for branch in branches}:
        raise KeyError(branch_id)
    selected = {branch_id}
    while True:
        downstream = {branch["branch_id"] for branch in branches
                      if selected.intersection(dependencies(request, branch))}
        if downstream <= selected:
            return [branch["branch_id"] for branch in branches if branch["branch_id"] in selected]
        selected.update(downstream)


def input_sources(request, branch_id):
    by_id = {branch["branch_id"]: branch for branch in configurations(request)}
    selected, pending = set(), [branch_id]
    while pending:
        ident = pending.pop()
        if ident not in selected:
            selected.add(ident)
            pending.extend(dependencies(request, by_id[ident]))
    return selected


def retained_inputs(db, task_id, request, branch_id):
    ancestors = input_sources(request, branch_id)
    messages = {}
    for row in db.execute("SELECT message,branch_id FROM ttcs_inputs WHERE task_id=:task ORDER BY seq",
                          {"task": task_id}):
        if row["branch_id"] is None or row["branch_id"] in ancestors:
            message = json.loads(row["message"])
            messages[message["message_id"]] = message
    return list(messages.values())


def goal_blocks(request, branch):
    if not branch.get("goal"):
        return [{"type": "text", "text": request["goal"]}]
    return [{"type": "text", "text": "Original delegated task:\n" + request["goal"]},
            {"type": "text", "text": "This contribution's task:\n" + branch["goal"]}]
