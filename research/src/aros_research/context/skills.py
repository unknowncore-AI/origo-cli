import json
import logging

from aros_extensions.tools import MAX_READ_PAGE_BYTES
from aros_research import extensions


def writing_guidance(session, run_id):
    if session["mode"] != "writing":
        return None
    try:
        root = extensions.extension_root(session["workspace_root"])
        if not (root / "extensions.sqlite3").exists():
            return None
    except extensions.PackageError:
        return None
    result = extensions.handle_extension_call(session["workspace_root"], {
        "name": "extensions", "tool_call_id": "context-writing-guidance",
        "arguments": {"action": "read", "kind": "skill", "name": "research-writing",
                      "path": "SKILL.md", "limit": MAX_READ_PAGE_BYTES},
    }, run_id=run_id, working_directory=session.get("working_directory") or ".")
    if result["is_error"]:
        logging.getLogger(__name__).debug("Writing guidance unavailable for Run %s", run_id)
        return None
    return json.loads(result["content"][0]["text"])
