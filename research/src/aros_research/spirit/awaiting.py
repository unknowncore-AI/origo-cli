"""Resume the same Main tool call when an observed condition changes."""
import json
import math
import time

from aros_research.client import HarnessError
from aros_research.core.store import encode, now
from aros_research.core.run_identity import registered

TOOL_DESCRIPTION = (
    " wait_for checkpoints this conversation until all supplied conditions hold: a finished Step "
    "(step_id or ordinal), terminal run_ids/task_ids, loop_status, or not_before (Unix seconds). "
    "A model blocker, branch finding or repeated-call notice for selected work can return control before completion. "
    "Independent Core work continues during ordinary Spirit observation. A Step handoff waits "
    "for its decision before the next Core starts; no model calls are made to poll. "
    "New human input returns control to this Main. Do independent work first, then wait_for alone."
)
TOOL_PROPERTIES = {"condition": {"type": "object", "minProperties": 1, "additionalProperties": False,
    "properties": {
        "step_id": {"oneOf": [{"type": "string", "minLength": 1}, {"type": "integer", "minimum": 1}]},
        "run_ids": {"type": "array", "minItems": 1, "items": {"type": "string", "minLength": 1}},
        "task_ids": {"type": "array", "minItems": 1,
                     "description": "Knowledge or parallel task identifiers, or execution IDs returned by shell/job.",
                     "items": {"type": "string", "minLength": 1}},
        "not_before": {"type": "number", "minimum": 0},
        "loop_status": {"type": "string", "enum": ["idle", "active", "completed", "budget_exhausted", "cancelled", "paused"]},
    }}}
RUN_TERMINAL = {"completed", "cancelled", "failed"}
TASK_TERMINAL = RUN_TERMINAL | {"timed_out"}


def _condition(value):
    properties = TOOL_PROPERTIES["condition"]["properties"]
    if not isinstance(value, dict) or not value or set(value) - properties.keys():
        raise ValueError("Supply Step, Run, task, loop or time conditions")
    step = value.get("step_id")
    if "step_id" in value and not ((type(step) is int and step > 0) or (isinstance(step, str) and step.strip())):
        raise ValueError("step_id is a saved Step id or positive ordinal")
    for key in ("run_ids", "task_ids"):
        if key in value and (not isinstance(value[key], list) or not value[key]
                or any(not isinstance(item, str) or not item.strip() for item in value[key])):
            raise ValueError(f"{key} needs existing identifiers")
    due = value.get("not_before", 0)
    if type(due) not in (int, float) or not math.isfinite(due) or due < 0:
        raise ValueError("not_before is a nonnegative Unix timestamp")
    if "loop_status" in value and value["loop_status"] not in properties["loop_status"]["enum"]:
        raise ValueError("Use a current loop_status")
    return value


def _loop(service, session_id):
    session = service.store.require("research_sessions", session_id)
    if session["cancelled"]:
        return "cancelled"
    if session["paused"]:
        return "paused"
    row = service.store.one("SELECT status FROM research_loops WHERE id=:id", {"id": session["current_loop"]})
    return row["status"] if row else "idle"


def _step(service, session_id, step):
    column = "ordinal" if type(step) is int else "id"
    row = service.store.one(f"SELECT id,ordinal,status FROM research_steps WHERE session_id=:session AND {column}=:step",
                            {"session": session_id, "step": step})
    if row is None and isinstance(step, str):
        raise ValueError("Unknown Step id; a future Step is selected by its ordinal")
    return row


