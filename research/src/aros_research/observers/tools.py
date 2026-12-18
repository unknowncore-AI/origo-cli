"""Read-only research access for observers: exact records, never writes."""
from __future__ import annotations

import json

from aros_research.context.meta_trace import result_text
from aros_research.storage.sql import json_text
from aros_research.tools import tool_result
from . import lineage as lineage_view

RESEARCH_READ = {
    "name": "research_read",
    "description": (
        "Read this Session's research records without changing them. "
        "session: goal, status, current Agent Loop and Step, saved Main/dialogue Run states; "
        "cumulative usage is accounting, not liveness. "
        "lineage: Agent Loops, Steps with research handoffs and outputs, delegated support work, interventions "
        "and forks; from_step/to_step select a Step range (default: the last 40 Steps). "
        "step: the complete record of one Step by ordinal — Deep-Reasoning, Research-Relay (or historical Cell-Relay), declared outputs, "
        "the Spirit guidance that followed it and its saved explanation. "
        "source: read an exact native observation reference or the organizer's source_index alias in character pages; "
        "content_index optionally selects one retained media/content block. Continue at next_offset. "
        "messages: the research conversation with human reply owners, waits and errors; "
        "before/after are message seq cursors. "
        "Files are read with read/list/search/image using the paths given here."),
    "input_schema": {"type": "object", "properties": {
        "action": {"type": "string", "enum": ["session", "lineage", "step", "source", "messages"]},
        "step": {"type": "integer", "minimum": 0},
        "step_id": {"type": "string"},
        "ref": {"anyOf": [{"type": "object", "properties": {
            "kind": {"type": "string", "enum": ["native_observation"]},
            "run_id": {"type": "string"}, "revision": {"type": "integer", "minimum": 0},
            "message_id": {"type": "string"}, "snapshot_id": {"type": "string"},
            "continuation_job_id": {"type": "string"}, "content_index": {"type": "integer", "minimum": 0}},
            "required": ["kind", "run_id", "revision", "message_id"], "additionalProperties": False},
            {"type": "object", "properties": {
                "kind": {"type": "string", "enum": ["native_observation"]},
                "source_index": {"type": "integer", "minimum": 1},
                "content_index": {"type": "integer", "minimum": 0}},
             "required": ["kind", "source_index"], "additionalProperties": False}]},
        "offset": {"type": "integer", "minimum": 0},
        "from_step": {"type": "integer", "minimum": 0},
        "to_step": {"type": "integer", "minimum": 0},
        "before": {"type": "integer", "minimum": 0},
        "after": {"type": "integer", "minimum": 0},
        "limit": {"type": "integer", "minimum": 1, "maximum": 32768},
    }, "required": ["action"], "additionalProperties": False},
}

LINEAGE_WINDOW = 40
SOURCE_PAGE = 8192
MAX_SOURCE_PAGE = 32768


def _run_state(service, session_id, run_id):
    if run_id is None:
        return None
    run = service.store.one("""SELECT id,actor,kind,status,revision,consumed,control_data
        FROM research_runs WHERE id=:run AND session_id=:session""",
        {"run": run_id, "session": session_id})
    if run is None:
        raise KeyError(run_id)
    native = json.loads(run["control_data"]).get("snapshot") or {}
    state = {"run_id": run["id"], **{key: run[key] for key in ("actor", "kind", "status", "revision")},
             "consumed": bool(run["consumed"]), "updated_at": native.get("updated_at"),
             "last_event_seq": native.get("last_event_seq")}
    if run["status"] in {"waiting", "paused", "failed"}:
        if native.get("waiting_reason"):
            state["waiting_reason"] = native["waiting_reason"]
        error = json.loads(native["error"]) if native.get("error") is not None else None
        if isinstance(error, dict):
            error = error.get("message")
        if error:
            state["error"] = str(error)[:1000]
    return state


