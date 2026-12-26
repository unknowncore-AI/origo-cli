"""Bounded product views over research-owned records, without execution side effects."""
from __future__ import annotations

from contextlib import contextmanager, nullcontext
import json
from . import outputs
from .storage.sql import json_text


@contextmanager
def read_snapshot(db):
    with db.transaction() if not db.in_transaction else nullcontext():
        yield


def decode(row, *fields):
    result = dict(row)
    result.pop("trace_record", None)
    for field in fields:
        if result.get(field) is not None:
            result[field] = json.loads(result[field])
    if "content" in fields:
        for field in ("sources", "conversation_anchor"):
            if isinstance(result.get(field), str):
                result[field] = json.loads(result[field])
    return result


def _conversation_text(dialect):
    # Search visible source text, not JSON keys, encoded media, or native metadata.
    if dialect == "postgresql":
        return """(SELECT string_agg(CASE block->>'type'
            WHEN 'text' THEN block->>'text' WHEN 'audio' THEN block->>'transcript' END,
            chr(10) ORDER BY ordinal)
            FROM jsonb_array_elements(CAST(m.content AS jsonb)) WITH ORDINALITY AS blocks(block,ordinal))"""
    return """(SELECT group_concat(readable,char(10)) FROM (
        SELECT CASE json_extract(value,'$.type')
            WHEN 'text' THEN json_extract(value,'$.text')
            WHEN 'audio' THEN json_extract(value,'$.transcript') END AS readable
        FROM json_each(m.content) ORDER BY CAST(key AS INTEGER)))"""


def conversation(service, session_id, *, before=None, after=None, limit=80, message_ids=None, query=None,
                 publication_run_id=None, response_step_id=None, include_work=True, include_selections=False):
    if limit < 1 or limit > 1000:
        raise ValueError("Page size must be between 1 and 1000")
    if before is not None and after is not None:
        raise ValueError("Select either before or after for a conversation page")
    if response_step_id is not None and (not response_step_id.strip() or message_ids is not None
                                         or publication_run_id is not None):
        raise ValueError("Select one response Step or a message reference")
    if publication_run_id is not None and (not publication_run_id.strip() or not message_ids
                                            or len(message_ids) != 1 or not message_ids[0].strip()):
        raise ValueError("A publication lookup requires one Run and one message reference")
    if message_ids is not None:
        if before is not None or after is not None:
            raise ValueError("Select message IDs or a conversation page cursor")
        message_ids = list(dict.fromkeys(message_ids))
        if len(message_ids) > limit:
            raise ValueError("Requested message IDs exceed the page limit")
    session = service.store.require("research_sessions", session_id)
    if publication_run_id is not None:
        from .spirit.publication import _published
        run = service.store.one("""SELECT id, session_id, kind, actor, step_id, parent_run_id
            FROM research_runs WHERE id=:run AND session_id=:session""",
            {"run": publication_run_id, "session": session_id})
        published = _published(service, run, message_ids[0], include_recovery=True) if run else None
        message_ids = [published["id"]] if published else []
    params = {"session": session_id, "limit": limit + 1}
    condition = "m.session_id=:session"
    if response_step_id is not None:
        condition += """ AND m.step_id=:response_step
            AND (m.kind='response' OR (m.actor='SessionSpirit' AND m.kind='communication' AND EXISTS (
                SELECT 1 FROM research_commands o WHERE o.id=:output_prefix || m.id AND o.operation=:operation)))
            AND m.actor IN (s.role,'SessionSpirit')
            AND (m.source_run_id IS NULL OR m.source_run_id=s.run_id OR EXISTS (
                SELECT 1 FROM research_runs r WHERE r.id=m.source_run_id
                AND r.session_id=m.session_id AND r.step_id=m.step_id AND r.kind='spirit' AND r.actor=m.actor))"""
        params.update(response_step=response_step_id, output_prefix=outputs.PREFIX, operation=outputs.OPERATION)
    if query:
        readable = _conversation_text(service.db.dialect)
        contains = "strpos" if service.db.dialect == "postgresql" else "instr"
        condition += f" AND {contains}({readable},:query)>0"
        params["query"] = query
    if message_ids is not None:
        params.update({f"message_{index}": value for index, value in enumerate(message_ids)})
        selected = ",".join(f":message_{index}" for index in range(len(message_ids)))
        condition += f" AND m.id IN ({selected})" if message_ids else " AND 1=0"
    if before is not None:
        condition += " AND m.seq<:before"
        params["before"] = before
    if after is not None:
        condition += " AND m.seq>:after"
        params["after"] = after
    ascending = after is not None or message_ids is not None
    order = "ASC" if ascending else "DESC"
    from .spirit.reply_view import query as reply_query, message as reply_message
    reply_columns, reply_joins = reply_query(service.db.dialect)
    rows = service.db.execute(f"""SELECT m.*,s.ordinal AS step_ordinal,{reply_columns}
        FROM research_messages m {reply_joins}
        LEFT JOIN research_steps s ON s.id=m.step_id AND s.session_id=m.session_id
        WHERE {condition} ORDER BY m.seq {order} LIMIT :limit""", params).fetchall()
    more = len(rows) > limit
    items = [reply_message(session, decode(row, "content")) for row in rows[:limit]]
    items = outputs.messages(service, items)
    from .spirit.publication_view import messages as published_messages
    items = published_messages(service, items, include_selections=include_selections)
    if include_work and response_step_id is None:
        from .work_views import messages as message_work
        items = message_work(service, session_id, items)
    if not ascending:
        items.reverse()
    return {"items": items, "has_more": more,
            "next_before": items[0]["seq"] if items else before,
            "next_after": items[-1]["seq"] if items else after}