def _support_tasks(service, session_id, identifiers):
    from aros_research.loop_work import coordinate
    from aros_research.storage.sql import json_text

    with coordinate(service, session_id):
        works = {}
        for identifier in dict.fromkeys(identifiers):
            rows = service.store.all("""SELECT id,kind,task_id FROM research_support_work
                WHERE session_id=:session AND task_id=:task""", {"session": session_id, "task": identifier})
            if len(rows) > 1:
                raise ValueError("Task identifier is ambiguous; use its native Run identifier")
            if rows:
                works[identifier] = rows[0]
        if not works:
            return {}
        if service.support_work is None:
            raise ValueError("Registered task observations are unavailable")
        state = service.support_work(service, session_id, None, task_ids=list(works))
        pending = {item["id"]: item for item in state["pending"]}
        completed = {}
        status = json_text(service.db.dialect, "result", "status")
        for identifier in state["current_results"]:
            row = service.store.one(f"SELECT work_id,{status} AS status FROM research_support_results WHERE id=:id",
                                    {"id": identifier})
            if row is None:
                raise RuntimeError("Task owner returned an unavailable result")
            completed[row["work_id"]] = row["status"]
        observed = {}
        for identifier, work in works.items():
            ready = work["id"] in completed
            current = pending.get(work["id"], {})
            status = completed[work["id"]] if ready else current.get("status")
            if status is None:
                raise RuntimeError("Task owner returned no observation")
            if status == "missing":
                raise ValueError("The registered task is no longer available; select existing work")
            observed[identifier] = ({"id": identifier, "kind": work["kind"], "status": status,
                                    **({"blocked": current["blocked"]} if current.get("blocked") else {})}, ready)
        return observed


def _observe(service, session_id, condition, run):
    observed = {"time": time.time(), "loop_status": _loop(service, session_id)}
    satisfied = observed["time"] >= condition.get("not_before", 0)
    if "loop_status" in condition:
        satisfied &= observed["loop_status"] == condition["loop_status"]
    dependency = run
    if run["kind"] == "branch":
        branch = service.store.one("SELECT source_run_id FROM research_branches WHERE run_id=:run", {"run": run["id"]})
        if branch:
            # A correction's technical parent is not the Main held by this branch.
            dependency = service.store.require("research_runs", branch["source_run_id"])
    from .boundary import _review
    handoff = _review(service, dependency["id"]) if dependency["kind"] == "spirit" else None
    owns_route = dependency["kind"] == "core" or bool(handoff and handoff.get("routing"))
    if (owns_route and "loop_status" in condition
            and observed["loop_status"] != condition["loop_status"]):
        raise ValueError("Finish this research handoff before waiting for the Loop to advance")
    if "step_id" in condition:
        step = _step(service, session_id, condition["step_id"])
        observed["step"] = step
        finished = step is not None and step["status"] in {"committed", "cancelled", "needs_attention"}
        if not finished and owns_route:
            raise ValueError("Finish this research handoff before waiting for this or a later Step")
        satisfied &= finished
    scope = json.loads(service.store.require("research_sessions", session_id)["scope"])
    support = _support_tasks(service, session_id, condition["task_ids"]) if "task_ids" in condition else {}
    for key in ("run_ids", "task_ids"):
        if key not in condition:
            continue
        observed[key] = []
        for identifier in condition[key]:
            if key == "task_ids" and identifier in support:
                item, ready = support[identifier]
                observed[key].append(item)
                if item.get("blocked"):
                    observed.setdefault("blocked", []).extend(item["blocked"])
                satisfied &= ready
                continue
            try:
                item = service.gateway.get(identifier) if key == "run_ids" else service.gateway.execution(identifier)
                origin = item if key == "run_ids" else service.gateway.get(item["run_id"]) if item.get("run_id") else None
            except HarnessError as error:
                if ((error.status == 400 and error.error.get("code") == "invalid_request")
                        or (error.status == 404 and error.error.get("code") == "not_found")):
                    raise ValueError(f"Use an existing {key} identifier: {identifier}. {error}") from error
                raise
            if origin is None or (origin["spec"]["scope"] != scope
                    and not registered(service, session_id, origin["spec"])):
                raise ValueError("Wait for work in this research scope")
            if key == "run_ids" and identifier in {run["id"], dependency["id"]}:
                raise ValueError("A Run cannot wait for its own completion")
            if item["status"] == "unknown":
                raise ValueError(f"The execution state of {identifier} is unknown; inspect its saved receipt")
            observed[key].append({"id": identifier, "status": item["status"]})
            if key == "run_ids":
                from ..support_results import model_blocker
                blocker = model_blocker(item)
                if blocker is not None:
                    observed.setdefault("blocked", []).append(blocker)
                elif (item["status"] == "waiting" and item.get("waiting_reason") == "external_tools"
                      and service.support_work is not None):
                    nested = service.support_work(service, session_id, None, run_snapshots=[item])
                    if nested.get("blocked"):
                        observed.setdefault("blocked", []).extend(nested["blocked"])
            satisfied &= item["status"] in (RUN_TERMINAL if key == "run_ids" else TASK_TERMINAL)
    return bool(satisfied), observed


