"""Loop creation and stage context within the Session's existing authority."""
import json

from .store import identity, now
from aros_research.loop_compat import LOOP_STARTED_KINDS, metadata


def _agreed_delivery_sql(dialect):
    from aros_research.storage.sql import json_text
    event_loop = json_text(dialect, "e.data", "loop_id")
    task = json_text(dialect, "e.data", "delivery_task")
    return f"""(SELECT {task} FROM research_events e
        WHERE e.session_id=owner.id AND e.kind IN {LOOP_STARTED_KINDS} AND {event_loop}=c.id
        AND c.stage='research'
        AND NOT EXISTS(SELECT 1 FROM research_goals g LEFT JOIN research_messages author ON author.id=g.source_message_id
            WHERE g.session_id=owner.id AND g.revision>c.goal_revision AND g.revision<=owner.goal_revision
                AND (author.actor IS NULL OR author.actor!='SessionSpirit'))
        ORDER BY e.seq LIMIT 1)"""


def _completed_loop(dialect, *, columns=None):
    from aros_research.storage.sql import json_int, json_text
    from aros_research.spirit.boundary import outcome_id_sql
    columns = columns or f"""c.id AS loop_id,t.id AS step_id,r.id AS run_id,review.result,
        {_agreed_delivery_sql(dialect)} AS delivery_task"""
    return f"""SELECT {columns}
        FROM research_sessions owner JOIN research_loops c ON c.id=owner.current_loop
        JOIN research_steps t ON t.loop_id=c.id AND t.status='committed'
        JOIN research_runs r ON r.step_id=t.id AND r.kind='spirit'
        JOIN research_commands review ON review.id={outcome_id_sql('r.id')}
        WHERE c.status='completed'
        AND {json_text(dialect, 'review.result', 'status')}='complete'
        AND {json_int(dialect, 'review.result', 'goal_revision')}=owner.goal_revision
        AND NOT EXISTS(SELECT 1 FROM research_steps newer
            WHERE newer.loop_id=c.id AND newer.ordinal>t.ordinal)"""


def agreed_delivery_of_active_research(service, session_id):
    row = service.store.one(
        f"SELECT {_agreed_delivery_sql(service.db.dialect)} AS delivery_task FROM research_sessions owner "
        "JOIN research_loops c ON c.id=owner.current_loop WHERE owner.id=:session AND c.status='active'",
        {"session": session_id})
    return row["delivery_task"] if row else None


def _completed_research(dialect):
    return _completed_loop(dialect) + " AND c.stage='research'"


def alignment_pending_sql(dialect):
    from aros_research.storage.sql import json_int, json_text
    from aros_research.spirit.boundary import outcome_id_sql
    # The closing review covers the goal actually considered, which can be newer
    # than the goal at Loop admission. Retained Loops may have no review receipt.
    return f"""(EXISTS({_completed_research(dialect)} AND owner.id=s.id)
        OR EXISTS(SELECT 1 FROM research_loops c WHERE c.id=s.current_loop AND c.status='completed'
            AND s.goal_revision>COALESCE((SELECT MAX({json_int(dialect, 'review.result', 'goal_revision')})
                FROM research_steps t JOIN research_runs r ON r.step_id=t.id AND r.kind='spirit'
                JOIN research_commands review ON review.id={outcome_id_sql('r.id')}
                WHERE t.loop_id=c.id AND {json_text(dialect, 'review.result', 'status')} IN ('complete','stop')),
                c.goal_revision)))"""


def completed_handoff(service, session_id, *, research_only=False):
    """Derive the next responsibility from the saved review, without scheduling it."""
    query = _completed_research if research_only else _completed_loop
    row = service.store.one(query(service.db.dialect) +
        " AND owner.id=:session ORDER BY r.created_at DESC,r.id DESC LIMIT 1", {"session": session_id})
    if row is None:
        return None
    return {"source_loop_id": row["loop_id"], "step_id": row["step_id"], "run_id": row["run_id"],
            "completion_reason": json.loads(row["result"])["completion_reason"]}


