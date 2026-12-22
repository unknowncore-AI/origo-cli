"""Version the selected research mode without rewriting an admitted Step."""
import json

from aros_research.ttcs import Conflict
from aros_research.storage.sql import json_text
from .store import encode, now


MODES = ("discovery", "coding", "writing")


def initialize(db):
    from aros_research.database import migrate
    migrate(db, "research_0001")


def read(service, session_id, revision=None):
    session = service.store.require("research_sessions", session_id)
    if revision is not None and (type(revision) is not int or revision < 0):
        raise ValueError("Mode revision must be a nonnegative integer")
    sql, params = "SELECT * FROM research_mode_versions WHERE session_id=:session", {"session": session_id}
    if revision is not None:
        sql += " AND revision=:revision"
        params["revision"] = revision
    row = service.store.one(sql + " ORDER BY revision DESC LIMIT 1", params)
    if row:
        return {**row, "source": json.loads(row["source"])}
    if revision not in (None, 0):
        raise KeyError(f"Mode revision {revision}")
    return {"session_id": session_id, "revision": 0, "mode": session["mode"],
            "effective_from_step": 1, "reason": "Mode selected when this Session was created",
            "source": {"kind": "session_creation"}, "command_id": None, "created_at": session["created_at"]}


def view(service, session_id, revision=None):
    record = read(service, session_id, revision)
    step = service.store.one(f"""SELECT id,ordinal,{json_text(service.db.dialect, 'checkpoint', 'mode')} AS mode
        FROM research_steps WHERE session_id=:session AND status NOT IN ('committed','cancelled')
        ORDER BY ordinal DESC LIMIT 1""", {"session": session_id})
    return {**record, "current_step_id": step["id"] if step else None,
            "current_step_mode": step["mode"] if step else None}


def _insert(service, record):
    service.db.execute("""INSERT INTO research_mode_versions
        (session_id,revision,mode,effective_from_step,reason,source,command_id,created_at)
        VALUES(:session_id,:revision,:mode,:effective_from_step,:reason,:source,:command_id,:created_at)""",
        {**record, "source": encode(record["source"])})


def change(service, session_id, *, mode, reason, source, command_id):
    """Called within the research owner's transaction, including explicit Loop starts."""
    previous = read(service, session_id)
    if previous["revision"] == 0:
        _insert(service, previous)
    record = {"session_id": session_id, "revision": previous["revision"] + 1,
              "mode": mode, "effective_from_step": service._step_count(session_id) + 1,
              "reason": reason, "source": source, "command_id": command_id, "created_at": now()}
    _insert(service, record)
    service.db.execute("UPDATE research_sessions SET mode=:mode WHERE id=:id", {"mode": mode, "id": session_id})
    service.store.event(session_id, "mode_revised", record)
    mid = service.store.message(session_id, "runtime", [{"type": "text", "text":
        f"Research mode: {mode}, effective from Step {record['effective_from_step']}."}],
        kind="mode_revision", source_message_id=source.get("message_id"))
    service._deliver_message(mid)
    return record


def revise(service, session_id, *, mode, expected_revision, reason, command_id, source=None):
    if mode not in MODES:
        raise ValueError("Unknown research mode")
    if type(expected_revision) is not int or expected_revision < 0:
        raise ValueError("Mode revision must be a nonnegative integer")
    if not isinstance(reason, str) or not reason.strip():
        raise ValueError("Mode selection needs a reason")
    if not isinstance(command_id, str) or not command_id.strip():
        raise ValueError("Mode selection needs a command_id")
    source = source or {"kind": "human_control"}
    request = dict(session_id=session_id, mode=mode, expected_revision=expected_revision, reason=reason, source=source)
    with service.store.transaction(session_id, command_id=command_id):
        saved = service.store.replay(command_id, "revise_mode", request)
        if saved is not None:
            return saved
        previous = read(service, session_id)
        if previous["revision"] != expected_revision:
            raise Conflict("Mode changed; read its current revision")
        result = change(service, session_id, mode=mode, reason=reason, source=source, command_id=command_id)
        service.store.remember(command_id, "revise_mode", request, result)
    return result


def tool(service, session_id, arguments, *, actor, run_id, tool_call_id):
    from aros_research.goal_access import human_source
    from aros_research.spirit.communication import MAIN_ACTORS, tool_result
    if actor not in MAIN_ACTORS:
        raise ValueError("Only a Session Main can apply a human mode selection")
    source = human_source(service, session_id, arguments)
    result = revise(service, session_id, mode=arguments["mode"],
        expected_revision=arguments["expected_revision"], reason=arguments["reason"],
        source={"kind": "human_message", "message_id": source, "run_id": run_id, "actor": actor},
        command_id=f"mode-tool:{run_id}:{tool_call_id}")
    return {"status": "completed", "result": tool_result(tool_call_id, result)}
