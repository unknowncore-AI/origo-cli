"""Readable, resumable projections of the Harness's existing native event ledger.

Only unfinished turns' response text is retained in the owning outbox's
disposable index. Completed native messages, provider blocks, requests and responses stay
with their original owner; this module never creates another native archive.
"""
from __future__ import annotations

from copy import deepcopy
import json
import re
from hashlib import sha256
from urllib.parse import quote

from .trace_content import blocks_text as _blocks, event_payload, input_text, message_reasoning, reasoning_delta


SCHEMA = "research-native-trace-files.v1"
PROJECTION_VERSION = 3
EVENT_BATCH_SIZE = 128
EVENT_BATCH_BYTES = 1024 * 1024


def _event_batches(gateway, run_id, after, through):
    # Older embedded gateways still provide the original finite list interface.
    events = getattr(gateway, "iter_events", gateway.events)(run_id, after)
    batch, size = [], 0
    try:
        for event in events:
            if event["seq"] <= after:
                continue
            if through is not None and event["seq"] > through:
                break
            batch.append(event)
            size += len(json.dumps(event, ensure_ascii=False, separators=(",", ":")).encode("utf-8"))
            if through is not None and event["seq"] >= through:
                break
            if len(batch) >= EVENT_BATCH_SIZE or size >= EVENT_BATCH_BYTES:
                yield batch
                batch, size = [], 0
    finally:
        close = getattr(events, "close", None)
        if close is not None:
            close()
    if batch:
        yield batch


def name(value):
    """One portable, readable path component; source identity stays with its owner."""
    value = re.sub(r'[<>:"/\\|?*\x00-\x1f]', "-", str(value)).strip(" .") or "Agent"
    if value.split(".")[0].upper() in {"CON", "PRN", "AUX", "NUL", *(f"{p}{n}" for p in ("COM", "LPT") for n in range(1, 10))}:
        value = "Agent-" + value
    return value[:96]


def _json(value):
    return json.dumps(value, ensure_ascii=False, indent=2) + "\n"


def _state(run_id, actor, layout="turns"):
    run_ref = "/v1/runs/" + quote(run_id, safe="")
    return {"schema": SCHEMA, "projection_version": PROJECTION_VERSION,
            "run_id": run_id, "actor": actor, "layout": layout, "pages": {}, "event_cursor": 0, "contexts": {}, "inputs": [],
            "run_ref": run_ref, "events_ref": run_ref + "/events", "turns": {},
            "tools": {}, "status": "pending", "current_turn": None, "current_attempt": None}


def _turn(state, turn_id=None, number=None):
    turn_id = turn_id or state.get("current_turn") or "unassociated"
    if turn_id not in state["turns"]:
        ordinal = number if type(number) is int and number >= 0 else len(state["turns"]) + 1
        state["turns"][turn_id] = {"ordinal": ordinal, "directory": f"Turn-{ordinal:06d}", "attempts": {}, "tool_ids": []}
    state["current_turn"] = turn_id
    return state["turns"][turn_id]


def _attempt(state, data):
    turn = _turn(state, data.get("turn_id"), data.get("turn_count"))
    attempt_id = data.get("attempt_id") or state.get("current_attempt") or "unassociated"
    if attempt_id not in turn["attempts"]:
        ordinal = len(turn["attempts"]) + 1
        turn["attempts"][attempt_id] = {"ordinal": ordinal,
            "directory": turn["directory"] + f"/Attempt-{ordinal:02d}", "status": "running"}
        if attempt_id != "unassociated":
            turn["attempts"][attempt_id]["source_ref"] = state["run_ref"] + "/attempts/" + quote(attempt_id, safe="")
    state["current_attempt"] = attempt_id
    return turn, turn["attempts"][attempt_id]


