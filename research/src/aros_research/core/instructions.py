"""Versioned Core/Spirit instructions for future context assembly.

Call initialize(db) when opening the owning research service. Reads do not
write. Each target inherits the old shared instructions at revision zero
until explicitly revised; its first revision also freezes that baseline.
Consumers own authorization, file import and context selection. This module
does not change goals, budgets, the legacy column or existing Runs.
"""
from __future__ import annotations

import json

from aros_research.ttcs import Conflict

from .store import now


TARGETS = ("core", "spirit")


class RevisionConflict(Conflict):
    """The selected target changed after the caller read it."""

    def __init__(self, target, expected_revision, actual_revision):
        self.target = target
        self.expected_revision = expected_revision
        self.actual_revision = actual_revision
        super().__init__(f"{target} instructions changed: expected revision "
                         f"{expected_revision}, current revision {actual_revision}")


def initialize(db):
    from aros_research.database import migrate
    migrate(db, "research_0001")


def _target(target):
    if target not in TARGETS:
        raise ValueError("Instruction target must be core or spirit")


def _revision(revision):
    if type(revision) is not int or revision < 0:
        raise ValueError("Instruction revision must be a nonnegative integer")


def read(service, session_id, *, target, revision=None):
    """Read the latest or an exact version, including the shared rev0 default."""
    _target(target)
    if revision is not None:
        _revision(revision)
    session = service.store.require("research_sessions", session_id)
    query = "SELECT * FROM research_instruction_versions WHERE session_id=:session AND target=:target"
    parameters = {"session": session_id, "target": target}
    if revision is not None:
        query += " AND revision=:revision"
        parameters["revision"] = revision
    row = service.store.one(query + " ORDER BY revision DESC LIMIT 1", parameters)
    if row:
        return {**row, "source": json.loads(row["source"])}
    if revision not in (None, 0):
        raise KeyError(f"Instructions {session_id}/{target} revision {revision}")
    return {"session_id": session_id, "target": target, "revision": 0,
            "content": session["instructions"],
            "reason": "Compatibility default from shared Session instructions",
            "source": {"kind": "legacy_shared", "field": "research_sessions.instructions"},
            "command_id": None, "created_at": session["created_at"]}


def _insert(db, record):
    db.execute("""INSERT INTO research_instruction_versions
        (session_id,target,revision,content,reason,source,command_id,created_at)
        VALUES(:session_id,:target,:revision,:content,:reason,:source,:command_id,:created_at)""",
        {**record, "source": json.dumps(record["source"], ensure_ascii=False, sort_keys=True, allow_nan=False)})


def revise(service, session_id, *, target, content, expected_revision, reason, source, command_id,
           on_update=None):
    """Append one CAS-protected version; command replay returns its original receipt.

    on_update(record) runs after the version/event writes and before the receipt,
    inside this transaction. It may queue domain input without starting another
    transaction or performing gateway I/O. Exceptions roll back all writes;
    successful command replays never invoke it again.
    """
    from aros_research.guidance_trace import enqueue_instruction

    _target(target)
    _revision(expected_revision)
    if not isinstance(content, str):
        raise ValueError("Instruction content must be text; empty text explicitly clears it")
    if not isinstance(reason, str) or not reason.strip():
        raise ValueError("Instruction revision needs a nonempty reason")
    if not isinstance(command_id, str) or not command_id.strip():
        raise ValueError("Instruction revision needs a nonempty command_id")
    if not isinstance(source, dict) or not source:
        raise ValueError("Instruction source must be a nonempty JSON object")
    try:
        source = json.loads(json.dumps(source, allow_nan=False))
    except (TypeError, ValueError) as error:
        raise ValueError("Instruction source must contain JSON values") from error
    request = {"session_id": session_id, "target": target, "content": content,
               "expected_revision": expected_revision, "reason": reason, "source": source}
    with service.store.transaction(session_id, command_id=command_id):
        saved = service.store.replay(command_id, "revise_instructions", request)
        if saved is not None:
            return saved
        previous = read(service, session_id, target=target)
        if previous["revision"] != expected_revision:
            raise RevisionConflict(target, expected_revision, previous["revision"])
        if previous["revision"] == 0:
            _insert(service.db, previous)
            enqueue_instruction(service, session_id, target, 0)
        result = {"session_id": session_id, "target": target,
                  "revision": previous["revision"] + 1, "content": content,
                  "reason": reason, "source": source, "command_id": command_id, "created_at": now()}
        _insert(service.db, result)
        enqueue_instruction(service, session_id, target, result["revision"])
        service.store.event(session_id, "instructions_revised", {
            "target": target, "revision": result["revision"],
            "previous_revision": previous["revision"], "command_id": command_id,
            "reason": reason, "source": source})
        if on_update is not None:
            on_update(result)
        service.store.remember(command_id, "revise_instructions", request, result)
    return result
