"""Main delegates an information need; Knowledge owns its implementation."""
from copy import deepcopy
import json

from .. import source_tools


KNOWLEDGE_REQUEST_TOOL = {
    "name": "knowledge",
    "description": (
        "Delegate discovery, reading and comparison of information, data or files. Send request to wait for "
        "a contribution, or add background=true to continue independent work and receive it when ready. "
        "For an existing assignment give action and task_id. Use status for progress, wait when you need the "
        "result now, input to correct ongoing work, pause, resume or cancel to control it, and continue to "
        "follow up on a saved result. Open saved results and original sources with read_source."
    ),
    "input_schema": {
        "type": "object",
        "properties": {
            "action": {"type": "string", "enum": ["investigate", "status", "wait", "input", "pause", "resume",
                                                   "cancel", "continue"],
                       "description": "Defaults to investigate for a new request."},
            "request": {"type": "string", "minLength": 1,
                        "description": "The information or material needed, its research purpose and the desired result."},
            "sources": {"type": "array", "items": {"oneOf": [{"type": "string"}, {"type": "object"}]},
                        "description": "Optional starting URLs, workspace paths or retained source references."},
            "context": {"type": "array", "items": {"type": "object"},
                        "description": "Optional native content blocks, such as source excerpts or images. Current research goals are supplied automatically."},
            "background": {"type": "boolean",
                           "description": "Continue other research while Knowledge works and delivers the saved contribution."},
            "task_id": {"type": "string", "minLength": 1, "description": "The existing assignment to address."},
            "text": {"type": "string", "minLength": 1, "description": "Required correction for input or follow-up for continue."},
            "source_run_id": {"type": "string", "minLength": 1,
                              "description": "For continue, the run_id of the saved result, or planned_run_id if it never started."},
        },
        "additionalProperties": False,
    },
}


def request_fields(tool):
    fields = tool.get("input_schema", {}).get("properties", {})
    return fields if tool.get("name") == "knowledge" and "request" in fields else None


def delegated_call(call, fields=None):
    arguments = call["arguments"]
    if fields is not None:
        unexpected = set(arguments) - fields.keys()
        if unexpected:
            raise ValueError(f"Knowledge does not accept {', '.join(sorted(unexpected))} in this Run")
    action = arguments.get("action", "investigate")
    if action != "investigate":
        if not fields or action not in fields.get("action", {}).get("enum", []):
            raise ValueError("Choose an available Knowledge assignment action")
        return {**call, "name": "knowledge"}
    if set(arguments) - {"action", "request", "sources", "context", "background"}:
        raise ValueError("Knowledge accepts request and optional sources, context and background")
    request = arguments.get("request")
    if not isinstance(request, str) or not request.strip():
        raise ValueError("Describe the information or material needed in request")
    return {**call, "arguments": {
        "action": "investigate", "question": request,
        **{name: deepcopy(arguments[name]) for name in ("sources", "context", "background") if name in arguments},
    }}


def contribution(result, spec):
    if result is None:
        return None
    result = deepcopy(result)
    body = result["content"][0]
    value = json.loads(body["text"])
    if isinstance(value, dict) and value.get("task_id"):
        value["read_tool"] = source_tools.name(spec)
        value["read"] = source_tools.arguments({"action": "status", "task_id": value["task_id"]}, spec)
        body["text"] = json.dumps(value, ensure_ascii=False)
    return result