def handoff_candidates_sql(dialect):
    from aros_research.storage.sql import json_int, json_text
    materialized = " MATERIALIZED" if dialect == "postgresql" else ""
    return f"""handoff_ordinals AS{materialized} (
        SELECT t.loop_id,MAX(t.ordinal) AS ordinal FROM research_steps t
        JOIN research_sessions owner ON owner.current_loop=t.loop_id
        WHERE owner.paused=0 AND owner.cancelled=0
        GROUP BY t.loop_id), handoff_spirit AS{materialized} (
        SELECT owner.id AS session_id,owner.goal_revision,c.id AS loop_id,r.id AS run_id
        FROM research_sessions owner JOIN research_loops c ON c.id=owner.current_loop
        JOIN handoff_ordinals latest ON latest.loop_id=c.id
        JOIN research_steps t ON t.loop_id=c.id AND t.ordinal=latest.ordinal AND t.status='committed'
        JOIN research_runs r ON r.step_id=t.id AND r.kind='spirit'
        WHERE owner.paused=0 AND owner.cancelled=0 AND c.status='completed'),
        handoff_reviews AS{materialized} (
        SELECT r.session_id,r.loop_id,r.run_id,review.result FROM handoff_spirit r
        LEFT JOIN research_commands replay ON replay.id='spirit-completion-replay:' || r.run_id
            AND replay.operation='spirit_completion'
        JOIN research_commands review ON review.id=COALESCE(replay.id,'spirit-completion:' || r.run_id)
        WHERE {json_text(dialect, 'review.result', 'status')}='complete'
            AND {json_int(dialect, 'review.result', 'goal_revision')}=r.goal_revision)"""


def handoff_pending_sql(dialect, *, reviews=None):
    return f"({handoff_status_sql(dialect, reviews=reviews)}='pending')"


def handoff_status_sql(dialect, *, reviews=None):
    """A saved next stage may still need more steps or tokens."""
    from aros_research.storage.sql import json_int, json_text
    next_task = json_text(dialect, "review.result", "next_loop", "task")
    human_seq = json_int(dialect, "review.result", "human_seq")
    known = json_int(dialect, "usage_run.usage", "known_total_tokens")
    total = json_int(dialect, "usage_run.usage", "total_tokens")
    state = f"""CASE WHEN (owner.max_steps IS NULL OR (SELECT COUNT(*) FROM research_steps used WHERE used.session_id=owner.id)<owner.max_steps)
        AND (owner.max_total_tokens IS NULL OR (SELECT COALESCE(SUM(COALESCE({known},{total},0)),0)
            FROM research_runs usage_run WHERE usage_run.session_id=owner.id)<owner.max_total_tokens)
        THEN 'pending' ELSE 'budget_exhausted' END"""
    source = (f"""SELECT {state} FROM {reviews} review
        JOIN research_sessions owner ON owner.id=review.session_id
        JOIN research_loops c ON c.id=review.loop_id WHERE owner.id=s.id"""
        if reviews else _completed_loop(dialect, columns=state) + " AND owner.id=s.id")
    return f"""({source}
        AND owner.paused=0 AND owner.cancelled=0
        AND ({next_task} IS NOT NULL OR {_agreed_delivery_sql(dialect)} IS NOT NULL)
        AND NOT EXISTS(SELECT 1 FROM research_commands done WHERE done.id='delivery-handoff:' || c.id)
        AND NOT EXISTS(SELECT 1 FROM research_commands done WHERE done.id='loop-handoff:' || c.id)
        AND NOT EXISTS(SELECT 1 FROM research_decisions d WHERE d.session_id=owner.id AND d.status='pending')
        AND NOT EXISTS(SELECT 1 FROM research_replies q WHERE q.session_id=owner.id
            AND q.state IN ('pending','awaiting','needs_attention'))
        AND NOT EXISTS(SELECT 1 FROM research_messages m LEFT JOIN research_replies q ON q.message_id=m.id
            WHERE m.session_id=owner.id AND m.actor='human' AND m.kind='communication'
                AND m.seq>COALESCE({human_seq},0) AND q.message_id IS NULL)
        LIMIT 1)"""


