"""Main task management over the same durable owner used by HTTP and workers."""
from copy import deepcopy

from ._storage import identity
from .request_tool import request_fields
from .task_catalog import PAGE_SIZE, supported


ACTIONS = frozenset({"status", "wait", "input", "pause", "resume", "cancel", "continue", "result"})


def _message(task_id, arguments, command_id):
    if ("text" in arguments) == ("message" in arguments):
        raise ValueError("Provide either text or a native user message")
    if "text" in arguments:
        text = arguments["text"]
        if not isinstance(text, str) or not text.strip():
            raise ValueError("Task input text must be nonempty")
        message = {"role": "user", "content": [{"type": "text", "text": text}]}
    else:
        message = deepcopy(arguments["message"])
        if not isinstance(message, dict) or set(message) - {"message_id", "role", "content"}:
            raise ValueError("Task input accepts user content, not tool calls or execution configuration")
        message.setdefault("role", "user")
    message.setdefault("message_id", "knowledge-input:" + identity([task_id, command_id]))
    if not isinstance(message["message_id"], str) or not message["message_id"].strip():
        raise ValueError("message_id must be nonempty text")
    return message


def handle(service, research, spec, call):
    arguments = call["arguments"]
    action, task_id = arguments.get("action"), arguments.get("task_id")
    if action not in ACTIONS or not isinstance(task_id, str) or not task_id.strip():
        raise ValueError("Knowledge task management requires a supported action and task_id")
    allowed = {"action", "task_id", "detail"}
    if action in {"input", "continue"}:
        allowed.update({"text", "message"})
    if action == "continue":
        allowed.add("source_run_id")
    if action == "result":
        allowed.update({"source_run_id", "section", "offset", "limit"})
    unexpected = set(arguments) - allowed
    if unexpected:
        raise ValueError(f"knowledge {action} does not accept {', '.join(sorted(unexpected))}; "
                         f"use {', '.join(sorted(allowed))}")
    tasks = service.tasks()
    domain = spec["domain"]
    owner = {"scope": spec["scope"], "session_id": domain.get("session_id")}
    direct = call.get("name") == "knowledge" and any(request_fields(tool) for tool in spec.get("tools", []))
    read = tasks.context
    if action in {"status", "wait"}:
        read = tasks.status if direct else tasks.get
    options = {"catalog_limit": PAGE_SIZE} if action == "status" and not direct and supported(spec) else {}
    try:
        value = read(task_id, **owner, **options)
    except KeyError:
        from ..core.run_identity import registered
        if not owner["session_id"] or not registered(research, owner["session_id"], spec):
            raise
        owner["scope"] = tasks.session_scope(task_id, **owner)
        value = read(task_id, **owner, **options)
    from ..preparatory_work import includes
    if not includes(research, owner["session_id"], domain.get("loop_id"), value["loop_id"]):
        raise KeyError(task_id)
    if action == "result":
        return tasks.result(task_id, **owner, source_run_id=arguments.get("source_run_id"),
                            section=arguments.get("section"), offset=arguments.get("offset", 0),
                            limit=arguments.get("limit", 20))
    if action in {"status", "wait"}:
        if value.get("result_ref") is not None:
            return {**value, **owner} if direct and action == "wait" else value
        if action == "wait" and value.get("pending_control"):
            return None
        from .dependencies import model_blockers
        blocked = model_blockers(service, value, research=research)
        if blocked:
            return {**value, "blocked": blocked}
        if direct and (value["status"] == "paused" or value.get("waiting_reason") in {"budget", "budget_group"}):
            return value
        return value if action == "status" else None
    if not isinstance(call.get("tool_call_id"), str) or not call["tool_call_id"].strip():
        raise ValueError("Task commands require the native tool_call_id")
    command_id = spec["run_id"] + ":" + call["tool_call_id"]
    if action in {"pause", "resume", "cancel"}:
        result = tasks.control(task_id, action, command_id=command_id, **owner)
    else:
        message = _message(task_id, arguments, command_id)
        if action == "continue":
            result = tasks.continue_task(task_id, message, command_id=command_id,
                                         source_run_id=arguments.get("source_run_id"), **owner)
        else:
            result = tasks.input(task_id, message, command_id=command_id, **owner)
    if direct:
        return {"accepted": action, **{name: result[name] for name in (
            "task_id", "run_id", "planned_run_id", "status", "waiting_reason", "error", "pending_input_count")
            if name in result}}
    return result
