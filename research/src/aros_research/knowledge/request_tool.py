"""Main delegates an information need; Knowledge owns its implementation."""
from copy import deepcopy
import json

from .. import source_tools


KNOWLEDGE_REQUEST_TOOL = {
    "name": "knowledge",
    "description": (
        "Start a new Knowledge assignment to obtain information, data or files. Describe what is needed, "
        "why it matters and the desired result in request. Knowledge handles local and online discovery, "
        "acquisition, reading, comparison and organization, then returns findings, sources and saved files. "
        "Supply known sources or context when useful. By default wait for the contribution; "
        "background=true returns immediately and delivers it when ready. "
        "For an existing task's status or saved results, call read_source with the returned read arguments."
    ),
    "input_schema": {
        "type": "object",
        "properties": {
            "request": {"type": "string", "minLength": 1,
                        "description": "The information or material needed, its research purpose and the desired result."},
            "sources": {"type": "array", "items": {"oneOf": [{"type": "string"}, {"type": "object"}]},
                        "description": "Optional starting URLs, workspace paths or retained source references."},
            "context": {"type": "array", "items": {"type": "object"},
                        "description": "Optional native content blocks, such as source excerpts or images. Current research goals are supplied automatically."},
            "background": {"type": "boolean",
                           "description": "Continue other research while Knowledge works and delivers the saved contribution."},
        },
        "required": ["request"],
        "additionalProperties": False,
    },
}


def is_request(spec):
    for tool in spec.get("tools", []):
        if tool.get("name") == "knowledge":
            fields = tool.get("input_schema", {}).get("properties", {})
            return "request" in fields and "action" not in fields
    return False


def delegated_call(call):
    """Translate this public contract into the existing durable task operation."""
    arguments = call["arguments"]
    if set(arguments) - {"request", "sources", "context", "background"}:
        raise ValueError("Knowledge accepts request and optional sources, context and background")
    request = arguments.get("request")
    if not isinstance(request, str) or not request.strip():
        raise ValueError("Describe the information or material needed in request")
    return {**call, "arguments": {
        "action": "investigate", "question": request,
        **{name: deepcopy(arguments[name]) for name in ("sources", "context", "background") if name in arguments},
    }}


def contribution(result, spec):
    """Expose a task read handle without adding task-management arguments."""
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
