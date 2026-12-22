"""Deliver a branch's completed observations across same-Run context organization."""
import json

from aros_research.context.compiler import native_observations
from aros_research.context.native_source import reference, snapshots
from aros_research.core.store import encode
from aros_research.source_tools import available
from .observations import project


def inherited_prefix(service, branch):
    saved = service.store.require("research_native_snapshots", branch["snapshot_id"])
    snapshot = json.loads(saved["snapshot"])
    return (snapshot.get("messages") or snapshot["spec"]["messages"])[:branch["prefix_length"]]


def observations(service, run, branch, prefix):
    snapshot = run["snapshot"] or {}
    result = project({"branch_id": branch["id"], "source_snapshot": branch["snapshot_id"],
        "run_id": run["id"], "revision": snapshot.get("revision"), "status": run["status"],
        "messages": native_observations(snapshot, prefix=prefix),
        "result": snapshot.get("result"), "error": snapshot.get("error")})
    saved = service.store.one("SELECT checkpoint FROM research_run_contexts WHERE run_id=:run", {"run": run["id"]})
    corrections = json.loads(saved["checkpoint"]).get("response_recovery", []) if saved else []
    if not snapshot.get("context_version") and not corrections:
        return result if branch["owns_pause"] else _delivery(service, result, run, branch, {})

    # Reuse saved native cuts, not the organizer's interpretation of tool results.
    owners = [service.store.require("research_runs", attempt["run_id"]) for attempt in corrections]
    owners.append({**run, "snapshot": encode(snapshot)})
    sources = [(owner, origin, source) for owner in owners
               for origin, source in snapshots(service, owner, run["session_id"])]
    messages, refs = [], {}
    for owner, origin, source in sources:
        projected = project({"run_id": owner["id"], "revision": source["revision"],
                             "messages": native_observations(source, prefix=prefix)})
        for message in projected["messages"]:
            mid = message["message_id"]
            if mid in refs:
                continue
            refs[mid] = reference({**origin, "run_id": owner["id"], "revision": source["revision"], "message_id": mid})
            for block in message.get("content", []):
                if block.get("type") == "source_reference":
                    block["native_ref"].update(origin)
            messages.append(message)
    result["messages"] = messages
    return result if branch["owns_pause"] else _delivery(service, result, run, branch, refs)


def _delivery(service, result, run, branch, refs):
    """Project only the return path. Native snapshots and the public answer stay complete."""
    # A reused branch can receive several questions. Only omit human inputs
    # already queued for the Main. Keep their association with this answer.
    delivered = service.store.all("""SELECT q.input_id,q.message_id FROM research_replies q
        JOIN research_outbox o ON o.command_id='input:' || :source || ':' || q.message_id
        WHERE q.run_id=:run AND q.session_id=:session ORDER BY o.seq""",
        {"source": branch["source_run_id"], "run": run["id"], "session": run["session_id"]})
    shared = {row["input_id"] for row in delivered}
    if delivered:
        result["reply_to"] = [row["message_id"] for row in delivered]
    messages = [m for m in result["messages"] if not (m["role"] == "user" and
        (m["message_id"] in shared or m["message_id"].startswith(("response-correction:", "branch-goal_"))))]
    result["messages"] = messages
    final = result.get("result")
    if final and any(m["role"] == "assistant" and m["content"] == final.get("content") for m in messages):
        del final["content"]
    if not available(run["spec"].get("tools")):
        return result

    # Keep the answer and most recent observations in line. Oversized tool
    # bodies and arguments remain readable at the exact cut that produced them.
    remaining = 16_384
    for message in reversed(messages):
        size = len(encode(message))
        if size <= remaining:
            remaining -= size
            continue
        mid = message["message_id"]
        ref = refs.get(mid) or reference({**result["native_ref"], "message_id": mid})
        message["content"] = [{"type": "text", "text": "Full observation via read_source: " + encode({"ref": ref})}]
        for call in message.get("tool_calls", []):
            call.pop("arguments", None)
    return result