def session_state(service, session_id, *, working_directory=None):
    from aros_research.core.allowance import model_usage
    from aros_research.spirit.routing import reply_route
    from aros_research.views import read_snapshot
    from aros_research.workspace_layout import model_locations
    with read_snapshot(service.db):
        session = service.store.one("""SELECT id,original_goal,mode,current_loop,working_directory,session_directory
            FROM research_sessions WHERE id=:session""", {"session": session_id})
        if session is None:
            raise KeyError(session_id)
        goal = service.store.one("""SELECT goal FROM research_goals
            WHERE session_id=:session ORDER BY revision DESC LIMIT 1""", {"session": session_id})["goal"]
        title = service.metadata.get(session_id)["title"]
        status = service._status(session_id)
        current = service.store.one("""SELECT ordinal,role,phase,status FROM research_steps
            WHERE session_id=:session AND status NOT IN ('committed','cancelled')
            ORDER BY ordinal DESC LIMIT 1""", {"session": session_id})
        committed_steps = service.store.one("""SELECT COUNT(*) AS total FROM research_steps
            WHERE session_id=:session AND status='committed'""", {"session": session_id})["total"]
        owner, plan = reply_route(service, session_id)
        main = _run_state(service, session_id, owner["id"] if owner else None)
        dialogue = (_run_state(service, session_id, plan["run_id"])
                    if plan.get("run_id") and (owner is None or plan["run_id"] != owner["id"]) else None)
        control = service.control_status(session_id)
        last_event_seq = service.store.event_cursor(session_id)
        usage = model_usage(service._usage(session_id))
    locations = model_locations(session["working_directory"], session.get("session_directory"),
                                session_id=session_id, current_directory=working_directory)
    return {"id": session_id, "title": title, "status": status,
            "goal": goal, "original_goal": session["original_goal"],
            "mode": session["mode"], "session_directory": locations.get("session"),
            "working_directory": locations["working_directory"], "research_root": locations["research_root"], "file_locations": locations,
            "current_loop": session["current_loop"], "current_step": current,
            "committed_steps": committed_steps,
            "main": main, "control": control, "last_event_seq": last_event_seq,
            **({"dialogue": dialogue} if dialogue is not None else {}),
            "usage": usage,
            "usage_semantics": {"scope": "cumulative_session_research_runs_including_support",
                                "unknown": "unreported_usage_not_execution_state",
                                "in_flight": "usage_attempts_not_main_liveness"}}


def _file_locations(files, working_directory):
    if working_directory is None:
        return files
    from aros_research.workspace_layout import model_location
    return [{**item, "path": model_location(item["path"], working_directory), "relative_to": "working_directory"}
            for item in files]


def lineage_range(service, session_id, from_step=None, to_step=None, *, working_directory=None):
    value = lineage_view.lineage(service, session_id)
    if not value["steps"]:
        return value
    last = value["steps"][-1]["ordinal"]
    upper = last if to_step is None else to_step
    lower = max(0, upper - LINEAGE_WINDOW + 1) if from_step is None else from_step
    steps = [step for step in value["steps"] if lower <= step["ordinal"] <= upper]
    for step in steps:
        step["outputs"] = _file_locations(step["outputs"], working_directory)
    ids = {step["id"] for step in steps}
    value["steps"] = steps
    value["support"] = [item for item in value["support"] if item["origin_step_id"] in ids]
    value["range"] = {"from_step": lower, "to_step": upper, "last_step": last}
    return value


