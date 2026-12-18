"""Translate retained v08 evidence, never infer physical calls from Turn order."""
from collections import defaultdict
from copy import deepcopy
from datetime import datetime, timezone
import json

from .core.store import encode
from .legacy_continuation_source import digest, exact_file
from .legacy_continuation_messages import canonical, tool_call
from .legacy_continuation_runtime import call_receipt


def ident(source, *parts):
    return "v08-" + digest([source, *parts])[:40]


def stamp(value):
    return datetime.fromtimestamp(float(value), timezone.utc).isoformat() if value is not None else "1970-01-01T00:00:00+00:00"


def document(value):
    try:
        return json.loads(value)
    except (TypeError, ValueError):
        return value


def message(key, role, text):
    return {"message_id": key, "role": role, "content": [{"type": "text", "text": text}]}


def attempts(source, rows):
    result = []
    for row in rows:
        key = row.get("source_event_id") or row.get("call_uuid") or f"llm_calls:{row['id']}"
        # Older rows default to complete in the original owner's schema. An
        # explicit incomplete report must not turn zero defaults into evidence.
        complete = row.get("usage_complete", 1) == 1
        usage = {name: row[name] for name in ("input_tokens", "output_tokens")
                 if type(row.get(name)) is int and row[name] >= 0 and (complete or row[name] > 0)}
        if complete and len(usage) == 2:
            usage["total_tokens"] = usage["input_tokens"] + usage["output_tokens"]
        result.append({"attempt_id": ident(source, "physical", key), "source_attempt_id": str(key),
            "status": "completed" if row.get("success") == 1 else "failed" if row.get("success") == 0 else "unknown",
            "usage": usage, "turn_id": None, "source": deepcopy(row),
            "started_at": stamp(row["timestamp"]) if row.get("timestamp") is not None else None})
    return result


def core_calls(material, step):
    component = "main_agent." + step["role"]
    return [row for row in material["records"]["llm_calls"] if row.get("step_id") == step["ordinal"]
            and (row.get("component") == "core" or row.get("component") == component
                 or str(row.get("component", "")).startswith(component + "."))]


def compiled_context(material, step, spec):
    from .context.compiler import ContextCompiler
    session = {"id": spec["domain"]["session_id"], "mode": material["mode"],
        "original_goal": material["original_goal"], "goal": material["goal"],
        "goal_revision": len(material["goal_versions"]),
        "instructions": material["instructions"].get("core", {}).get("content", ""),
        "budget": {"max_steps": int(material["legacy_metadata"]["max_steps"])},
        "steps": [s for s in material["steps"] if s["ordinal"] < step["ordinal"]], "conversation": [],
        "spirit_memory": material["spirit_memory"], "model": spec["model"],
        "tools": spec.get("tools", []), "working_directory": spec["working_directory"]}
    return ContextCompiler().compile(session, actor=step["role"], phase=step["phase"], step_index=step["ordinal"])


