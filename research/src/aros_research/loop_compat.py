"""Read prior Agent Loop metadata without changing research text or identities."""
FIELDS = {
    "cycle": "loop",
    "cycle_id": "loop_id", "current_cycle": "current_loop", "cycles": "loops",
    "cycle_status": "loop_status", "cycle_max_steps": "loop_max_steps",
    "source_cycle_id": "source_loop_id", "cycle_completed": "loop_completed",
    "next_cycle_id": "next_loop_id",
    "cycle_context": "loop_context", "initial_cycle_status": "initial_loop_status",
}
OPERATIONS = {"start_cycle": "start_loop", "cycles": "loops"}
EVENTS = {"cycle_started": "loop_started", "cycle_start": "loop_start"}
LOOP_STARTED_KINDS = "('loop_started','cycle_started')"
# These are owned envelopes. Message bodies, tool arguments, Meta-Traces and
# retained sources remain original, including any scientific use of these words.
CHILDREN = {"domain", "parent", "spec", "snapshot", "handoff", "condition", "observed",
            "budget", "changes", "loop", "loop_context", "authorization", "session", "request", "terminal_review"}
COLLECTIONS = {"loops", "steps", "runs", "items", "pending_commits", "support"}
HTTP_CHILDREN = CHILDREN - {"domain", "spec", "snapshot", "request"}


def metadata(value):
    if not isinstance(value, dict):
        return value
    result = dict(value)
    for old, new in FIELDS.items():
        if old in result:
            result.setdefault(new, result[old])
            del result[old]
    if isinstance(result.get("action"), str) and result["action"] in OPERATIONS:
        result["action"] = OPERATIONS[result["action"]]
    for key in CHILDREN:
        if key in result:
            result[key] = metadata(result[key])
    for key in COLLECTIONS:
        if isinstance(result.get(key), list):
            result[key] = [metadata(item) for item in result[key]]
    return result


def public_aliases(value):
    """HTTP-only compatibility for installed clients using the earlier names."""
    if isinstance(value, list):
        return [public_aliases(item) for item in value]
    if not isinstance(value, dict):
        return value
    result = dict(value)
    for key in HTTP_CHILDREN | COLLECTIONS:
        if key in result:
            result[key] = public_aliases(result[key])
    for old, new in FIELDS.items():
        if new in result:
            result[old] = result[new]
    return result


def start_fields(payload):
    """Retain the delivery intent of older clients without replaying a second goal."""
    fields = dict(payload)
    fields.pop("task", None)
    if fields.pop("delivery_task", None):
        fields.setdefault("delivery", True)
    return fields


def command_request(operation, request):
    result = metadata(request)
    if OPERATIONS.get(operation, operation) == "start_loop" or (
        operation == "session_action" and result.get("action") in {"start_loop", "continue_research"}
    ):
        return start_fields(result)
    return result
