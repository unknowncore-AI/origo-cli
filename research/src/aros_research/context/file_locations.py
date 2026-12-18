"""Adopt current file locations without rewriting a saved Main prefix."""
from __future__ import annotations

import json

from .compiler import digest, text_message
from aros_research.workspace_layout import model_locations


MARKER = "# Current file locations\n"


def notice(messages, spec, session):
    directory = spec.get("working_directory", ".")
    locations = model_locations(directory, session.get("session_directory"), session_id=session["id"])
    current = {
        "research_root": locations["research_root"],
        "working_directory": locations["working_directory"],
        "file_locations": locations,
    }
    for message in reversed(messages):
        for block in reversed(message.get("content", [])):
            text = block.get("text", "")
            if message["role"] == "user" and text.startswith(MARKER):
                source = text[len(MARKER):]
            elif message["message_id"] == "context-system" and "# Current identity\n" in text:
                source = text.rsplit("# Current identity\n", 1)[1]
            else:
                continue
            try:
                previous, _ = json.JSONDecoder().raw_decode(source)
            except ValueError:
                continue
            if isinstance(previous, dict):
                if all(previous.get(key) == value for key, value in current.items()):
                    return None
                break
        else:
            continue
        break
    return text_message(f"file-locations:{spec['run_id']}:{digest(current)}", "user",
        MARKER + json.dumps(current, ensure_ascii=False) + "\n"
        "Use these ordinary cwd-relative paths with file tools, Shell and Python. "
        "The research space has Sessions/, Knowledge/, Universe/ and System/; "
        "extensions and environments use the System paths above. "
        "This updates earlier location guidance only. Keep original resource references "
        "and continue the current research task.")


def prepare_input(service, command, payload):
    """Freeze the added block before delivery so lost receipts replay exactly."""
    if command["error"] or any(block.get("text", "").startswith(MARKER)
                               for block in payload.get("content", [])):
        return payload
    run = service.store.require("research_runs", command["run_id"])
    from . import ROLES
    if run["actor"] not in (*ROLES, "SessionSpirit"):
        return payload
    snapshot = service.gateway.get(run["id"])
    update = notice(snapshot["messages"], snapshot["spec"],
                    service.store.require("research_sessions", run["session_id"]))
    from aros_research.core.store import encode
    with service.store.transaction(run["session_id"]):
        saved = service.store.one("SELECT payload,error FROM research_outbox WHERE command_id=:command",
                                  {"command": command["command_id"]})
        # Another dispatcher may already have frozen or delivered this input.
        if saved["payload"] != command["payload"] or saved["error"] or update is None:
            return json.loads(saved["payload"])
        result = {**payload, "content": [*payload["content"], *update["content"]]}
        service.db.execute("UPDATE research_outbox SET payload=:payload WHERE command_id=:command",
                           {"payload": encode(result), "command": command["command_id"]})
    return result


def refresh(service, snapshot):
    """A stopped Main adopts locations after organization, before resume CAS."""
    from . import ROLES
    run = service.store.require("research_runs", snapshot["spec"]["run_id"])
    if (run["actor"] not in (*ROLES, "SessionSpirit")
            or snapshot["status"] in {"completed", "failed", "cancelled", "cancelling"}):
        return snapshot
    update = notice(snapshot["messages"], snapshot["spec"],
                    service.store.require("research_sessions", run["session_id"]))
    if update is None:
        return snapshot
    return service.gateway.input(run["id"], update, f"input:{run['id']}:{update['message_id']}")
