"""Exact offline Runtime receipts. No old executor, PID, or guessed call join."""
from copy import deepcopy
from hashlib import sha256
import json

from .core.store import encode


ERRORS = {"error", "failed", "nonzero_exit", "timeout", "timed_out", "cancelled", "raised", "refused"}
TERMINAL = {"ready", "failed", "timed_out", "cancelled"}


def document(value):
    if isinstance(value, str):
        try:
            return json.loads(value)
        except ValueError:
            return None
    return value


def task_result(runtime, task):
    committed = document(task.get("result_json"))
    pending = [r["result"] for r in runtime.get("pending_results", []) if r.get("task_id") == task["task_id"]]
    candidates = [r for r in [committed, *pending] if isinstance(r, dict) and r.get("state") in TERMINAL]
    if len({encode(r) for r in candidates}) > 1:
        raise ValueError(f"Conflicting retained terminal receipts for managed task {task['task_id']}")
    return deepcopy(candidates[0]) if candidates else None


def call_receipt(material, step, turn, call_id, *, original_text=None, call=None):
    runtime = material["runtime"]
    observations = [r for r in runtime["tool_calls"] if (r.get("step_id"),r.get("turn_index"),r.get("call_id")) == (step,turn,call_id)]
    pending = [p for p in runtime.get("pending_observations", [])
               if any(p.get("observation_id") == r.get("_legacy_observation_ref") for r in observations)]
    texts = [p["result_text"] for p in pending if isinstance(p.get("result_text"), str)]
    if original_text is not None:
        texts.append(original_text)
    if len(set(texts)) > 1:
        raise ValueError(f"Conflicting original receipts for Step {step}, Turn {turn + 1}, call {call_id}")
    text = texts[0] if texts else None
    linked = [t for t in runtime["managed_tasks"] if any(r.get("task_id") == t["task_id"] for r in observations)]
    terminal = None
    if text is None and len(linked) == 1 and call and call["name"] != "bg_task":
        task = linked[0]
        if (task.get("tool_name") == call["name"]
                and document(task.get("arguments_json")) == call["arguments"]):
            terminal = task_result(runtime, task)
            if terminal and isinstance(terminal.get("tool_result"), str):
                text = terminal["tool_result"]
    known = [r for r in observations if r.get("state") == "finished"
             and (r.get("result_sha256") or r.get("outcome") and r["outcome"] != "interrupted"
                  or document(r.get("operation_result_json")))]
    operations = [document(r.get("operation_result_json")) for r in known]
    operations.extend(p.get("operation_result") for p in pending)
    operations = [r for r in operations if isinstance(r, dict) and r]
    if text is not None and terminal is None:
        for row in known:
            expected = row.get("result_sha256")
            if expected and sha256(text.encode()).hexdigest() != expected:
                raise ValueError(f"Original tool receipt differs from its stored Runtime digest: {call_id}")
    # operation_result is an owner-produced result, but may not contain the
    # original returned body. Keep that distinction visible, never invent it.
    coverage = "terminal_task_result" if terminal else "full_returned_text" if text is not None else "operation_receipt_only" if known else "missing_result"
    if text is None and known:
        text = encode({"kind":"retained_v08_operation_receipt", "returned_text_available":False,
            "observations":known, "source_step":step, "source_turn_index":turn})
    failed = any(r.get("status") in ERRORS for r in operations)
    failed |= any(p.get("outcome") in ERRORS for p in pending)
    failed |= any(r.get("outcome") in ERRORS for r in known)
    failed |= bool(terminal and terminal["state"] in ERRORS)
    return {"text":text, "is_error":failed, "coverage":coverage,
            "observations":deepcopy(observations), "pending_observations":deepcopy(pending),
            "terminal_task_receipt":terminal, "linked_tasks":deepcopy(linked)}


def background_tasks(material, steps_and_runs):
    """Attach terminal task deliveries without replacing submission receipts.

    A completed bg_task(submit) only acknowledges scheduling. Its later result
    is a separate original execution observation, delivered as input once.
    """
    runtime = material["runtime"]
    task_records = []
    for task in runtime["managed_tasks"]:
        task_id = task["task_id"]
        observations = [r for r in runtime["tool_calls"] if r.get("task_id") == task_id]
        matches = [(step, run, tool) for step, run in steps_and_runs for tool in run["tools"]
            if any((step["ordinal"], tool["source"]["turn_index"], tool["call"]["provider_call_id"])
                   == (r.get("step_id"), r.get("turn_index"), r.get("call_id")) for r in observations)]
        receipt = task_result(runtime, task)
        record = {"task_id":task_id,"source_state":task.get("state"),"receipt":receipt,
                  "source_record":deepcopy(task),"source_observations":deepcopy(observations),
                  "native_execution_id":None}
        record["execution_ownership"] = "not_transferred"
        if receipt and any(t["status"] == "completed" and t["source"]["runtime_receipt"].get("terminal_task_receipt") for _, _, t in matches):
            record["delivery"] = "bound_to_original_call"
        elif receipt and task.get("delivered_at") is not None:
            record["delivery"] = "already_delivered_at_source"
        elif receipt:
            active = [run for _, run in steps_and_runs if run["status"] not in {"completed","failed","cancelled"}]
            if active:
                run = active[-1]
                from .legacy_continuation_runs import ident, message
                run.setdefault("inputs", []).append({"message":message(ident(run["source"]["identity"],"task-result",task_id), "user",
                    "Original background execution result, already performed; do not resubmit it.\n" + encode(record)),
                    "applied":False,"ordinal":len(run.get("inputs", []))})
                record["delivery"] = "queued_to_original_run"
                record["run_id"] = run["spec"]["run_id"]
            else:
                record["delivery"] = "retained_for_next_main"
        elif len(matches) == 1 and matches[0][2]["status"] == "uncertain":
            record.update(delivery="awaiting_original_call_reconciliation", run_id=matches[0][1]["spec"]["run_id"],
                          tool_call_id=matches[0][2]["call"]["tool_call_id"], missing_fields=["terminal_execution_receipt"])
        else:
            record.update(delivery="execution_owner_mapping_required", missing_fields=["terminal_execution_receipt"])
            if not matches:
                record["missing_fields"].append("tool_calls.task_id linking the original call")
            active = [run for _, run in steps_and_runs if run["status"] not in {"completed","failed","cancelled"}]
            if active:
                from .legacy_continuation_runs import ident, message
                run = active[-1]
                run.setdefault("inputs", []).append({"message":message(ident(run["source"]["identity"],"pending-task",task_id), "user",
                    "Original background task has no terminal receipt or transferred execution owner. "
                    "Its submission already occurred; do not resubmit it or infer its outcome.\n" + encode(record)),
                    "applied":False,"ordinal":len(run.get("inputs", []))})
        task_records.append(record)
    return task_records
