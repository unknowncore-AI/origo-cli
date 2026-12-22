"""Domain tool effects respect the same write area as native execution."""
from copy import deepcopy
from pathlib import PurePosixPath

from .extensions import SOURCE_READ_ACTIONS


READ_ACTIONS = {
    "knowledge": {"providers", "find", "read", "entries", "history", "related", "query", "search", "map", "status", "wait", "library", "annotations", "collection", "cite", "citation_styles"},
    "extensions": {"catalog", "discover", "list_files", "read", "bundled", "runtime", *SOURCE_READ_ACTIONS},
    "ttcs": {"read", "status", "wait"},
    "remote_compute": {"targets", "stat", "list", "read", "download"},
}


def restricted(spec, root="."):
    policy = spec.get("write_scope")
    return policy is not None and not any(PurePosixPath(root).is_relative_to(PurePosixPath(allowed))
                                         for allowed in policy["roots"])


def check(spec, name, arguments, *, research=None):
    fields = {}
    for tool in spec.get("tools", []):
        if tool.get("name") == name:
            fields = tool.get("input_schema", {}).get("properties", {})
            actions = fields.get("action", {}).get("enum")
            if actions is not None and arguments.get("action") not in actions:
                raise ValueError(f"{name}({arguments.get('action')}) is not available in this Run's tool catalog.")
            if name == "ttcs" and arguments.get("action") == "report":
                return  # Feedback goes to the owner of this Run and writes no shared files.
            break
    shared_write = (name in READ_ACTIONS and arguments.get("action") not in READ_ACTIONS[name]) or (
        name == "files" and arguments.get("action") == "upload") or (
        name == "knowledge" and arguments.get("action") == "collection"
        and arguments.get("collection_action", "list") not in {"read", "list"})
    if restricted(spec, "Knowledge" if name == "knowledge" else ".") and shared_write:
        if (name == "knowledge" and arguments.get("action") == "investigate"
                and "request" in fields and research is not None):
            from .support_parent import memory_run
            run = research.store.one("SELECT kind,actor FROM research_runs WHERE id=:run AND session_id=:session",
                                     {"run": spec["run_id"], "session": spec["domain"].get("session_id")})
            if run and memory_run(run):
                return
        raise ValueError(f"{name}({arguments.get('action')}) updates shared research assets outside this Run's write area. "
                         "Keep this contribution in the assigned area and return it to Main for shared publication.")


def catalog(spec, tools):
    if not restricted(spec):
        return tools
    result = []
    for tool in tools:
        if tool["name"] == "knowledge" and not restricted(spec, "Knowledge"):
            result.append(tool)
            continue
        allowed = READ_ACTIONS.get(tool["name"])
        if tool["name"] == "files":
            tool = deepcopy(tool)
            action = tool["input_schema"]["properties"]["action"]
            action["enum"] = [value for value in action["enum"] if value != "upload"]
        if allowed is not None:
            if tool["name"] == "knowledge":
                from .knowledge.operations import project_tool
                tool = deepcopy(tool)
                collection = tool["input_schema"]["properties"].get("collection_action")
                if collection is not None:
                    collection["enum"] = [action for action in collection["enum"] if action in {"list", "read"}]
                tool = project_tool(tool, actions=allowed)
            elif tool["name"] == "extensions":
                from .extension_actions import projected_tool
                tool = projected_tool(tool, actions=allowed)
            elif tool["name"] == "ttcs":
                from .ttcs.results import reader_tool
                tool = reader_tool(tool, allowed)
            else:
                tool = deepcopy(tool)
                action = tool["input_schema"]["properties"]["action"]
                action["enum"] = [value for value in action["enum"] if value in allowed]
                tool["description"] = {
                    "ttcs": "Read retained research contributions and their source records.",
                    "remote_compute": "Inspect remote servers and files. Download selected files into this contribution's local write area. Main submits remote computation and remote writes.",
                }[tool["name"]]
        result.append(tool)
    return result