def create(service, session, *, mode, max_steps, stage, task=None, delivery_task=None, handoff=None, initiator_run_id=None,
           expected_domain_revision=None):
    """Called under the owner's Session transaction and Loop coordination."""
    ident = identity("loop")
    ordinal = service.db.execute("SELECT COUNT(*)+1 FROM research_loops WHERE session_id=:session",
                                 {"session": session["id"]}).fetchone()[0]
    service.db.execute("""INSERT INTO research_loops
        (id,session_id,ordinal,goal_revision,mode,max_steps,status,next_role,next_phase,stage,created_at)
        VALUES(:id,:session,:ordinal,:goal,:mode,:steps,'active','Agent1','Explore',:stage,:created)""",
        {"id": ident, "session": session["id"], "ordinal": ordinal, "goal": session["goal_revision"],
         "mode": mode, "steps": max_steps, "stage": stage, "created": now()})
    service.db.execute("UPDATE research_sessions SET current_loop=:loop,mode=:mode,cancelled=0 WHERE id=:session",
                       {"loop": ident, "mode": mode, "session": session["id"]})
    if session["cancelled"]:
        service._queue_domain_control(session, "resume", f"loop-domain-resume:{ident}",
                                      expected_revision=expected_domain_revision)
    if task is None:
        task = service.store.one("SELECT goal FROM research_goals WHERE session_id=:session AND revision=:revision",
                                 {"session": session["id"], "revision": session["goal_revision"]})["goal"]
    event = {"loop_id": ident, "ordinal": ordinal, "stage": stage, "task": task, "state": "Begin"}
    if delivery_task is not None:
        event["delivery_task"] = delivery_task
    if handoff is not None:
        event["handoff"] = handoff
    if initiator_run_id is not None:
        event["initiator_run_id"] = initiator_run_id
    service.store.event(session["id"], "loop_started", event)
    return ident


def _start_record(service, session_id, loop_id):
    from aros_research.storage.sql import json_text
    event_loop = json_text(service.db.dialect, "data", "loop_id")
    started = service.store.one(f"""SELECT data FROM research_events
        WHERE session_id=:session AND kind IN {LOOP_STARTED_KINDS} AND {event_loop}=:loop ORDER BY seq LIMIT 1""",
        {"session": session_id, "loop": loop_id})
    return metadata(json.loads(started["data"])) if started else {}


def context(service, session):
    loop = next((item for item in session["loops"] if item["id"] == session["current_loop"]), None)
    if not loop:
        return None
    result = {key: loop[key] for key in ("id", "ordinal", "stage", "status", "goal_revision") if key in loop}
    result["started_at"] = loop["created_at"]
    used = sum(step["loop_id"] == loop["id"] for step in session["steps"])
    result["budget"] = {"max_steps": loop["max_steps"], "steps_used": used,
        "steps_remaining": None if loop["max_steps"] is None else max(0, loop["max_steps"] - used)}
    event = _start_record(service, session["id"], loop["id"])
    result["task"] = event.get("task") or session["goal"]
    if event.get("delivery_task"):
        result["delivery_task"] = event["delivery_task"]
    if event.get("handoff"):
        result["handoff"] = event["handoff"]
    if (event.get("task") and session["goal_revision"] > loop["goal_revision"]
            and session["goal"] != result["task"]):
        result["goal_update"] = session["goal"]
    return result