def _tool(state, call, seq, files):
    call_id = call.get("tool_call_id")
    if not call_id:
        return None
    if call_id not in state["tools"]:
        turn = _turn(state)
        ordinal = len(turn.setdefault("tool_ids", [])) + 1
        state["tools"][call_id] = {"turn": state["current_turn"], "name": call.get("name", "tool"),
            "directory": turn["directory"] + f"/Tools/{ordinal:02d}-" + name(call.get("name", "tool")),
            "input_event": seq, "status": "requested"}
        turn.setdefault("tool_ids", []).append(call_id)
        if "arguments" in call:
            files[state["tools"][call_id]["directory"] + "/Input.json"] = _json(call["arguments"])
            state["tools"][call_id]["input_available"] = True
    return state["tools"][call_id]


def _delta(data):
    # Current Harness normalizes public text across providers. Retained older
    # events can contain the original Chat/Anthropic envelope instead.
    if isinstance(data.get("text_delta"), str):
        return data["text_delta"]
    payload = event_payload(data)
    choices = payload.get("choices") or []
    if choices and isinstance(choices[0].get("delta", {}).get("content"), str):
        return choices[0]["delta"]["content"]
    delta = payload.get("delta") or {}
    return delta.get("text", "") if isinstance(delta, dict) and delta.get("type") in (None, "text_delta") else ""


def _readme(state):
    if state.get("layout") == "turns":
        lines = [f"# {state['actor']}", "", f"Status: {state['status']}", ""]
        inputs = [f"- [Context {version}]({item['path']})"
                  for version, item in sorted(state.get("contexts", {}).items(), key=lambda item: int(item[0]))
                  if item.get("path")]
        inputs.extend(f"- [{item['role'].title()} input]({item['path']})" for item in state.get("inputs", []))
        if inputs:
            lines.extend(["## Inputs", "", *inputs, ""])
        turns = sorted(state["turns"].values(), key=lambda item: item["ordinal"])
        if turns:
            lines.extend(["## Conversation", ""])
            for turn in turns:
                if turn.get("page_available"):
                    lines.append(f"- [Turn {turn['ordinal']}]({turn['directory']}.md)")
            lines.append("")
        return "\n".join(lines)
    lines = [f"# {state['actor']}", "", f"Status: {state['status']}", ""]
    contexts = state.get("contexts", {})
    if contexts or state.get("inputs"):
        lines.extend(["## Inputs", ""])
        for version, context in sorted(contexts.items(), key=lambda item: int(item[0])):
            if context.get("path"):
                lines.append(f"- [Context {version}]({context['path']})")
        for item in state.get("inputs", []):
            lines.append(f"- [{item['role'].title()} input]({item['path']})")
        lines.append("")
    for turn_id, turn in sorted(state["turns"].items(), key=lambda item: item[1]["ordinal"]):
        lines.extend([f"## Turn {turn['ordinal']}", ""])
        for attempt in turn["attempts"].values():
            title = f"Attempt {attempt['ordinal']}"
            if attempt.get("output_available"):
                title = f"[{title} output]({attempt['directory']}/Output.md)"
            if attempt.get("reasoning_available"):
                title += f" · [reasoning]({attempt['directory']}/Reasoning.md)"
            lines.append(f"- {title} — {attempt['status']}")
        for tool in state["tools"].values():
            if tool["turn"] == turn_id:
                lines.append(f"- {tool['name']}: "
                             + (f"[input]({tool['directory']}/Input.json)" if tool.get("input_available") else "input unavailable in retained events")
                             + (f", [output]({tool['directory']}/Output.md)" if tool.get("output_event") else "")
                             + f" — {tool['status']}")
        lines.append("")
    lines.extend(["Context files preserve the inputs at creation and each context update; later inputs are listed separately. "
                  "Reasoning contains only text supplied by the provider. Exact per-attempt model requests, provider responses "
                  "and opaque or binary content remain in the owning Run ledger.", ""])
    return "\n".join(lines)


def _context(state, files, version, messages):
    entry = state["contexts"].setdefault(str(version), {})
    entry["available"] = True
    if messages:
        entry["path"] = ("" if state.get("layout") == "turns" else "Inputs/") + f"Context-{version:06d}.md"
        files[entry["path"]] = input_text(messages, version)


