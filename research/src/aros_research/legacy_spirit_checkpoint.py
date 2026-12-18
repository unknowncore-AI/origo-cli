"""Convert a frozen v08 Spirit window without replaying its effects.

Only the checkpoint's last model turn has an exact retained ordinal. Earlier
messages remain native history, not invented physical Turn/attempt records.
"""
from copy import deepcopy
from hashlib import sha256

from .legacy_continuation_messages import canonical, content, tool_call
from .legacy_continuation_runs import document, ident, message
from .legacy_continuation_runtime import call_receipt


SUSPENDED = {"paused_waiting_for_human", "maintenance_waiting_for_human", "waiting_for_state"}


def _suspended(value):
    value = document(value)
    return isinstance(value, dict) and value.get("result_status", value.get("status")) in SUSPENDED


def runtime_observations(material, saved, old_call):
    # This is the original SpiritToolset.bind_call identity, not a guessed
    # association by Step, model, chronological proximity or tool name.
    ordinal = int(sha256(old_call.encode()).hexdigest()[:15], 16) + 1
    prefix = f"spirit:{saved['work_id']}:{ordinal}:"
    return [row for row in material["runtime"]["tool_calls"]
            if row.get("step_id") == saved.get("step_id") and row.get("turn_index") == -1
            and str(row.get("call_id", "")).startswith(prefix)
            and str(row["call_id"])[len(prefix):].isdigit()]


def checkpoint(saved, work, material, source, key):
    """Return native context/tools and exact human bindings, or a missing field.

    `work` is the decoded spirit_work index; `material` is the frozen export.
    Unknown effects become native uncertain calls; they are never dispatched.
    """
    for field, typ in (("work_id", str), ("system_prompt", str), ("messages", list), ("turn_number", int)):
        if not isinstance(saved.get(field), typ) or isinstance(saved.get(field), bool):
            raise ValueError(f"checkpoint.{field} is missing or invalid")
    if not saved["work_id"] or saved["turn_number"] < 0:
        raise ValueError("checkpoint.work_id/turn_number is invalid")
    prefix = saved.get("branch_source_message_count", 0)
    if type(prefix) is not int or not 0 <= prefix <= len(saved["messages"]):
        raise ValueError("checkpoint.branch_source_message_count is invalid")
    call_id = lambda old: ident(source, "spirit-call", saved["work_id"], old)
    rows = deepcopy(saved["messages"])
    records = material["records"]
    latest = next((i for i in range(len(rows) - 1, prefix - 1, -1) if rows[i].get("role") == "assistant"), None)
    pending = saved.get("pending") or []
    calls = rows[latest].get("tool_calls", []) if latest is not None else []
    native_calls = [tool_call(call, call_id) for call in calls]
    by_id = {call["provider_call_id"]: call for call in native_calls}
    if any(call.get("id") not in by_id for call in pending):
        raise ValueError("checkpoint.pending has no matching last assistant tool call")
    if calls and saved["turn_number"] == 0:
        raise ValueError("checkpoint.turn_number is zero for an observed tool turn")
    decisions, tools, notes, restored = [], [], [], []
    observations = []
    for row in rows[prefix:]:
        for old in row.get("tool_calls", []):
            call = tool_call(old, call_id)
            observations.extend(runtime_observations(material, saved, call["provider_call_id"]))
    turn_id = ident(source, "spirit-turn", saved["work_id"], saved["turn_number"])
    for position, call in enumerate(native_calls):
        old = call["provider_call_id"]
        effect_key = f"effect:{saved['work_id']}:{old}"
        effect = work.get(effect_key, {})
        matches = [row for row in rows[(latest or 0) + 1:] if row.get("role") == "tool" and row.get("tool_call_id") == old]
        if len(matches) > 1:
            raise ValueError(f"duplicate tool receipts for {effect_key}")
        observed = matches[0].get("content") if matches else None
        if matches and _suspended(observed):
            rows.remove(matches[0])
            observed = None
        result = None
        if observed is not None:
            result = {"tool_call_id": call["tool_call_id"], "content": content(observed)}
        elif effect.get("status") == "done" and "result" in effect and not _suspended(effect["result"]):
            result = {"tool_call_id": call["tool_call_id"], "content": content(effect["result"])}
            restored.append({"role": "tool", "tool_call_id": old, "content": effect["result"]})
            if effect.get("media") and effect["media"] not in rows and effect["media"] not in saved.get("media_followups", []):
                restored.append(deepcopy(effect["media"]))
        runtime = [call_receipt(material, saved["step_id"], -1, row["call_id"],
                               original_text=observed if isinstance(observed, str) and not _suspended(observed) else
                               effect.get("result") if result else None, call=call)
                   for row in runtime_observations(material, saved, old)]
        available = [item for item in runtime if item["text"] is not None]
        if result is None and available:
            if len({item["text"] for item in available}) != 1:
                raise ValueError(f"Conflicting Runtime receipts for {effect_key}")
            receipt = available[0]
            result = {"tool_call_id": call["tool_call_id"], "content": content(receipt["text"]),
                      "is_error": receipt["is_error"]}
            restored.append({"role": "tool", "tool_call_id": old, "content": receipt["text"]})
        elif result is not None and runtime:
            result["is_error"] = any(item["is_error"] for item in runtime)
        request = next((row for row in records.get("active_listening_requests", [])
                        if isinstance(document(row.get("request_json")), dict)
                        and document(row["request_json"]).get("request_key") == effect_key), None)
        state = "completed" if result else "uncertain"
        if result is None and request and request.get("status") == "pending":
            state = "human"
            decisions.append({"source": deepcopy(request), "tool_call_id": call["tool_call_id"]})
        elif result is None:
            notes.append({"source_key": effect_key, "state": "uncertain_tool",
                          "missing": ["committed tool result or mapped waiting owner"], "record": deepcopy(effect)})
        tools.append({"turn_id": turn_id, "position": position, "call": call, "status": state,
                      **({"result": result} if result is not None else {}),
                      "source": {"work_key": key, "effect_key": effect_key, "effect": deepcopy(effect),
                                 "runtime_receipts": runtime}})
    # Attach recovered receipts directly after their assistant exchange, before
    # any later pending context; an intervening user message is not a receipt.
    if restored:
        index = (latest or 0) + 1
        while index < len(rows) and rows[index].get("role") == "tool":
            index += 1
        rows[index:index] = restored
    messages = [message(ident(source, key, "system"), "system", saved["system_prompt"])]
    messages.extend(canonical(row, ident(source, key, "message", i), call_id) for i, row in enumerate(rows))
    additions = saved.get("pending_context", []) + saved.get("media_followups", [])
    for i, row in enumerate(additions):
        if row not in rows and row not in restored:
            messages.append(canonical(row, ident(source, key, "pending-context", i), call_id))
    turns = []
    if calls:
        turns.append({"turn_id": turn_id, "ordinal": saved["turn_number"], "request": None,
                      "response": deepcopy(saved["messages"][latest]),
                      "source": {"work_key": key, "turn_number": saved["turn_number"],
                                 "request_record": "not present in exported checkpoint"}})
    return {"messages": messages, "tools": tools, "turns": turns, "decisions": decisions, "evidence": notes,
            "runtime_observations": observations,
            "turn_count": saved["turn_number"], "prefix_length": prefix + 1}
