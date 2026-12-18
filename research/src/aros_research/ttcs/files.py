"""Scaling work directories and readable contributions over retained native Runs."""
import json
from copy import deepcopy
from pathlib import PurePosixPath

from aros_research.workspace_layout import model_location
from ._runs import TERMINAL, digest, encode, transaction
from .branches import configurations, dependencies


def layout(directory, parent, write_scope):
    if directory is None:
        if write_scope is not None:
            raise ValueError("write_scope requires a Scaling directory")
        return {}
    path = PurePosixPath(directory)
    if (not parent.get("session_id") or path.is_absolute() or ".." in path.parts
            or path.name != "scaling" or "\\" in directory or str(path) != directory):
        raise ValueError("Scaling requires its owning Session's root-relative scaling directory")
    policy = {"roots": [directory]}
    if write_scope is not None and write_scope != policy:
        raise ValueError("Scaling write_scope must be its owning scaling directory")
    return {"scaling_directory": directory, "write_scope": policy}


def execution(request, sequence, branch):
    target = {"execution_target": deepcopy(request["execution_target"])} if "execution_target" in request else {}
    if not request.get("scaling_directory"):
        return target
    index = next(index for index, item in enumerate(configurations(request))
                 if item["branch_id"] == branch["branch_id"])
    directory = f"{request['scaling_directory']}/task-{sequence:06d}/branch-{index + 1:03d}"
    return {**target, "working_directory": directory, "write_scope": request["write_scope"]}


def working_context(request, directory):
    locations = {"working_directory": ".", "research_root": model_location(".", directory),
                 "source_working_directory": model_location(request.get("working_directory", "."), directory)}
    if request.get("scaling_directory"):
        locations["scaling_directory"] = model_location(request["scaling_directory"], directory)
    return ("Current contribution locations, relative to your execution directory. "
            "Use these ordinary paths unchanged with file tools, Shell and Python. "
            "Paths quoted in the original assignment use source_working_directory; "
            "your contribution and its working notes belong in your assigned working directory.\n"
            + json.dumps(locations, ensure_ascii=False))


def _create(gateway, path, text):
    try:
        gateway.write_text(path, text, expected_sha256="")
    except Exception as error:
        if getattr(error, "status", None) != 409:
            raise
        # Native records remain authoritative. A human's edit to a readable
        # projection must neither be overwritten nor prevent result delivery.


def prepare(gateway, request, spec, branch, *, inputs=()):
    if not request.get("scaling_directory"):
        return
    directory = spec["working_directory"]
    gateway.ensure_directory(directory)
    body = (f"# Scaling Contribution\n\n{branch.get('goal') or request['goal']}\n\n"
            f"## Original Task\n\n{request['goal']}\n\n"
            "## References\n\n```json\n" + json.dumps({
                "parent": request["parent"], "branch_id": branch["branch_id"],
                "depends_on": dependencies(request, branch),
                "research_root": model_location(".", directory), "working_directory": ".",
                "source_working_directory": model_location(request.get("working_directory", "."), directory),
                "context_files": request.get("context_files", []),
                "materials": [item["ref"] for item in request.get("materials", [])],
                **({"frozen_inputs": list(inputs)} if inputs else {}),
            }, ensure_ascii=False, indent=2) + "\n```\n")
    _create(gateway, directory + "/Task.md", body)


def observe(gateway, snapshot):
    if snapshot["status"] not in TERMINAL:
        return
    spec = snapshot["spec"]
    directory = spec["working_directory"] + "/runs/run-" + digest(spec["run_id"])[:12]
    result = snapshot.get("result") or {}
    content = result.get("content") or [block for message in snapshot.get("messages", [])
        if message["role"] == "assistant" for block in message.get("content", [])]
    if not content and not result.get("assets") and not snapshot.get("error"):
        return
    gateway.ensure_directory(directory)
    body = "\n\n".join(block["text"] for block in content if block.get("type") == "text")
    if body:
        _create(gateway, directory + "/Contribution.md", f"# {snapshot['status']}\n\n{body}\n")
    source = {"schema": "scaling-contribution.v1", "run_id": spec["run_id"],
              "domain": spec["domain"], "scope": spec["scope"], "status": snapshot["status"],
              "revision": snapshot["revision"], "events_ref": f"/v1/runs/{spec['run_id']}/events",
              "error": snapshot.get("error"), "assets": result.get("assets", [])}
    _create(gateway, directory + "/source.json", json.dumps(source, ensure_ascii=False, indent=2) + "\n")


def queue(service, task_id, snapshot):
    if snapshot["status"] not in TERMINAL:
        return
    run_id = snapshot["spec"]["run_id"]
    with transaction(service.path, write=True, owner=("ttcs-files", run_id)) as db:
        binding = db.execute("SELECT owner,branch_id FROM auxiliary_runs WHERE owner=:owner AND run_id=:run",
                             {"owner": "ttcs:" + task_id, "run": run_id}).fetchone()
        if binding is None:
            raise KeyError(run_id)
        db.execute("""INSERT INTO auxiliary_commands(command_id,owner,branch_id,operation,payload)
            VALUES(:id,:owner,:branch,'trace_export',:payload) ON CONFLICT(command_id) DO NOTHING""",
            {"id": "ttcs-files:" + run_id, "owner": binding["owner"], "branch": binding["branch_id"],
             "payload": encode({"run_id": run_id})})


def pending(service):
    with transaction(service.path) as db:
        return [row[0] for row in db.execute("""SELECT command_id FROM auxiliary_commands
            WHERE owner LIKE 'ttcs:%' AND operation='trace_export' AND delivered=0 ORDER BY ordinal""")]


def advance(service, command_id):
    """Export one readable contribution using the existing worker's retry key."""
    from ..database import local_path
    from ..storage.locks import operation_lock

    path = local_path(service.path)
    with operation_lock(service.path, path.with_name(path.name + ".files") / digest(command_id),
                        "ttcs-files", command_id) as check:
        with transaction(service.path) as db:
            command = db.execute("""SELECT c.payload,r.snapshot FROM auxiliary_commands c
                JOIN auxiliary_runs r USING(owner,branch_id) WHERE c.command_id=:id
                AND c.owner LIKE 'ttcs:%' AND c.operation='trace_export' AND c.delivered=0""",
                {"id": command_id}).fetchone()
        if command is None:
            return
        snapshot = json.loads(command["snapshot"]) if command["snapshot"] else None
        if snapshot is None or snapshot["status"] not in TERMINAL:
            return
        payload, failure = json.loads(command["payload"]), None
        check()
        try:
            observe(service.runs.gateway, snapshot)
        except Exception as error:
            payload["error"] = {"message": str(error)}
            if getattr(error, "status", None) is not None:
                payload["error"]["status"] = error.status
            failure = error
        else:
            payload.pop("error", None)
        check()
        with transaction(service.path, write=True, owner=("ttcs-files", snapshot["spec"]["run_id"])) as db:
            db.execute("UPDATE auxiliary_commands SET payload=:payload,delivered=:done WHERE command_id=:id",
                       {"id": command_id, "payload": encode(payload), "done": int(failure is None)})
        if failure is not None:
            raise failure