def step_record(service, session_id, ordinal, *, working_directory=None):
    step = service.store.one("""SELECT id,loop_id,ordinal,role,phase,status,meta_trace,checkpoint,committed_at
        FROM research_steps WHERE session_id=:session AND ordinal=:ordinal""", {"session": session_id, "ordinal": ordinal})
    if step is None:
        raise KeyError(f"Step {ordinal}")
    checkpoint = json.loads(step["checkpoint"]) if step["checkpoint"] else {}
    after_step = json_text(service.db.dialect, "c.checkpoint", "after_step_id")
    guidance = [result_text(json.loads(row["snapshot"])) for row in service.store.all(
        f"""SELECT r.snapshot FROM research_runs r JOIN research_run_contexts c ON c.run_id=r.id
        WHERE r.session_id=:session AND r.kind='spirit' AND r.snapshot IS NOT NULL AND {after_step}=:step
        ORDER BY r.created_at,r.id""", {"session": session_id, "step": step["id"]})]
    explanation = service.store.one("""SELECT language,text FROM research_step_explanation_jobs
        WHERE step_id=:step AND state='available' ORDER BY created_at DESC LIMIT 1""", {"step": step["id"]})
    return {"ordinal": step["ordinal"], "role": step["role"], "phase": step["phase"], "status": step["status"],
            "committed_at": step["committed_at"], "mode": checkpoint.get("mode"),
            "meta_trace": json.loads(step["meta_trace"]) if step["meta_trace"] else None,
            "outputs": _file_locations((checkpoint.get("outputs") or {}).get("files", []), working_directory),
            "spirit_guidance": [text for text in guidance if text.strip()], "explanation": explanation}


def messages(service, session_id, *, before=None, after=None, limit=30):
    from aros_research.spirit.reply_view import query as reply_query, message as reply_message
    from aros_research.views import read_snapshot
    from .lineage import _message_text
    clauses, values = ["m.session_id=:session"], {"session": session_id, "limit": limit}
    if before is not None:
        clauses.append("m.seq<:before")
        values["before"] = before
    if after is not None:
        clauses.append("m.seq>:after")
        values["after"] = after
    order = "ASC" if after is not None else "DESC"
    columns, joins = reply_query(service.db.dialect)
    with read_snapshot(service.db):
        session = service.store.require("research_sessions", session_id)
        rows = service.store.all(f"""SELECT m.id,m.seq,m.actor,m.recipient,m.kind,m.content,m.created_at,{columns}
            FROM research_messages m {joins}
            WHERE {' AND '.join(clauses)} ORDER BY m.seq {order} LIMIT :limit""", values)
        rows = [reply_message(session, row) for row in rows]
    rows.sort(key=lambda row: row["seq"])
    return [{"id": row["id"], "seq": row["seq"], "actor": row["actor"], "recipient": row["recipient"], "kind": row["kind"],
             "text": _message_text(row["content"]), "at": row["created_at"],
             **({"reply": row["reply"]} if "reply" in row else {})} for row in rows]


def research_read(service):
    def handle(run, call):
        session_id = run["spec"]["domain"]["session_id"]
        directory = run["spec"].get("working_directory", ".")
        arguments = call["arguments"]
        action = arguments["action"]
        if action == "session":
            value = session_state(service, session_id, working_directory=directory)
        elif action == "lineage":
            value = lineage_range(service, session_id, arguments.get("from_step"), arguments.get("to_step"), working_directory=directory)
        elif action == "step":
            ordinal = arguments.get("step")
            if ordinal is None and arguments.get("step_id"):
                step = service.store.one("SELECT ordinal FROM research_steps WHERE id=:id AND session_id=:session",
                                         {"id": arguments["step_id"], "session": session_id})
                ordinal = step["ordinal"] if step else None
            if ordinal is None:
                raise ValueError("step needs a Step ordinal or identity")
            value = step_record(service, session_id, ordinal, working_directory=directory)
        elif action == "source":
            from aros_research.context.native_source import read_source
            value = read_source(service, arguments["ref"], caller=run["spec"],
                                offset=arguments.get("offset", 0),
                                limit=min(arguments.get("limit", SOURCE_PAGE), MAX_SOURCE_PAGE))
        else:
            value = messages(service, session_id, before=arguments.get("before"),
                             after=arguments.get("after"), limit=min(100, arguments.get("limit", 30)))
        return tool_result(call, value)
    return handle
