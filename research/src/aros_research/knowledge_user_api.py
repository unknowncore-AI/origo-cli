"""User-owned Knowledge configuration and durable material work."""
from __future__ import annotations

from .api import ApiError


ROUTES = {"configuration", "tasks", "maps"}


def dispatch(application, knowledge, method, parts, query, payload, command_id, scope):
    section = parts[1]
    if section == "configuration" and len(parts) == 2:
        configuration = knowledge.user_configuration()
        if method == "GET":
            return configuration.get(scope)
        if method == "POST":
            result = configuration.configure(scope, command_id=command_id, **payload)
            application.wake(None)
            return result
    if section not in {"tasks", "maps"}:
        raise ApiError(404, "not_found", "No such user Knowledge endpoint")
    tasks = knowledge.user_tasks()
    if section == "tasks" and len(parts) == 2 and method == "POST":
        if set(payload) != {"kind", "request"} or payload["kind"] != "organize":
            raise ValueError("Create an organization task with kind and its selected-material request")
        from .knowledge.organization_selection import request, resolve
        selection = request(payload["request"])
        try:
            tasks.get(command_id, scope=scope)
        except KeyError:
            resolve(knowledge, selection["materials"], scope)
        result = tasks.prepare(scope=scope, operation_id=command_id, kind="organize", request=selection)
        application.wake(None)
        return result
    if section == "tasks" and len(parts) == 4 and parts[3] == "batches" and method == "GET":
        return tasks.batches(parts[2], scope=scope,
            before=int(query["before"][0]) if "before" in query else None,
            limit=int(query.get("limit", ["50"])[0]))
    if len(parts) == 2 and method == "GET":
        return tasks.list(scope=scope,
            before=int(query["before"][0]) if "before" in query else None,
            limit=int(query.get("limit", ["50"])[0]),
            kind="map" if section == "maps" else query.get("kind", [None])[0],
            status=query.get("status", [None])[0])
    if section == "maps" and len(parts) == 2 and method == "POST":
        from .knowledge.library_maps import prepare_task
        result = prepare_task(knowledge, scope=scope, operation_id=command_id, **payload)
        application.wake(None)
        return result
    if len(parts) >= 3:
        current = tasks.get(parts[2], scope=scope)
        if section == "maps" and current["kind"] != "map":
            raise KeyError(parts[2])
        if len(parts) == 3 and method == "GET":
            return current
        if section == "tasks" and len(parts) == 4 and parts[3] in {"pause", "cancel", "resume"} and method == "POST":
            if payload:
                raise ValueError("Controls retain the saved task request")
            result = (tasks.continue_task(parts[2], scope=scope, command_id=command_id) if parts[3] == "resume" else
                      tasks.control(parts[2], parts[3], scope=scope, command_id=command_id))
            application.wake(None)
            return result
    raise ApiError(404, "not_found", "No such user Knowledge endpoint")