def _human_inputs(service, run, tool_call_id, after, native):
    from aros_research.storage.sql import json_text
    call_index = next((i for i, message in enumerate(native)
        if any(call["tool_call_id"] == tool_call_id for call in message.get("tool_calls", []))), len(native))
    # Inputs can arrive after the model issued wait_for but before its durable
    # wait row exists. Their applied native position preserves that ordering.
    identifiers = set()
    suffix = ":" + run["id"]
    for message in native[call_index + 1:]:
        if message.get("role") == "user":
            identifier = message["message_id"]
            identifiers.add(identifier.removesuffix(suffix))
    params = {"session": run["session_id"], "actor": run["actor"],
              "run": run["id"], "prefix": "input:" + run["id"] + ":"}
    params.update({f"input{index}": identifier for index, identifier in enumerate(sorted(identifiers))})
    unread = " OR m.id IN (" + ",".join(":" + key for key in params if key.startswith("input")) + ")" if identifiers else ""
    input_id = json_text(service.db.dialect, "o.payload", "message_id")
    humans = service.store.all(f"""SELECT m.id,m.seq,{input_id} AS input_id FROM research_messages m
        LEFT JOIN research_outbox o ON o.run_id=:run AND o.operation='input' AND o.command_id=:prefix || m.id
        WHERE m.session_id=:session AND m.actor='human' AND m.kind!='mode_revision'
        AND (m.recipient IS NULL OR m.recipient=:actor)
        AND (o.command_id IS NOT NULL{unread}) ORDER BY m.seq""", params)
    from .continuity import organized_inputs
    visible = {message["message_id"] for message in native[:call_index] if message.get("role") == "user"}
    visible |= organized_inputs(service, run["id"], native[:call_index])
    # Harness queues live input until the pending tool group has its results.
    # An accepted input receipt alone cannot establish that this model read it.
    # Only input routed to this Main interrupts its wait; Session history is
    # inherited separately at the next research/context boundary.
    selected = [human["id"] for human in humans if human["seq"] > after or human["id"] in identifiers
                or (human["input_id"] and human["input_id"] not in visible and human["id"] not in visible)]
    if not selected:
        return []
    params = {f"message{index}": identifier for index, identifier in enumerate(selected)}
    return service.store.all("SELECT id,kind,content,sources FROM research_messages WHERE id IN ("
                             + ",".join(":" + key for key in params) + ") ORDER BY seq", params)


def _pending_notice(service, run_id, condition):
    """Let Main read an already queued notice about the work it is waiting on."""
    from aros_research.support_results import FINAL_RECEIPT
    tasks, runs = condition.get("task_ids", ()), condition.get("run_ids", ())
    if not tasks and not runs:
        return False
    rows = service.store.all(f"""SELECT w.task_id,r.result FROM research_support_results r
        JOIN research_support_work w ON w.id=r.work_id
        WHERE r.target_run_id=:run AND r.observed_at IS NULL AND r.delivered_at IS NOT NULL
        AND NOT ({FINAL_RECEIPT})""", {"run": run_id})
    return any(row["task_id"] in tasks or json.loads(row["result"])["run_id"] in runs for row in rows)