def _context_inputs(gateway, state, files):
    pending = [(int(version), entry) for version, entry in state["contexts"].items()
               if not entry.get("available")]
    if not pending:
        return
    # A snapshot is read only at a context boundary, never for ordinary output.
    # Original messages remain immutable in spec even after context replacement.
    snapshot = gateway.get(state["run_id"])
    for version, entry in pending:
        if version == 0:
            messages = snapshot["spec"]["messages"]
        else:
            context = (snapshot if snapshot.get("context_version", 0) == version
                       else gateway.context_archive(state["run_id"], version))
            count = entry["message_count"]
            if len(context["messages"]) < count:
                raise ValueError("Retained context is shorter than its admitted input")
            messages = context["messages"][:count]
        _context(state, files, version, messages)
    files["README.md"] = _readme(state)


def _turn_page(state, turn_id, fragments):
    turn = state["turns"][turn_id]
    lines = [f"# Turn {turn['ordinal']}", ""]
    for attempt in turn["attempts"].values():
        prefix = attempt["directory"]
        output = fragments.get(prefix + "/Output.md")
        reasoning = fragments.get(prefix + "/Reasoning.md")
        if len(turn["attempts"]) > 1:
            lines.extend([f"## Attempt {attempt['ordinal']} · {attempt['status']}", ""])
        if reasoning:
            lines.extend(["### Reasoning", "", reasoning, ""])
        if output:
            lines.extend(["### Response", "", output, ""])
    for call_id in turn.get("tool_ids", []):
        tool = state["tools"][call_id]
        lines.extend([f"### {tool['name']} · {tool['status']}", ""])
        links = []
        if tool.get("input_file"):
            links.append(f"[Input]({tool['input_file']})")
        if tool.get("output_file"):
            links.append(f"[Result]({tool['output_file']})")
        if links:
            lines.extend([" · ".join(links), ""])
    return "\n".join(lines)


def _compact_turn_files(state, fragments, files, kind):
    """Publish one page per turn, keeping only active or still-running turn bodies.

    The event fold's small source index stays the same. Fragment paths are
    internal keys. Retries share a page; complete tool payloads are linked files
    so a large tool batch never enters the outbox or rewrites the whole turn.
    """
    pages = state.setdefault("pages", {})
    active = set(pages)
    if state.get("current_turn"):
        active.add(state["current_turn"])
    for turn_id in active:
        turn = state["turns"][turn_id]
        prefix = turn["directory"] + "/"
        changed = {path: text for path, text in fragments.items() if path.startswith(prefix)}
        for call_id in turn.get("tool_ids", []):
            tool = state["tools"][call_id]
            stem = "Tools/" + turn["directory"] + "-" + tool["directory"].rsplit("/", 1)[1]
            for original, suffix, key in (("Input.json", "input.json", "input_file"),
                                          ("Output.md", "result.md", "output_file")):
                old_path = tool["directory"] + "/" + original
                if old_path in changed:
                    tool[key] = stem + "-" + suffix
                    files[tool[key]] = changed.pop(old_path)
                    pages.setdefault(turn_id, {})
        if changed:
            pages.setdefault(turn_id, {}).update(changed)
        if kind in {"tool_requested", "tool_started"} and turn.get("tool_ids"):
            pages.setdefault(turn_id, {})
        status_changed = kind in {"message_added", "tool_requested", "tool_started", "tool_completed",
                                  "model_attempt_failed", "status_changed", "completed", "failed"}
        if turn_id in pages and (changed or status_changed):
            body = _turn_page(state, turn_id, pages[turn_id])
            files[turn["directory"] + ".md"] = body
            turn["page_available"] = True
        pending = any(state["tools"][call_id]["status"] in {"requested", "running"}
                      for call_id in turn.get("tool_ids", []))
        if turn_id != state.get("current_turn") and not pending:
            pages.pop(turn_id, None)
    files.update({path: text for path, text in fragments.items() if not path.startswith("Turn-")})