def continue_handoff(service, session_id):
    """Schedule the saved plan after result and human-reply consumption, once."""
    from aros_research.loop_work import coordinate, can_start, refresh
    query = f"SELECT s.current_loop FROM research_sessions s WHERE s.id=:session AND {handoff_pending_sql(service.db.dialect)}"
    if not service.store.one(query, {"session": session_id}):
        return
    with coordinate(service, session_id):
        refresh(service, session_id)
        current = service.store.require("research_sessions", session_id)
        completed = service.store.one(_completed_loop(service.db.dialect) + " AND owner.id=:session",
                                      {"session": session_id})
        if completed is None:
            return
        plan = json.loads(completed["result"]).get("next_loop")
        command = ("loop-handoff:" if plan else "delivery-handoff:") + current["current_loop"]
        with service.store.transaction(session_id, command_id=command):
            selected = service.store.one(query, {"session": session_id})
            if not selected or selected["current_loop"] != current["current_loop"]:
                return
            if not can_start(service, session_id):
                return
            if plan:
                delivery = completed["delivery_task"] if plan["stage"] == "research" else None
                service._start_loop(session_id, task=plan["task"], stage=plan["stage"], mode=plan["mode"],
                                    delivery_task=delivery, command_id=command)
            else:
                service._start_loop(session_id, mode="writing", stage="delivery",
                                    task=completed["delivery_task"], command_id=command)


def model_view(loop, actor):
    """Research content without the persistence and scheduling envelope."""
    result = {"task": loop["task"]} if loop.get("task") else {}
    reason = (loop.get("handoff") or {}).get("completion_reason")
    if reason:
        result["prior_results"] = reason
    if actor == "SessionSpirit":
        if loop.get("stage"):
            result["stage"] = loop["stage"]
        if loop.get("delivery_task"):
            result["agreed_delivery"] = loop["delivery_task"]
    return result


def instructions(loop, actor="SessionSpirit"):
    if actor != "SessionSpirit":
        return ("The Session goal provides overall context. Complete the supplied Agent Loop task with the latest human corrections; "
                "if no separate task is supplied, use the current Session goal. "
                "Drafts and artifacts needed for this task belong here; other Session responsibilities are not its completion conditions. "
                "Main-authored estimates and implementation choices remain revisable; "
                "preserve explicit human requirements and the requirements of the requested output. "
                "Distinguish Main-authored plans from the original human goal and messages. Attribute a correction "
                "to whoever supplied the claim. Keep the full work record in the Step; tell the person "
                "what answers their request or changes their understanding of the result. "
                "Continue normal Step handoffs autonomously; report actual results and unfinished work. "
                "When this phase is complete, identify the remaining requested work and a useful next responsibility; "
                "do not present completion of your own phase plan as fulfillment of the human's whole objective.")
    stage = loop.get("stage")
    if stage == "research":
        return ("This Agent Loop serves Exploration & Problem Solving. Assess its actual task and results. "
                "Normal Steps continue autonomously within the agreed objective. Communicate meaningful findings, "
                "route tradeoffs and changes in expected effort. Ask a structured human question for a consequential "
                "choice, not to choose Step counts or approve ordinary handoffs. "
                "When agreed_delivery is present, completing this research hands off once to that already requested "
                "delivery task, subject to the original controls and budgets. Before ending, compare the result "
                "with the whole human objective. If required research remains, continue the current Loop or "
                "use handoff.next_loop for a distinct next phase within that same objective. A missing "
                "agreed_delivery field does not withdraw work already requested by the human. New objectives "
                "still need a substantive human choice. State whether work is actually scheduled, finished, "
                "or awaiting a specific answer; prose alone does not schedule a follow-up.")
    if stage == "delivery":
        return ("This Agent Loop serves Synthesis & Delivery. Relate its actual work to the requested "
                "results, reasoning, evidence and usable outputs. Its completion does not start another Agent Loop "
                "unless handoff.next_loop explicitly carries remaining work from the human's original objective. "
                "Do not invent additional work after the requested result is complete.")
    return "Keep the current Agent Loop task and the Session's continuing human collaboration distinct."