def handle_wait(service, session_id, arguments, *, actor, run_id, tool_call_id):
    from .communication import MAIN_ACTORS, tool_result
    condition = _condition(arguments.get("condition"))
    run = service.store.require("research_runs", run_id)
    if actor not in MAIN_ACTORS or run["session_id"] != session_id or run["actor"] != actor:
        raise ValueError("Use the current Main and Session")
    identifier = f"wait:{run_id}:{tool_call_id}"
    saved = service.store.one("SELECT * FROM research_waits WHERE id=:id", {"id": identifier})
    if saved and saved["condition"] != encode(condition):
        raise ValueError("The tool call already names different wait conditions")
    if saved and saved["result"]:
        return {"status": "completed", "result": tool_result(tool_call_id, json.loads(saved["result"]))}
    initial_human_seq = service.db.execute(
        """SELECT COALESCE(MAX(seq),0) FROM research_messages WHERE session_id=:session AND actor='human'
        AND kind!='mode_revision' AND (recipient IS NULL OR recipient=:actor)""", {"session": session_id, "actor": actor}).fetchone()[0]
    after = saved["human_seq"] if saved else initial_human_seq
    native = json.loads(run["snapshot"] or "{}").get("messages", [])
    if _human_inputs(service, run, tool_call_id, after, native):
        satisfied = False
        observed = {"time": time.time(), "loop_status": _loop(service, session_id)}
    else:
        satisfied, observed = _observe(service, session_id, condition, run)
    with service.store.transaction(session_id):
        saved = service.store.one("SELECT * FROM research_waits WHERE id=:id", {"id": identifier})
        if saved and saved["condition"] != encode(condition):
            raise ValueError("The tool call already names different wait conditions")
        if saved is None:
            service.db.execute("""INSERT INTO research_waits
                (id,session_id,run_id,tool_call_id,condition,human_seq,initial_loop_status,status,created_at)
                VALUES(:id,:session,:run,:call,:condition,:human,:loop,'waiting',:created)""",
                {"id": identifier, "session": session_id, "run": run_id, "call": tool_call_id,
                 "condition": encode(condition), "human": initial_human_seq, "loop": observed["loop_status"], "created": now()})
            saved = service.store.require("research_waits", identifier)
            service.store.event(session_id, "wait_started", {"run_id": run_id, "tool_call_id": tool_call_id, "condition": condition})
        if saved["result"]:
            return {"status": "completed", "result": tool_result(tool_call_id, json.loads(saved["result"]))}
        humans = _human_inputs(service, run, tool_call_id, saved["human_seq"], native)
        status = ("human_input" if humans else "ready" if satisfied else
                  "dependency_blocked" if observed.get("blocked") else None)
        if status is None and _pending_notice(service, run_id, condition):
            status = "support_update"
        if (status is None and observed["loop_status"] in {"completed", "cancelled", "budget_exhausted"}
                and observed["loop_status"] != saved["initial_loop_status"]):
            status = "research_stopped"
        if status is None:
            return {"status": "waiting_for_condition", "wait_id": identifier}
        result = {"status": status, "condition": condition, "observed": observed}
        if status == "human_input":
            from ..core.decisions import annotate
            annotate(service, session_id, humans, for_model=True)
            for human in humans:
                human.pop("kind")
                human["content"] = json.loads(human["content"])
                sources = json.loads(human.pop("sources"))
                if sources:
                    human["sources"] = sources
            result["human_messages"] = humans
            result["human_message"] = humans[-1]
        service.db.execute("UPDATE research_waits SET status=:status,result=:result,resolved_at=:time WHERE id=:id",
                           {"status": status, "result": encode(result), "time": now(), "id": identifier})
        service.store.event(session_id, "wait_resolved", {"run_id": run_id, "tool_call_id": tool_call_id, "status": status})
    return {"status": "completed", "result": tool_result(tool_call_id, result)}
