"""Finite Knowledge task routes; execution stays with the central worker."""
from copy import deepcopy

from .api import ApiError
from .knowledge._storage import identity


def _one(query, name, default=None):
    values = query.get(name)
    if values is None:
        return default
    if len(values) != 1:
        raise ValueError(name + " must be provided once")
    return values[0]


def _message(task_id, payload, command_id):
    if ("text" in payload) == ("message" in payload):
        raise ValueError("Provide either text or a native user message")
    if "text" in payload:
        if not isinstance(payload["text"], str) or not payload["text"].strip():
            raise ValueError("Task input text must be nonempty")
        message = {"role": "user", "content": [{"type": "text", "text": payload["text"]}]}
    else:
        message = deepcopy(payload["message"])
        if not isinstance(message, dict) or set(message) - {"message_id", "role", "content"}:
            raise ValueError("Task input accepts user content, not tool calls or execution configuration")
        message.setdefault("role", "user")
    message.setdefault("message_id", "knowledge-input:" + identity([task_id, command_id]))
    if not isinstance(message["message_id"], str) or not message["message_id"].strip():
        raise ValueError("message_id must be nonempty text")
    return message


def handles(knowledge, method, parts, query, scope):
    """Default maintenance task lists/resume keep their existing router."""
    if parts[:2] != ["knowledge", "tasks"]:
        return False
    if len(parts) == 2:
        return method == "GET" and _one(query, "kind") == "agent"
    if len(parts) == 4:
        return parts[3] in {"events", "input", "control", "continue", "result"}
    if len(parts) != 3 or method != "GET":
        return False
    tasks = knowledge.tasks()
    if "session_id" in query:
        try:
            tasks.session_scope(parts[2], scope=scope, session_id=_one(query, "session_id"))
        except KeyError:
            return False
        return True
    return tasks.has(parts[2], scope=scope)


def dispatch(knowledge, method, parts, query, payload, command_id, scope, *, application=None):
    if parts == ["knowledge", "tasks"] and method == "GET" and _one(query, "kind") == "agent":
        if payload:
            raise ValueError("Task lists do not accept a request body")
        options = {"session_id": _one(query, "session_id")} if "session_id" in query else {}
        return knowledge.tasks().list(scope=scope, before=int(_one(query, "before")) if "before" in query else None,
                                      limit=int(_one(query, "limit", 50)), **options)
    if len(parts) not in {3, 4} or parts[:2] != ["knowledge", "tasks"]:
        raise ApiError(404, "not_found", "No such Knowledge task endpoint")
    task_id, tasks = parts[2], knowledge.tasks()
    # Exact task reads follow the current Session back to its original task owner.
    # Lists and control commands retain their explicitly requested scope.
    if (method == "GET" and (len(parts) == 3 or parts[3] in {"events", "result"})
            and "session_id" in query and application is not None):
        from .knowledge.activity_access import human_session_scope
        session_id = _one(query, "session_id")
        with application.service() as research:
            human_session_scope(research, scope, session_id, exact_scope=knowledge.exact_scope)
        scope = tasks.session_scope(task_id, scope=scope, session_id=session_id)
    session_id = tasks.session_for(task_id, scope=scope)
    requested = payload.get("session_id", _one(query, "session_id", session_id))
    if requested != session_id or ("session_id" in payload and "session_id" in query
                                   and payload["session_id"] != _one(query, "session_id")):
        raise KeyError(task_id)
    owner = {"scope": scope, "session_id": session_id}
    body = {key: value for key, value in payload.items() if key != "session_id"}
    if method == "GET":
        if body:
            raise ValueError("Task reads do not accept a request body")
        if len(parts) == 3:
            limit = int(_one(query, "catalog_limit")) if "catalog_limit" in query else None
            return tasks.get(task_id, **owner, catalog_limit=limit)
        if parts[3] == "events":
            return tasks.events(task_id, **owner, after=int(_one(query, "after", 0)), limit=int(_one(query, "limit", 50)))
        if parts[3] == "result":
            return tasks.result(task_id, **owner, source_run_id=_one(query, "source_run_id"),
                                section=_one(query, "section"), offset=int(_one(query, "offset", 0)),
                                limit=int(_one(query, "limit", 20)))
    if method == "POST" and len(parts) == 4 and parts[3] in {"input", "control", "continue"}:
        if not isinstance(command_id, str) or not command_id.strip():
            raise ValueError("A task command requires command_id")
        if parts[3] == "control":
            if set(body) != {"action"}:
                raise ValueError("Task control accepts action only")
            return tasks.control(task_id, body["action"], command_id=command_id, **owner)
        allowed = {"text", "message", *({"source_run_id"} if parts[3] == "continue" else set())}
        if set(body) - allowed:
            raise ValueError("Task input accepts text/message and the continuation source, not Run configuration")
        message = _message(task_id, body, command_id)
        if parts[3] == "continue":
            return tasks.continue_task(task_id, message, command_id=command_id, source_run_id=body.get("source_run_id"), **owner)
        return tasks.input(task_id, message, command_id=command_id, **owner)
    raise ApiError(404, "not_found", "No such Knowledge task endpoint")
