"""Explicit input continues saved work or an unstarted request."""
from copy import deepcopy
import json

from ..context.compiler import branch_prefix
from ..context.measurement import needs_initial_refresh
from ..spirit.observations import project
from ..ttcs._runs import Conflict, NotReady
from ._storage import encoded, identity


def _budget(knowledge, snapshot):
    budget = deepcopy(snapshot["spec"].get("budget", {}))
    turns = budget.get("max_turns")
    if turns is not None:
        spent = snapshot.get("turn_count")
        if type(spent) is not int or spent < 0:
            raise NotReady("Final turn usage is unknown; the finite Run allowance cannot be renewed")
        budget["max_turns"] = turns - spent
        if budget["max_turns"] <= 0:
            raise NotReady("The existing Run turn allowance is exhausted; original work remains retained")
    tokens = budget.get("max_total_tokens")
    if tokens is not None:
        if knowledge.gateway is None:
            raise NotReady("Final token usage is required to continue a finite Run allowance")
        usage = knowledge.gateway.usage(snapshot["spec"]["run_id"])
        spent = usage.get("total_tokens")
        if type(spent) is not int or spent < 0:
            raise NotReady("Final token usage is unknown; the finite Run allowance cannot be renewed")
        budget["max_total_tokens"] = tokens - spent
        if budget["max_total_tokens"] <= 0:
            raise NotReady("The existing Run token allowance is exhausted; original work remains retained")
    return budget


def _replay(tasks, task_id, command_id, request):
    saved = tasks._command_event(task_id, command_id)
    if saved is None:
        return False
    if saved["kind"] != "continuation_requested" or json.loads(saved["payload_json"])["request"] != request:
        raise Conflict("Task command already has different content")
    return True


def retained_native(knowledge, snapshot, source_ref=None):
    """Retain a terminal Run's usable prefix, observations and remaining allowance."""
    source_run_id = snapshot["spec"]["run_id"]
    spec = deepcopy(snapshot["spec"])
    spec["budget"] = _budget(knowledge, snapshot)
    routes = [spec["model"], *spec.get("fallback_models", [])]
    index = snapshot.get("model_index", 0)
    spec.update(model=routes[index], fallback_models=routes[index + 1:])
    messages, boundary = branch_prefix(snapshot)
    tail = snapshot.get("messages", [])[boundary:]
    tail_users = [deepcopy(item) for item in tail if item.get("role") == "user"]
    unfinished = project({"run_id": source_run_id, "revision": snapshot["revision"],
                          "messages": [item for item in tail if item.get("role") != "user"]})
    context = {"source_run_id": source_run_id, "source_scope": spec["scope"], "source_native_created": True,
               "source_revision": snapshot["revision"], "unfinished_observations": unfinished.get("messages", [])}
    if source_ref is not None:
        context["source_result_ref"] = source_ref
    if snapshot.get("result") and not any(item.get("role") == "assistant" and item.get("content") == snapshot["result"].get("content") for item in messages):
        context["previous_result"] = project({"run_id": source_run_id, "revision": snapshot["revision"],
                                              "result": snapshot["result"]}).get("result")
    return spec, messages, tail_users, context


def retained_preparation(source, source_ref):
    spec = deepcopy(source["spec"])
    context = {"source_run_id": source["run_id"], "source_result_ref": source_ref,
               "source_scope": spec["scope"], "source_native_created": False}
    return spec, deepcopy(spec.get("messages", [])), [], context


def append_context(spec, messages, inputs, context, message, successor, introduction):
    present = {item["message_id"]: item for item in messages}
    for item in inputs:
        previous = present.get(item["message_id"])
        if previous is not None:
            if previous != item:
                raise Conflict("Continuation input message_id already has different content")
            continue
        messages.append(item)
        present[item["message_id"]] = item
    messages.append({"message_id": successor + ":source", "role": "user", "content": [{"type": "text", "text":
        introduction + encoded(context)}]})
    previous = present.get(message["message_id"])
    if previous is None:
        messages.append(deepcopy(message))
    elif previous != message:
        raise Conflict("Continuation input message_id already has different content")
    spec.update(run_id=successor, messages=messages)
    return spec


def prepare(tasks, task_id, message, *, scope, command_id, source_run_id, session_id):
    from .tasks import now
    tasks._validate_message(message)
    if not isinstance(command_id, str) or not command_id.strip() or not isinstance(source_run_id, str) or not source_run_id:
        raise ValueError("Continuation requires command_id and source_run_id")
    row = tasks._row(task_id, scope, session_id)
    request = {"source_run_id": source_run_id, "message": deepcopy(message)}
    if _replay(tasks, task_id, command_id, request):
        return tasks.get(task_id, scope=scope, session_id=session_id)
    source = tasks.knowledge.get_task(row["current_task_id"])
    if source["run_id"] != source_run_id:
        raise Conflict("Continuation source is no longer this task's current Run")
    saved = json.loads(row["result_json"]) if row["result_json"] else {}
    uncreated = saved.get("native_created") is False
    source_ref = saved.get("result_ref") if uncreated else source["result_ref"]
    if not saved or not source_ref:
        raise NotReady("Continue requires a saved terminal result; active and paused Runs use input/control")
    if uncreated:
        spec, messages, tail_users, context = retained_preparation(source, source_ref)
        introduction = "Continue the saved task request and retained inputs. The planned source Run did not start.\n"
    else:
        outcome = tasks.db.execute("SELECT outcome_json FROM knowledge_tasks WHERE task_id=:task",
                                   {"task": row["current_task_id"]}).fetchone()
        snapshot = json.loads(outcome[0])
        spec, messages, tail_users, context = retained_native(tasks.knowledge, snapshot, source_ref)
        introduction = "Continue this task from its saved work and new input. Earlier tool results are retained observations, not actions to replay.\n"
    successor = "knowledge-continue:" + identity([task_id, command_id])
    spec["run_id"] = successor
    create_command = successor + ":create"
    with tasks.db.transaction(write=True, owner=("knowledge-task", task_id), owners=(
            ("knowledge-task", successor), ("knowledge-run", successor), ("knowledge-command", create_command))):
        current = tasks._row(task_id, scope, session_id)
        if _replay(tasks, task_id, command_id, request):
            return tasks.get(task_id, scope=scope, session_id=session_id)
        if current["current_task_id"] != row["current_task_id"] or current["result_json"] != row["result_json"]:
            raise Conflict("Task changed before continuation admission")
        retained = tasks.retained_inputs(row["current_task_id"])
        append_context(spec, messages, [*tail_users, *(json.loads(command["payload"]) for command in retained)],
                       context, message, successor, introduction)
        from ..auxiliary_recovery import ACTORS
        tasks.knowledge.prepare_submission(successor, spec, operation_id=create_command, actor=source["actor"],
            initial_context_refresh=source["actor"] in ACTORS and needs_initial_refresh(spec))
        tasks._bind(task_id, successor)
        tasks._event(task_id, "continuation_requested", {"request": request, "run_id": successor,
            "source_result_ref": source_ref, "source_native_created": not uncreated,
            "retained_input_commands": [item["command_id"] for item in retained]}, command_id)
        tasks.db.execute("UPDATE knowledge_agent_tasks SET current_task_id=:native,result_json=NULL,updated_at=:now WHERE task_id=:task",
                         {"native": successor, "now": now(), "task": task_id})
    return tasks.get(task_id, scope=scope, session_id=session_id)