def render(previous, events, *, run_id, actor, layout="turns"):
    """Return changed readable files and a source index; no native action occurs."""
    state = deepcopy(previous) if previous else _state(run_id, actor, layout)
    if state.get("schema") != SCHEMA or state.get("run_id") != run_id:
        raise ValueError("Native trace source belongs to another Run or format")
    changed_files = {}
    files = {}
    for event in sorted(events, key=lambda item: item["seq"]):
        if event["run_id"] != run_id:
            raise ValueError("Native trace event belongs to another Run")
        if event["seq"] <= state["event_cursor"]:
            continue
        files = {}
        kind, data, seq = event["kind"], event.get("data") or {}, event["seq"]
        if kind == "created":
            state["created_event"] = seq
            state["status"] = "ready"
            state["contexts"]["0"] = {}
            if "messages" in (data.get("spec") or {}):
                _context(state, files, 0, data["spec"]["messages"])
        elif kind == "turn_started":
            for old_turn in state["turns"].values():
                for old_attempt in old_turn["attempts"].values():
                    old_attempt.pop("stream_text", None)
                    old_attempt.pop("stream_reasoning", None)
            _, attempt = _attempt(state, data)
            attempt.update(status="running", started_event=seq, stream_text="")
        elif kind == "model_delta":
            text = _delta(data)
            if text:
                _, attempt = _attempt(state, data)
                attempt["stream_text"] = attempt.get("stream_text", "") + text
                attempt["output_available"] = True
                files[attempt["directory"] + "/Output.md"] = attempt["stream_text"]
            reasoning = reasoning_delta(data)
            if reasoning:
                _, attempt = _attempt(state, data)
                attempt["stream_reasoning"] = attempt.get("stream_reasoning", "") + reasoning
                attempt["reasoning_available"] = True
                files[attempt["directory"] + "/Reasoning.md"] = attempt["stream_reasoning"]
        elif kind == "message_added":
            message = data.get("message") or {}
            if message.get("role") == "assistant":
                _, attempt = _attempt(state, data)
                body = _blocks(message.get("content"))
                if body:
                    files[attempt["directory"] + "/Output.md"] = body
                    attempt["output_available"] = True
                reasoning = message_reasoning(message)
                if reasoning:
                    files[attempt["directory"] + "/Reasoning.md"] = reasoning
                    attempt["reasoning_available"] = True
                attempt.pop("stream_text", None)
                attempt.pop("stream_reasoning", None)
                attempt.update(status="completed", message_event=seq)
                for call in message.get("tool_calls") or []:
                    _tool(state, call, seq, files)
            elif message.get("role") in {"user", "system", "developer"}:
                # Actual later inputs are distinct from inherited model context.
                path = ("Input-" if state.get("layout") == "turns" else "Inputs/") + f"{seq:08d}-{message['role']}.md"
                files[path] = _blocks(message.get("content"))
                state["inputs"].append({"path": path, "role": message["role"]})
        elif kind in {"tool_requested", "tool_started"}:
            call = data.get("tool_call") or data.get("call") or data
            tool = _tool(state, call, seq, files)
            if tool and kind == "tool_started":
                tool["status"] = "running"
        elif kind == "tool_completed":
            result = data.get("result", data)
            tool = state["tools"].get(result.get("tool_call_id"))
            if tool is None:
                # Imported histories can start at an observed external result.
                tool = _tool(state, {"tool_call_id": result.get("tool_call_id"),
                                    "name": "tool"}, seq, files)
            if tool:
                files[tool["directory"] + "/Output.md"] = _blocks(result.get("content"))
                tool.update(output_event=seq, status="error" if result.get("is_error") else "completed")
        elif kind == "model_attempt_failed":
            _, attempt = _attempt(state, data)
            attempt.update(status="interrupted", failed_event=seq)
        elif kind in {"status_changed", "completed", "failed"}:
            state["status"] = data.get("status", kind)
            if state["status"] in {"failed", "cancelled", "completed"}:
                for turn in state["turns"].values():
                    for attempt in turn["attempts"].values():
                        if attempt["status"] == "running":
                            attempt["status"] = "interrupted"
        elif kind == "context_changed":
            state["context_event"] = seq
            state["contexts"][str(data["context_version"])] = {"message_count": data["message_count"]}
        state["event_cursor"] = seq
        if state.get("layout") == "turns":
            _compact_turn_files(state, files, changed_files, kind)
        else:
            changed_files.update(files)
    if events:
        changed_files["README.md"] = _readme(state)
    return changed_files, state


