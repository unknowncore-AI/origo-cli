"""Deliver a branch's completed observations across same-Run context organization."""
import json

from aros_research.context.compiler import native_observations
from aros_research.context.native_source import snapshots
from aros_research.core.store import encode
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
        return result

    # Reuse saved native cuts, not the organizer's interpretation of tool results.
    owners = [service.store.require("research_runs", attempt["run_id"]) for attempt in corrections]
    owners.append({**run, "snapshot": encode(snapshot)})
    sources = [(owner, origin, source) for owner in owners
               for origin, source in snapshots(service, owner, run["session_id"])]
    messages, seen = [], set()
    for owner, origin, source in sources:
        projected = project({"run_id": owner["id"], "revision": source["revision"],
                             "messages": native_observations(source, prefix=prefix)})
        for message in projected["messages"]:
            if message["message_id"] in seen:
                continue
            seen.add(message["message_id"])
            for block in message.get("content", []):
                if block.get("type") == "source_reference":
                    block["native_ref"].update(origin)
            messages.append(message)
    result["messages"] = messages
    return result
