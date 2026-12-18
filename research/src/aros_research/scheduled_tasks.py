"""Deliver scheduled instructions through the existing Session and reply owners."""
import json

from .core.service import nonempty
from .ttcs import Conflict
from .views import conversation


TEMPLATE_FIELDS = {"model", "mode", "instructions", "max_steps", "max_total_tokens", "context_policy"}


def execute(application, service, *, command_id, scope, workspace_root, text,
            session_id=None, template=None):
    nonempty(command_id, "command_id")
    nonempty(text, "text")
    if session_id is None:
        if not isinstance(template, dict) or not isinstance(template.get("model"), dict):
            raise ValueError("A new scheduled Session needs a model configuration")
        if template.keys() - TEMPLATE_FIELDS:
            raise ValueError("Session template supports model, mode, instructions, budget and context policy")
        create_command = command_id + ":session"
        prior = service.store.one("SELECT operation,request FROM research_commands WHERE id=:id",
                                  {"id": create_command})
        # Replay the original catalog after a lost creation response. Installed
        # extensions may have changed while the occurrence was being retried.
        tools = (json.loads(prior["request"]).get("tools")
                 if prior and prior["operation"] == "create_session" else application.default_tools())
        created = service.create_session(text, scope=scope, workspace_root=workspace_root,
            **template, tools=tools, tool_policy="host", command_id=create_command,
            include_snapshot=False)
        session_id = created["id"]
        original = service.store.one("""SELECT id FROM research_messages
            WHERE session_id=:session AND actor='human' AND kind='original_goal'
            ORDER BY seq LIMIT 1""", {"session": session_id})
        message_id = original["id"]
    else:
        if template is not None:
            raise ValueError("An existing Session keeps its own model and research settings")
        with service.store.transaction(session_id, command_id=command_id + ":message"):
            session = service.store.require("research_sessions", session_id)
            if json.loads(session["scope"]) != scope:
                raise ValueError("The scheduled task belongs to a different research scope")
            service.lifecycle.ensure_active("session", session_id)
            if session["cancelled"]:
                raise Conflict("This Session is cancelled; choose an active Session or a new Session")
            message = service.message(session_id, text, command_id=command_id + ":message")
            message_id = message["id"]

    service.response_to_message(session_id, message_id, command_id="reply:" + message_id)
    application.wake(session_id)
    message = conversation(service, session_id, message_ids=[message_id], include_work=False)["items"][0]
    reply = message["reply"]
    return {"kind": "research", "operation": "task", "command_id": command_id,
            "session_id": session_id, "message_id": message_id,
            "run_id": reply.get("run_id") if reply else None, "reply": reply}