def legacy_index(gateway, directory, run_id):
    """Recognize only the former program-owned index, preserving authored files."""
    path = directory.rstrip("/") + "/source.json"
    try:
        text = gateway.read_text(path)
    except (FileNotFoundError, KeyError):
        return None
    except Exception as error:
        if getattr(error, "status", None) == 404:
            return None
        raise
    try:
        index = json.loads(text)
    except ValueError:
        return None
    if not isinstance(index, dict) or index.get("schema") != SCHEMA:
        return None
    if index.get("run_id") != run_id:
        raise ValueError("Native trace source belongs to another Run or format")
    return {"index": index, "legacy_source": {"path": path, "sha256": sha256(text.encode()).hexdigest()}}


def remove_legacy(gateway, source, command_id):
    """Delete only the identified version through the existing file owner."""
    try:
        gateway.delete_file(source["path"], command_id=command_id, expected_sha256=source["sha256"])
    except (FileNotFoundError, KeyError):
        return
    except Exception as error:
        # A concurrent edit is now authored content. Preserve it; a missing
        # file already completed cleanup. Other delivery failures remain pending.
        if getattr(error, "status", None) not in {404, 409}:
            raise


def project(gateway, directory, run_id, through_event=None, *, actor="Agent", check=lambda: None,
            source=None, rebuild_id=None, previous=None, refresh_readme=False):
    """Incrementally PUT one Run. The existing owner must serialize this directory.

    The caller passes and commits its existing outbox index after file PUTs. A
    lost acknowledgement repeats identical outputs from that index, rather than
    appending duplicated text. No program-accounting file is written to trace.
    """
    directory = directory.rstrip("/")
    layout = previous.get("layout", "nested") if previous else "turns"
    if previous and (previous.get("schema") != SCHEMA or previous.get("run_id") != run_id):
        raise ValueError("Native trace source belongs to another Run or format")
    if previous and previous.get("directory", directory) != directory:
        previous = None  # The owner selected a new projection location.
    if previous and rebuild_id is not None and previous.get("rebuild_id") != rebuild_id:
        previous = None
    older = previous if previous and previous.get("projection_version") != PROJECTION_VERSION else None
    if older:
        previous = None  # Rebuild the same readable view from its original ledger.
    after = previous.get("event_cursor", 0) if previous else 0
    if through_event is not None and after >= through_event and previous:
        if refresh_readme:
            gateway.write_text(directory + "/README.md", _readme(previous))
            check()
        return {"directory": directory, "through_event": after, "changed": refresh_readme, "index": previous}
    changed = False
    batches = _event_batches(gateway, run_id, after, through_event)
    try:
        for events in batches:
            files, state = render(previous, events, run_id=run_id, actor=actor, layout=layout)
            _context_inputs(gateway, state, files)
            state.update(source or {})
            state["directory"] = directory
            if rebuild_id is not None:
                state["rebuild_id"] = rebuild_id
            for relative, text in files.items():
                gateway.write_text(directory + "/" + relative, text)
                check()
            changed = True
            previous, after = state, state["event_cursor"]
    finally:
        batches.close()
    if through_event is not None and after < through_event:
        raise ValueError("Native trace source has not reached its admitted event cursor")
    if previous is None:
        previous = {**_state(run_id, actor, layout), **(source or {}), "directory": directory}
        if rebuild_id is not None:
            previous["rebuild_id"] = rebuild_id
    if older:
        for turn_id, turn in older.get("turns", {}).items():
            current = previous["turns"].get(turn_id, {}).get("attempts", {})
            for attempt_id, attempt in turn["attempts"].items():
                if attempt.get("output_available") and attempt_id in current and not current[attempt_id].get("output_available"):
                    path = directory + "/" + attempt["directory"] + "/Output.md"
                    # Only the former zero-byte projection is retired. A real
                    # answer or later authored edit does not match this version.
                    remove_legacy(gateway, {"path": path, "sha256": sha256(b"").hexdigest()},
                                  "trace-empty-output:" + sha256(path.encode()).hexdigest())
                    check()
    return {"directory": directory, "through_event": after, "changed": changed, "index": previous}
