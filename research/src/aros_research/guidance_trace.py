"""Disposable goal/instruction files projected from exact owner revisions.

Admission carries only references in the shared trace outbox. Existing Sessions
can request their baseline/current versions lazily, without enumerating history.
"""
from __future__ import annotations

import json

from .core import instructions
from .trace_files import _queue, trace_directory


def enqueue_goal(service, session_id, revision):
    """Queue inside the goal owner's transaction, including Session creation."""
    return _queue(service, session_id, f"trace-goal:{session_id}:{revision}",
                  {"guidance": "goal", "target_session_id": session_id, "revision": revision})


def enqueue_instruction(service, session_id, target, revision):
    """Queue inside the instruction owner's transaction, including forks."""
    return _queue(service, session_id, f"trace-instructions:{session_id}:{target}:{revision}",
                  {"guidance": "instructions", "target_session_id": session_id,
                   "target": target, "revision": revision})


def enqueue_current(service, session_id):
    """Ensure baseline/current references exist; never reactivate done commands.

    Safe both inside an owner transaction and as a standalone call. Returns the
    deterministic command IDs (including already queued/done ones), with no I/O.
    Only indexed heads are read, not historical contents or sorted histories.
    """
    with service.store.transaction(None if service.db.in_transaction else session_id):
        session = service.store.one("SELECT goal_revision FROM research_sessions WHERE id=:id",
                                    {"id": session_id})
        if session is None:
            raise KeyError(session_id)
        commands = [enqueue_goal(service, session_id, revision)
                    for revision in dict.fromkeys((1, session["goal_revision"]))]
        for target in instructions.TARGETS:
            current = service.store.one("""SELECT MAX(revision) AS revision
                FROM research_instruction_versions WHERE session_id=:session AND target=:target""",
                {"session": session_id, "target": target})["revision"] or 0
            commands.extend(enqueue_instruction(service, session_id, target, revision)
                            for revision in dict.fromkeys((0, current)))
    return [command for command in commands if command is not None]


def files(service, *, guidance, target_session_id, revision, target=None):
    root = trace_directory(service, target_session_id)
    if guidance == "goal":
        record = service.store.one("""SELECT * FROM research_goals
            WHERE session_id=:session AND revision=:revision""",
            {"session": target_session_id, "revision": revision})
        if record is None:
            raise KeyError((target_session_id, revision))
        source = {"kind": "research_goal", "session_id": target_session_id,
                  "revision": revision, "message_id": record["source_message_id"]}
        if revision == 1:
            original = service.store.one("SELECT original_goal FROM research_sessions WHERE id=:id",
                                         {"id": target_session_id})
            yield root + "/goals/original.md", original["original_goal"]
        # All exporters share the trace lock. Read the live head just before its
        # PUT so an older/retried revision cannot roll back a newer projection.
        current = service.store.one("""SELECT g.goal FROM research_sessions s
            JOIN research_goals g ON g.session_id=s.id AND g.revision=s.goal_revision
            WHERE s.id=:id""", {"id": target_session_id})
        yield root + "/goals/current.md", current["goal"]
        yield f"{root}/goals/revision-{revision:06d}.json", _json({
            "schema": "research-goal-trace.v1", **record, "source": source})
    elif guidance == "instructions":
        record = instructions.read(service, target_session_id, target=target, revision=revision)
        if revision == 0 and not record["content"]:
            return
        yield f"{root}/instructions/{target}/revision-{revision:06d}.json", _json({
            "schema": "research-instruction-trace.v1", **record})
    else:
        raise ValueError("Unknown guidance trace owner")


def _json(record):
    return json.dumps(record, ensure_ascii=False, indent=2) + "\n"