def conversation_outline(service, session_id, *, before=None, limit=80):
    """Human message landmarks; read full content only when a landmark is selected."""
    if limit < 1 or limit > 1000:
        raise ValueError("Page size must be between 1 and 1000")
    service.store.require("research_sessions", session_id)
    params = {"session": session_id, "limit": limit + 1}
    condition = "m.session_id=:session AND m.actor='human' AND m.kind!='mode_revision'"
    if before is not None:
        condition += " AND m.seq<:before"
        params["before"] = before
    text = _conversation_text(service.db.dialect)
    rows = service.db.execute(f"""SELECT m.id,m.seq,substr({text},1,180) AS label
        FROM research_messages m WHERE {condition} ORDER BY m.seq DESC LIMIT :limit""", params).fetchall()
    items = [{"id": row["id"], "seq": row["seq"], "label": " ".join((row["label"] or "").split())}
             for row in reversed(rows[:limit])]
    return {"items": items, "has_more": len(rows) > limit,
            "next_before": items[0]["seq"] if items else before}


def progress(service, session_id):
    """Read current work without loading the conversation or past runs."""
    from .core.status import activity
    with read_snapshot(service.db):
        row = service.store.one("""SELECT id,scope,current_loop,goal_revision,max_steps
            FROM research_sessions WHERE id=:id""", {"id": session_id})
        if row is None:
            raise KeyError(session_id)
        session = decode(row, "scope")
        session["status"] = service._status(session_id)
        session.update(activity(service, [session_id])[session_id])
        return session


