"""Memory tasks use the Session's public tools and durable native observations."""
from copy import deepcopy
import json

from aros_research.context.compiler import native_observations, text_message
from aros_research.context.meta_trace import result_text
from aros_research.ttcs import NotReady


def declared_source(message, run_id):
    if message.get("message_id") != run_id + ":sources" or message.get("role") != "user":
        return False
    try:
        body = json.loads(message["content"][0]["text"])
    except (KeyError, IndexError, TypeError, ValueError):
        return False
    # Legacy mixed task/source messages remain protected, not retroactively declared.
    return isinstance(body, dict) and "raw_sources" in body and not ({"goal", "question"} & body.keys())


def source_message_ids(snapshot, declared=(), *, matches=None):
    """The owner supplies ancestry declarations; a suffix alone is never trusted."""
    own = [message for message in snapshot["spec"]["messages"]
           if declared_source(message, snapshot["spec"]["run_id"])]
    trusted = {message["message_id"]: message for message in [*declared, *own]}
    return [message["message_id"] for message in snapshot.get("messages", [])
            if message["message_id"] in trusted and (
                matches(message, trusted[message["message_id"]]) if matches is not None
                else message == trusted[message["message_id"]])]


TASK_GUIDANCE = """This is a finite research-memory task over the supplied source cut.
Use the inherited tools to inspect exact sources, resolve ambiguities and correct
your reading before completing the requested narrative. A reference is an access
path, not evidence that its content was read. Additional readings do not extend
the program's declared coverage. Preserve original human corrections, conditions,
failed routes and useful unfinished ideas. Do not repeat completed research tools.
Use working_directory for draft notes and intermediate files. memory_directory
locates shared memory inputs; its Navigator/*.md modules are published by the
Memory owner from your final response. Drafts are not automatically published.
The supplied locations are ordinary paths relative to your current directory,
usable unchanged in file tools, Shell and Python. research_root locates the
whole user research space; the source research has its own working directory.
Progress.md and tracer/graph.json, when present under memory_directory, are Tracer's
human-oriented interpretation. Read them only as a small optional reference;
original research remains the evidence and defines this task's coverage. Your
memory work continues independently when those files are absent.
The final response is the complete requested memory, not a promise to organize it.
Finish this task when its contribution is complete; do not start a new research
goal or keep an autonomous loop running after completion.
"""


def public_tools(catalog):
    if isinstance(catalog, str):
        catalog = json.loads(catalog)
    return [deepcopy(tool) for tool in catalog
            if tool["name"] not in {"active", "ask", "session", "communication"}]


def work_directory(config, module):
    if config.get("tools") and config.get("memory_directory"):
        return config["memory_directory"].rstrip("/") + "/Navigator/workspace/" + module
    return config["working_directory"]


def execution(service, session):
    """Inherit public capabilities, excluding Main-only conversation/control."""
    from aros_research.workspace_layout import support_directory
    from aros_research.core.context_policy import configuration

    tools = public_tools(session["tools"])
    root = support_directory(session["id"], "memory", session_root=session.get("session_directory"))
    working = root + "/Navigator/workspace"
    result = {"tools": tools,
              "external_tools": [tool["name"] for tool in tools if tool["name"] in {"knowledge", "read_source", "extensions", "ttcs"}],
              "working_directory": working, "memory_directory": root,
              "source_working_directory": session["working_directory"],
              "write_scope": {"roots": [working]},
              "context_policy": configuration(service, session["id"])["context_policy"]}
    return result


def has_work(snapshot):
    # A successor's inherited actions/results also forbid raw-only repartition.
    return any(message["role"] in {"assistant", "tool"}
               for messages in (snapshot["spec"]["messages"], snapshot.get("messages", [])) for message in messages)


def completed_text(snapshot):
    """A repair's inherited candidate is not output from the new Run."""
    return result_text({**snapshot, "messages": native_observations(snapshot)})


def source_read(snapshot):
    """Reference the retained batch input, including an explicit repair's prefix."""
    from aros_research.context.native_source import reference
    from aros_research.source_tools import arguments
    if snapshot is None:
        return None
    initial = {message["message_id"] for message in snapshot["spec"]["messages"]
               if message["message_id"].endswith(":sources")}
    for message in reversed(snapshot.get("messages", [])):
        if message["message_id"] in initial:
            return arguments({"action": "read", "ref": reference({
                "run_id": snapshot["spec"]["run_id"], "revision": snapshot["revision"],
                "message_id": message["message_id"]})}, snapshot["spec"])
    return None


def successor(snapshot, run_id, feedback: str | None, *, usage=None):
    """Continue saved work without renewing limits; add feedback for a repair."""
    spec = deepcopy(snapshot["spec"])
    budget = spec.get("budget", {})
    if budget.get("max_turns") is not None:
        remaining = budget["max_turns"] - snapshot.get("turn_count", 0)
        if remaining <= 0:
            raise NotReady("The original memory Run turn allowance is exhausted")
        budget["max_turns"] = remaining
    if budget.get("max_total_tokens") is not None:
        spent = (usage or {}).get("total_tokens")
        if type(spent) is not int:
            raise NotReady("Final usage is unknown; retain the candidate without renewing its allowance")
        remaining = budget["max_total_tokens"] - spent
        if remaining <= 0:
            raise NotReady("The original memory Run token allowance is exhausted")
        budget["max_total_tokens"] = remaining
    messages = deepcopy(snapshot.get("messages") or spec["messages"])
    completed = {m.get("tool_call_id") for m in messages if m["role"] == "tool"}
    pending = [call for message in messages for call in message.get("tool_calls", [])
               if call["tool_call_id"] not in completed]
    if pending:
        raise NotReady("Recover the original pending tool outcomes before repairing memory")
    if feedback is not None:
        messages.append(text_message(run_id + ":repair", "user",
            "Continue the same memory task from these saved observations and candidate. "
            "Completed tools must not be repeated. Repair the reported issue and return the complete narrative.\n"
            + feedback))
    spec.update(run_id=run_id, messages=messages)
    return spec
