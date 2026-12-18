"""Research tool delivery uses Harness call identities and domain-owned state."""
from __future__ import annotations

from collections.abc import Callable
from contextlib import nullcontext
from hashlib import sha256
from http.client import HTTPException
import json
from typing import TYPE_CHECKING, Any
from urllib.error import URLError

from .harness import RunGateway
from .client import HarnessError
from .continuation_errors import category
from .knowledge import UniverseError
from .storage.config import local_path
from .storage.locks import OperationBusy, operation_lock

if TYPE_CHECKING:
    from aros_protocol import RunControlState, RunSnapshot, ToolCall, ToolResult


def pending_tools(snapshot: RunSnapshot) -> list[ToolCall]:
    external = set(snapshot["spec"].get("external_tools", []))
    completed = {
        message["tool_call_id"]
        for message in snapshot["messages"]
        if message["role"] == "tool" and message.get("tool_call_id")
    }
    return [
        call
        for message in snapshot["messages"]
        if message["role"] == "assistant"
        for call in message.get("tool_calls", [])
        if call["name"] in external and call["tool_call_id"] not in completed
    ]


ToolHandler = Callable[[dict[str, Any], dict[str, Any]], dict[str, Any] | None]


def can_advance_tools(state: RunControlState | RunSnapshot) -> bool:
    return (
        (state["status"] in {"ready", "running"}
         or (state["status"] == "waiting" and state.get("waiting_reason") in {
             "external_tools", "human", "mcp_input", "mcp_reconnect", "uncertain_tool"}))
        and state.get("domain_status") not in {"paused", "cancelled"}
        and state.get("interruption") is None
    )


class ExternalTools:
    def __init__(self, gateway: RunGateway, handlers: dict[str, ToolHandler], *, state_path=None):
        self.gateway = gateway
        self.handlers = dict(handlers)
        self.state_path = state_path

    def _ownership(self, run_id, call_id):
        if self.state_path is None:
            return nullcontext(lambda: None)
        key = json.dumps([run_id, call_id], ensure_ascii=True, separators=(",", ":"))
        path = local_path(self.state_path).with_suffix(".tool-calls") / sha256(key.encode()).hexdigest()
        return operation_lock(self.state_path, path, "research-tool-call", key, blocking=False)

    def advance(self, snapshot: RunSnapshot, *, admitted_calls: list[ToolCall] | None = None,
                observations=None) -> list[str]:
        if not can_advance_tools(snapshot):
            return []
        candidates = {call["tool_call_id"] for call in pending_tools(snapshot)}
        if not candidates:
            return []
        delivered = []
        failure = None
        run_id = snapshot["spec"]["run_id"]
        calls = self.gateway.pending_tools(run_id) if admitted_calls is None else admitted_calls
        for call in calls:
            if call["tool_call_id"] not in candidates:
                continue
            owned = False
            try:
                with self._ownership(run_id, call["tool_call_id"]) as check:
                    owned = True
                    if self.state_path is not None:
                        call = next((pending for pending in self.gateway.pending_tools(run_id)
                                     if pending["tool_call_id"] == call["tool_call_id"]), None)
                        if call is None:
                            continue
                    if observations is not None and call["tool_call_id"] in observations.held_calls():
                        continue
                    state = self.gateway.state(run_id)
                    if not can_advance_tools(state):
                        break
                    try:
                        if self._call(snapshot, call, check):
                            delivered.append(call["tool_call_id"])
                    except Exception as error:
                        check()
                        if observations is not None and observations.record(state, call, error):
                            continue
                        if failure is None:
                            failure = error
            except OperationBusy:
                if owned:
                    raise
                continue
        if failure is not None:
            raise failure
        return delivered

    def _call(self, snapshot: RunSnapshot, call: ToolCall, check: Callable[[], None]) -> bool:
        run_id = snapshot["spec"]["run_id"]
        handler = self.handlers.get(call["name"])
        check()
        try:
            if handler is None:
                result = {"tool_call_id": call["tool_call_id"], "is_error": True,
                          "content": [{"type": "text", "text": json.dumps({
                              "error": "tool_unavailable",
                              "message": f"Tool '{call['name']}' is unavailable in the current research service."})}]}
            else:
                result = handler(snapshot, call)
        except UniverseError as exc:
            action = call["arguments"].get("action")
            read_timeout = (exc.code == "timeout" and (call["name"] == "read_source"
                or (call["name"] == "knowledge" and action in {"find", "query", "read", "history", "related", "entries"})))
            if exc.code not in {"not_found", "invalid_request", "conflict"} and not read_timeout:
                raise
            detail = {"error": exc.code, "message": str(exc)}
            if read_timeout:
                lookup = call["name"] == "knowledge" and action in {"find", "query"}
                detail["message"] = "Knowledge lookup timed out." if lookup else "Source read timed out."
                detail["next_action"] = ("Read a known source ref or use a more specific query." if lookup
                                         else "Retry this read or continue with another saved source.")
            result = {"tool_call_id": call["tool_call_id"], "is_error": True,
                      "content": [{"type": "text", "text": json.dumps(detail)}]}
        except (ValueError, KeyError) as exc:
            result = {"tool_call_id": call["tool_call_id"], "is_error": True,
                      "content": [{"type": "text", "text": json.dumps({"error": str(exc)})}]}
        if result is not None:
            if result["tool_call_id"] != call["tool_call_id"]:
                raise ValueError("Research result belongs to another tool call")
            check()
            try:
                self.gateway.tool_result(run_id, result,
                                         f"research-result:{run_id}:{call['tool_call_id']}")
            except (HarnessError, URLError, TimeoutError, ConnectionError, HTTPException) as error:
                if not (isinstance(error, HarnessError) and error.status == 409) and category(error) != "network":
                    raise
                try:
                    current = self.gateway.get(run_id)
                except (HarnessError, URLError, TimeoutError, ConnectionError, HTTPException) as confirmation_error:
                    raise error from confirmation_error
                if current["spec"]["run_id"] != run_id or not any(
                        message.get("role") == "tool" and message.get("tool_call_id") == call["tool_call_id"]
                        for message in current["messages"]):
                    raise
        return result is not None
