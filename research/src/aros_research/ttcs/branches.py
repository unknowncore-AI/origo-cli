"""Logical research dependencies, separate from material partition dependencies."""
from dataclasses import asdict
import json
import os

from ._runs import transaction
from .status import session_occupancy


def session_branch_limit():
    value = os.environ.get("AROS_TTCS_MAX_BRANCHES_PER_SESSION", "6").strip()
    if not value.isdecimal() or int(value) < 1:
        raise ValueError("AROS_TTCS_MAX_BRANCHES_PER_SESSION must be a positive integer")
    return int(value)


def admit_branches(db, request, requested):
    session = request["parent"].get("session_id")
    if not session or requested <= 0:
        return
    limit = session_branch_limit()
    occupied = session_occupancy(db, request)
    remaining = max(0, limit - occupied)
    if requested > remaining:
        raise ValueError(f"Scaling requested {requested} new branches. Only {remaining} of {limit} slots remain "
                         "in this Session. Request fewer branches or wait for existing work to finish.")


def submission_branches(path, spec, args):
    branches = args.get("branches")
    if branches is None:
        replicas = args.get("replicas", 1)
        if type(replicas) is not int or replicas < 1:
            raise ValueError("replicas must be a positive integer")
        roles = args.get("roles", ["Generator"])
        count = len(roles) * replicas
        branches = ({"branch_id": f"{index + 1}:{replica + 1}", "role": role}
                    for index, role in enumerate(roles) for replica in range(replicas))
    else:
        count = len(branches)
    count += int(bool(args.get("integrate")))
    # Reject impossible requests before expanding replicas. Feasible submissions
    # compete for the remaining slots in the same transaction that creates them.
    if count > session_branch_limit():
        with transaction(path) as db:
            admit_branches(db, {"scope": spec["scope"], "parent": spec["domain"]}, count)
    return branches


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
