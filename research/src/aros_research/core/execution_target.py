from copy import deepcopy
import json

from .store import encode


def validate(value):
    if not isinstance(value, dict) or set(value) - {"backend_id", "network_connection_id"}:
        raise ValueError("Execution target accepts backend_id and network_connection_id")
    if any(not isinstance(item, str) or not item.strip() for item in value.values()):
        raise ValueError("Execution target identifiers must be nonempty strings")
    return deepcopy(value)


def read(service, session_id):
    session = service.store.require("research_sessions", session_id)
    return json.loads(session["execution_target"])


def configure(service, session_id, value):
    target = validate(value)
    with service.store.transaction(session_id):
        service.lifecycle.ensure_active("session", session_id)
        if read(service, session_id) != target:
            service.db.execute("UPDATE research_sessions SET execution_target=:target WHERE id=:id",
                               {"target": encode(target), "id": session_id})
            service.store.event(session_id, "execution_target_updated", target)
    return target