def session_view(service, session_id, *, view="full"):
    if view not in {"full", "workspace"}:
        raise ValueError("Session view must be full or workspace")
    with read_snapshot(service.db):
        session = decode(service.store.require("research_sessions", session_id), "scope", "model", "tools", "execution_target")
        from .workspace_layout import context_locations
        session["file_locations"] = context_locations(session["working_directory"], session["session_directory"],
                                                       session_id=session_id)
        from .core.context_policy import configuration
        session["context_policy"] = configuration(service, session_id)["context_policy"]
        goals = service.store.all("SELECT * FROM research_goals WHERE session_id=:session ORDER BY revision", {"session": session_id})
        loops = service.store.all("SELECT * FROM research_loops WHERE session_id=:session ORDER BY ordinal", {"session": session_id})
        steps = service.store.all("""SELECT id,session_id,loop_id,ordinal,role,phase,status,run_id,error,created_at,committed_at
            FROM research_steps WHERE session_id=:session ORDER BY ordinal""", {"session": session_id})
        from .trace_views import runs as trace_runs
        runs = trace_runs(service, session_id, include_delegations=view == "full")
        from .run_statistics import step_counts
        step_counts(steps, runs)
        from .core.decisions import records as decision_records
        decisions = decision_records(service, service.store.all(
            "SELECT * FROM research_decisions WHERE session_id=:session ORDER BY created_at,id", {"session": session_id}))
        page = conversation(service, session_id, include_work=False)
        usage = service._usage(session_id, runs=runs)
        if view == "workspace":
            from .trace_history import activity as active_runs, summary
            session["run_history"], places = summary(runs, steps)
            runs = active_runs(runs, places)
        watermark = service.db.execute("SELECT COALESCE(MAX(seq),0) FROM research_events WHERE session_id=:session", {"session": session_id}).fetchone()[0]
        session.update(goal=goals[-1]["goal"], goal_versions=goals, loops=loops, steps=steps, runs=runs,
                       conversation=page["items"], conversation_has_more=page["has_more"],
                       conversation_before=page["next_before"], decisions=decisions,
                       status=service._status(session_id),
                       last_event_seq=watermark, usage=usage,
                       budget={"max_steps": session["max_steps"], "steps_used": len(steps),
                               "steps_remaining": None if session["max_steps"] is None else max(0, session["max_steps"] - len(steps)),
                               "max_total_tokens": session["max_total_tokens"],
                               "known_tokens_used": usage["known_total_tokens"]})
        from .core.status import activity
        session.update(activity(service, [session_id])[session_id])
        session.update(service.metadata.get(session_id))
        session["lifecycle"] = service.lifecycle.get("session", session_id)
        session.update(deleted_at=session["lifecycle"]["deleted_at"], lifecycle_revision=session["lifecycle"]["revision"])
        from .core.modes import view as mode_view
        session["mode_selection"] = mode_view(service, session_id)
    from .work_views import messages as message_work
    session["conversation"] = message_work(service, session_id, session["conversation"])
    return session


def step_view(service, session_id, step_id, *, view="full"):
    if view not in {"full", "record"}:
        raise ValueError("Step view must be full or record")
    if view == "record":
        row = service.store.one(f"""SELECT id,session_id,loop_id,ordinal,role,phase,status,run_id,
            meta_trace,artifacts,error,created_at,committed_at,
            {json_text(service.db.dialect, 'checkpoint', 'workspace_capture', 'command_id')} AS capture_command,
            CASE WHEN trace_record IS NULL THEN {json_text(service.db.dialect, 'checkpoint', 'outputs')}
                ELSE {json_text(service.db.dialect, 'trace_record', 'outputs')} END AS outputs
            FROM research_steps WHERE id=:step AND session_id=:session""",
            {"step": step_id, "session": session_id})
        if row is None:
            raise KeyError(step_id)
        result = decode(row, "meta_trace", "artifacts", "outputs")
        result["outputs"] = outputs.visible_files(result["outputs"], result.pop("capture_command"), result["run_id"])
    else:
        row = service.store.require("research_steps", step_id)
        if row["session_id"] != session_id:
            raise KeyError(step_id)
        result = outputs.step(decode(row, "meta_trace", "artifacts", "checkpoint"))
    from .trace_history import step_runs
    related = step_runs(service, session_id, step_id)
    from .run_statistics import step_counts
    step_counts([result], related)
    return {**result, "trace": {"runs": related}}