def core_run(material, step, root, source, spec, max_turns):
    ordinal = step["ordinal"]
    raw = step["source_record"]
    rows = sorted((r for r in material["records"]["messages"] if r.get("step_id") == ordinal), key=lambda r: r["id"])
    requests = {r["turn_number"] - 1: r for r in material["runtime"]["requests"] if r["step_id"] == ordinal}
    by_turn = defaultdict(list)
    for row in rows:
        by_turn[row["turn_index"]].append(row)
    for turn in requests:
        by_turn.setdefault(turn, [])
    observations = [r for r in material["runtime"]["tool_calls"] if r.get("step_id") == ordinal]
    for row in observations:
        if type(row.get("turn_index")) is int and row["turn_index"] >= 0:
            by_turn.setdefault(row["turn_index"], [])
    turns, tools, messages = [], [], []
    call_id = lambda old_id: ident(source, ordinal, "call", old_id)
    boundary = max(requests, default=-1)
    compiled, checkpoint = compiled_context(material, step, spec)
    if requests:
        initial = requests[boundary]
        # Old system text remains exact in the frozen request/Turn ledger.
        # Recompile only runtime instructions for the current tool interfaces.
        messages.append(compiled[0])
        messages.extend(canonical(row, ident(source, ordinal, "request", boundary, index), call_id)
                        for index, row in enumerate(initial["messages"]))
        messages.extend(item for item in compiled if item["message_id"] == "context-step")
    else:
        messages = compiled
    inherited_calls = {call["provider_call_id"]: call for msg in messages for call in msg.get("tool_calls", [])}
    inherited_results = {msg["tool_call_id"]: msg for msg in messages if msg["role"] == "tool"}
    messages.append(message(ident(source, ordinal, "goal"), "user",
        "Continue the SAME unfinished research Step from the retained work below. "
        "Completed operations are historical results, not new requests. Do not replace the original goal.\n"
        + encode({"original_goal": material["original_goal"], "goal": material["goal"],
                  "step_id": ordinal, "actor": step["role"], "stage": step["phase"],
                  "original_records": f"workspace:///Sessions/{spec['domain']['session_id']}/.aros-continuation.json",
                  "original_session_archive": f"workspace:///Sessions/{spec['domain']['session_id']}/session.db"})))
    for turn, records in sorted(by_turn.items()):
        current = []
        turn_id = ident(source, ordinal, "turn", turn)
        turns.append({"turn_id": turn_id, "ordinal": turn + 1,
                      "request": requests.get(turn), "source": {"step_id": ordinal, "turn_index": turn}})
        calls, results = {}, {}
        result_rows = {}
        assistant = None
        def after_request(row):
            if turn != boundary:
                return turn > boundary
            captured = requests[boundary].get("captured_at")
            return captured is None or row.get("timestamp") is None or row["timestamp"] > captured
        for row in records:
            role, content = row["role"], row.get("content") or ""
            exact = document(exact_file(root, row["content_file"], material["source_session"])) if row.get("content_file") else None
            if role == "assistant":
                if isinstance(exact, dict):
                    content = exact.get("text", content)
                    for call in exact.get("tool_calls", []):
                        calls[call["call_id"]] = call
                meta = document(row.get("vendor_meta_json"))
                assistant = canonical({"role": "assistant", "content": content,
                    **(meta if isinstance(meta, dict) else {})}, ident(source, "message", row["id"]), call_id)
                if after_request(row):
                    current.append(assistant)
            elif role == "tool_call":
                call = document(content)
                if not isinstance(call, dict) or not call.get("call_id"):
                    raise ValueError("Original tool call identity is missing")
                calls[call["call_id"]] = call
            elif role == "tool_result":
                if isinstance(exact, dict) and exact.get("tool_call"):
                    call = exact["tool_call"]
                    calls[call["call_id"]] = call
                    results[call["call_id"]] = str(exact["result"])
                elif len(calls) == 1 and not results:
                    results[next(iter(calls))] = str(exact if isinstance(exact, str) else content)
                else:
                    raise ValueError("Tool result lacks an exact call association; supply the original tool_exchange record")
                result_rows[next(reversed(results))] = row
            elif role == "media":
                if not isinstance(exact, dict):
                    raise ValueError("Original media record is unavailable")
                if after_request(row):
                    current.append(canonical(exact, ident(source, "message", row["id"]), call_id))
            elif role in {"user", "spirit", "system"}:
                if after_request(row):
                    current.append(message(ident(source, "message", row["id"]), "user" if role == "spirit" else role,
                        str(exact.get("content", content) if isinstance(exact, dict) else exact if isinstance(exact, str) else content)))
        for observation in (r for r in observations if r.get("turn_index") == turn):
            old_id = observation.get("call_id")
            if old_id not in calls:
                saved = inherited_calls.get(old_id)
                if saved is None:
                    raise ValueError(f"Runtime call {old_id} lacks its saved name/arguments/assistant message at Step {ordinal}, Turn {turn + 1}")
                calls[old_id] = {"call_id":old_id,"name":saved["name"],"arguments":saved["arguments"]}
        if calls and assistant is None and any(key not in inherited_calls for key in calls):
            raise ValueError("Declared tool calls have no retained assistant response or canonical request")
        for position, (old_id, call) in enumerate(calls.items()):
            native_call = tool_call(call, call_id)
            if assistant is not None:
                assistant.setdefault("tool_calls", []).append(native_call)
            text = results.get(old_id)
            if text is None and native_call["tool_call_id"] in inherited_results:
                blocks = inherited_results[native_call["tool_call_id"]]["content"]
                if all(b["type"] == "text" for b in blocks):
                    text = "\n".join(b["text"] for b in blocks)
            receipt = call_receipt(material, ordinal, turn, old_id, original_text=text, call=native_call)
            text = receipt["text"]
            result = {"tool_call_id": native_call["tool_call_id"], "content": [{"type": "text", "text": text}],
                      "is_error":receipt["is_error"]} if text is not None else None
            tools.append({"turn_id": turn_id, "position": position, "call": native_call,
                          "status": "completed" if result else "uncertain", "result": result,
                          "source": {"step_id": ordinal, "turn_index": turn, "call": call, "runtime_receipt":receipt}})
            if result and native_call["tool_call_id"] not in inherited_results:
                msg = message(ident(source, "result", old_id), "tool", text)
                msg["tool_call_id"] = native_call["tool_call_id"]
                if receipt["is_error"]:
                    msg["provider_extensions"] = {"is_error":True}
                if after_request(result_rows.get(old_id, {})):
                    current.append(msg)
        # The saved request already contains every earlier turn. Their original
        # records still enter the ledger, but never appear twice in context.
        if turn >= boundary:
            messages.extend(current)
    # Old providers do not agree on a final-response wire format. Import raw
    # turns as observed history; only a new actual final response can close work.
    messages.append(message(ident(source, ordinal, "continuation"), "user",
        f"Continue Agent Step {ordinal} ({step['role']}, {step['phase']}) at its saved boundary. "
        "Publish its own complete Meta-Trace only after completing the research work. "
        "Retain Deep-Reasoning and Research-Relay with state (Continue, Wait or End), tx_task and rx_task. "
        "SessionSpirit chooses the next role and phase after this Step. "
        "For subsequent actions use the attached current tool interfaces and the independently migrated workspace "
        f"at Run.working_directory={spec['working_directory']!r}. Old tool names and old host paths in the retained "
        "history are source evidence, not aliases or current writable destinations."))
    count = int(raw.get("turn_count") or 0)
    observed_count = max(by_turn, default=-1) + 1
    count = max(count, observed_count)  # Explicit message/request Turn indices, never LLM-call count.
    original_limit = material["legacy_metadata"].get("max_turns_per_step")
    limit = int(original_limit) if original_limit is not None else max_turns
    if limit is not None and (type(limit) is not int or limit <= 0):
        raise ValueError("A saved or explicitly selected Turn limit must be positive")
    spec = {**spec, "messages": messages, "budget": {"max_turns": limit}}
    return {"spec": spec, "status": "paused", "turn_count": count, "messages": messages,
            "created_at": stamp(raw.get("started_at")), "turns": turns, "tools": tools,
            "attempts": attempts(source, core_calls(material, step)),
            "source": {"identity": source + f"/step/{ordinal}", "sha256": digest({"step": step, "rows": rows}),
                       "record": {"step": raw, "runtime_prompt_recompiled": {
                           "prompt_source":checkpoint["prompt_source"], "prompt_sha256":checkpoint["prompt_sha256"],
                           "prompt_files":checkpoint["prompt_files"], "original_request_turn":boundary + 1 if requests else None},
                           "turn_limit": {"value": limit, "source": "saved" if original_limit is not None else "explicit" if limit else "unknown"}}}}
