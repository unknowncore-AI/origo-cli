"""Direct reading of retained sources through their existing domain owners."""
from copy import deepcopy
import json


READ_SOURCE_TOOL = {
    "name": "read_source",
    "description": (
        "Read a retained source directly, without starting a Knowledge inquiry. Copy its ref, "
        "then follow next_offset for more. Exact material refs select the original saved version; "
        "pointer selects a JSON field. Native observations and memory refs preserve their saved "
        "revision; original=true reads the selected original image block. Knowledge result refs "
        "select one task, source_run_id and section; map and task refs read their saved directory "
        "or current task status. Ordinary workspace paths use read or files."
    ),
    "input_schema": {
        "type": "object",
        "properties": {
            "ref": {"type": "object", "description": (
                "Copy the supplied exact ref. Source refs use origin/object_id/version_id or "
                "kind=native_observation, session_spirit_memory, long_memory_raw. Directory refs "
                "use kind=knowledge_result with task_id/source_run_id/section, "
                "kind=knowledge_map with map_kind/cursor, or kind=knowledge_task with task_id."
            )},
            "offset": {"type": "integer", "minimum": 0, "default": 0},
            "limit": {"type": "integer", "minimum": 1, "description": (
                "Page size in the source's existing units: bytes for materials/raw memory, "
                "characters for native/Spirit records, items for result directories."
            )},
            "pointer": {"type": "string", "description": "JSON Pointer within an exact Universe source."},
            "original": {"type": "boolean", "description": "Return the saved native image selected by ref.content_index."},
        },
        "required": ["ref"],
        "additionalProperties": False,
    },
}


def available(tools):
    if isinstance(tools, dict):
        tools = tools.get("tools", [])
    return any(tool.get("name") == "read_source" for tool in tools or [])


def name(tools=None):
    if available(tools):
        return "read_source"
    catalog = tools.get("tools", []) if isinstance(tools, dict) else tools or []
    names = {tool.get("name") for tool in catalog}
    return "research_read" if "research_read" in names and "knowledge" not in names else "knowledge"


def read_call(tools=None):
    reader = name(tools)
    if reader == "read_source":
        return "read_source(ref=...)"
    return "research_read(action=source, ref=...)" if reader == "research_read" else "knowledge(action=read, ref=...)"


def knowledge_arguments(arguments):
    """Translate only owned read handles; never infer a current source version."""
    ref = arguments.get("ref")
    if not isinstance(ref, dict):
        raise ValueError("read_source requires one retained ref object")
    options = {key: value for key, value in arguments.items() if key != "ref"}
    kind = ref.get("kind")
    if kind == "knowledge_result":
        if set(options) - {"offset", "limit"}:
            raise ValueError("Result directories accept offset and limit")
        return {"action": "result", **{key: ref[key] for key in ("task_id", "source_run_id", "section")}, **options}
    if kind == "knowledge_map":
        if set(options) - {"limit"}:
            raise ValueError("Knowledge maps continue with ref.cursor and limit")
        map_kind = ref.get("map_kind", "session")
        if map_kind not in ("session", "visible"):
            raise ValueError("Knowledge map_kind must be session or visible")
        return {"action": "map", "kind": map_kind, "cursor": ref.get("cursor"), **options}
    if kind == "knowledge_task":
        if options:
            raise ValueError("Task status requires only its ref")
        return {"action": "status", "task_id": ref["task_id"]}
    return {"action": "read", **arguments}


def arguments(read, tools=None):
    """Project a program-owned handle for the actual receiving tool catalog."""
    read = deepcopy(read)
    legacy = read if "action" in read else knowledge_arguments(read)
    if not available(tools):
        if (name(tools) == "research_read" and legacy.get("action") == "read"
                and legacy.get("ref", {}).get("kind") == "native_observation"):
            return {**legacy, "action": "source"}
        return legacy
    action = legacy.get("action")
    if action == "read":
        return {key: value for key, value in legacy.items() if key != "action"}
    if action == "result":
        return {"ref": {"kind": "knowledge_result", **{key: legacy[key] for key in
                ("task_id", "source_run_id", "section") if key in legacy}},
                **{key: legacy[key] for key in ("offset", "limit") if key in legacy}}
    if action == "map":
        return {"ref": {"kind": "knowledge_map", "map_kind": legacy.get("kind", "session"),
                        "cursor": legacy.get("cursor")},
                **({"limit": legacy["limit"]} if "limit" in legacy else {})}
    if action == "status":
        return {"ref": {"kind": "knowledge_task", "task_id": legacy["task_id"]}}
    raise ValueError("Only source, result, map and task-status reads have source handles")


def call_arguments(call):
    """Identify saved tool receipts across the old and current Main catalogs."""
    if call["name"] == "read_source":
        return knowledge_arguments(call["arguments"])
    value = call["arguments"]
    if call["name"] == "knowledge" and "action" not in value and "request" in value:
        return {**value, "action": "investigate"}
    return value


def receipt_arguments(call, message, value):
    if not isinstance(value, dict) or value.get("is_error"):
        return None
    if "error" in value and value.keys() <= {"error", "message", "next_action"}:
        return None
    if message.get("is_error") or message.get("provider_extensions", {}).get("is_error"):
        return None
    return call_arguments(call)


def handle(research_tools, run, call):
    from .tool_scope import check

    check(run["spec"], "read_source", call["arguments"])
    if set(call["arguments"]) - {"ref", "offset", "limit", "pointer", "original"}:
        raise ValueError("read_source accepts ref, offset, limit, pointer and original")
    request = knowledge_arguments(call["arguments"])
    result = research_tools._knowledge(run, {**call, "arguments": request})
    if request["action"] == "map":
        # A map's continuation and source links remain deterministic reads.
        result = deepcopy(result)
        value = json.loads(result["content"][0]["text"])
        for item in value.get("items", []):
            if item.get("read"):
                item["read"] = arguments(item["read"], run["spec"])
        if value.get("next_cursor") is not None:
            value["read"] = arguments({"action": "map", "kind": request["kind"],
                                       "cursor": value["next_cursor"]}, run["spec"])
        result["content"][0]["text"] = json.dumps(value, ensure_ascii=False)
    return result
