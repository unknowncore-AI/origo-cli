import json

from aros_research.storage.sql import json_text

MODEL_WAIT_REASONS = ("configuration", "model_error", "model_recovery", "provider_unavailable", "context_limit",
                      "context_refresh", "output_limit", "model_limit", "model", "model_unavailable", "waiting_for_model")


def waiting_review_sql(dialect):
    from aros_research.spirit.boundary import outcome_id_sql
    outcome = json_text(dialect, "completion.result", "status")
    return f"""SELECT review.id FROM research_runs review
        JOIN research_steps step ON step.id=review.step_id AND step.loop_id=s.current_loop
        JOIN research_loops loop ON loop.id=step.loop_id AND loop.status='active'
        JOIN research_commands completion ON completion.id={outcome_id_sql('review.id')}
            AND completion.operation='spirit_completion'
        WHERE review.session_id=s.id AND review.kind='spirit' AND review.consumed=1
            AND step.status='committed' AND {outcome}='waiting_for_work'
            AND NOT EXISTS(SELECT 1 FROM research_steps newer
                WHERE newer.loop_id=step.loop_id AND newer.ordinal>step.ordinal)
            AND NOT EXISTS(SELECT 1 FROM research_runs newer WHERE newer.step_id=step.id
                AND newer.kind='spirit' AND (newer.created_at>review.created_at
                    OR (newer.created_at=review.created_at AND newer.id>review.id)))"""


def session_status_sql(service):
    from aros_research.spirit.boundary import UNPREPARED, attention_sql
    from .loops import alignment_pending_sql

    dialect = service.db.dialect
    reason = json_text(dialect, "r.control_data", "snapshot", "waiting_reason")
    waits = ",".join(f"'{value}'" for value in MODEL_WAIT_REASONS)
    working = """EXISTS(SELECT 1 FROM research_runs r WHERE r.session_id=s.id
        AND r.kind!='auxiliary' AND r.consumed=0 AND r.status IN ('ready','running','pending_create'))"""
    return f"""CASE WHEN s.cancelled=1 THEN 'cancelled' WHEN s.paused=1 THEN 'paused'
        WHEN EXISTS(SELECT 1 FROM research_decisions d WHERE d.session_id=s.id AND d.status='pending') THEN 'waiting_for_human'
        WHEN EXISTS(SELECT 1 FROM research_steps t WHERE t.session_id=s.id AND t.status='needs_attention') THEN 'needs_attention'
        WHEN EXISTS(SELECT 1 FROM research_replies q WHERE q.session_id=s.id AND q.state='needs_attention') THEN 'needs_attention'
        WHEN {attention_sql(service)} THEN 'needs_attention'
        WHEN {model_attention_sql(dialect, 's.id')} THEN 'needs_attention'
        WHEN NOT {working} AND (EXISTS(SELECT 1 FROM research_runs r WHERE r.session_id=s.id
            AND r.kind!='auxiliary' AND r.consumed=0 AND r.status='waiting'
            AND {reason} IN ('budget','budget_group')) OR {context_budget_wait_sql(dialect, 's.id')}) THEN 'budget_exhausted'
        WHEN NOT {working} AND EXISTS(SELECT 1 FROM research_runs r WHERE r.session_id=s.id
            AND r.kind!='auxiliary' AND r.consumed=0 AND r.status='waiting' AND {reason} IN ({waits})) THEN 'waiting_for_model'
        WHEN NOT {working} AND EXISTS(SELECT 1 FROM research_runs r WHERE r.session_id=s.id
            AND r.kind!='auxiliary' AND r.consumed=0 AND r.status='waiting') THEN 'waiting_for_condition'
        WHEN NOT {working} AND EXISTS({waiting_review_sql(dialect)}) THEN 'waiting_for_condition'
        WHEN EXISTS(SELECT 1 FROM research_loops c WHERE c.session_id=s.id AND c.status='active')
            OR EXISTS(SELECT 1 FROM research_runs r WHERE r.session_id=s.id AND r.consumed=0 AND r.kind!='auxiliary')
            OR {UNPREPARED} THEN 'running'
        WHEN (SELECT status FROM research_loops c WHERE c.id=s.current_loop)='budget_exhausted' THEN 'budget_exhausted'
        WHEN {alignment_pending_sql(dialect)} THEN 'idle'
        WHEN s.current_loop IS NOT NULL THEN 'completed'
        WHEN s.max_steps IS NOT NULL AND s.max_steps <= (SELECT COUNT(*) FROM research_steps st WHERE st.session_id=s.id)
            THEN 'budget_exhausted' ELSE 'idle' END"""


def control_view(command):
    if command["command_id"] is None:
        return None
    return {"command_id": command["command_id"], "action": command["action"],
            "status": "applied" if command["control_state"] == "done" else command["control_state"],
            "requested_at": command["requested_at"], "error": command["control_error"]}


def activity(service, session_ids):
    if not session_ids:
        return {}
    from .loops import handoff_status_sql
    values = {f"session_{index}": ident for index, ident in enumerate(session_ids)}
    placeholders = ",".join(f":{name}" for name in values)
    dialect = service.db.dialect
    rows = service.store.all(f"""SELECT s.id,s.current_loop,
        active_loop.status AS loop_status,active_loop.stage AS loop_stage,
        active_loop.goal_revision AS loop_goal_revision,
        CASE WHEN active_loop.status='completed' THEN {handoff_status_sql(dialect)} END AS handoff_status,
        step.ordinal AS step_number,step.phase AS step_phase,
        c.command_id,{json_text(dialect, 'c.payload', 'action')} AS action,
        c.state AS control_state,c.created_at AS requested_at,c.error AS control_error,
        r.id AS run_id,r.actor,r.kind,r.status,r.revision,
        {json_text(dialect, 'r.control_data', 'snapshot', 'waiting_reason')} AS waiting_reason,
        {json_text(dialect, 'r.control_data', 'snapshot', 'error')} AS run_error,
        review.id AS waiting_review_id,review.step_id AS waiting_step_id,
        (SELECT error FROM research_outbox o WHERE o.run_id=r.id AND o.state='pending'
            AND o.error IS NOT NULL ORDER BY o.seq LIMIT 1) AS delivery_error
        FROM research_sessions s
        LEFT JOIN research_loops active_loop ON active_loop.id=s.current_loop
        LEFT JOIN research_outbox c ON c.command_id=(SELECT command_id FROM research_outbox
            WHERE session_id=s.id AND operation='domain_control' ORDER BY seq DESC LIMIT 1)
        LEFT JOIN research_runs r ON r.id=(SELECT id FROM research_runs
            WHERE session_id=s.id AND consumed=0 AND kind IN ('core','spirit','dialogue','branch')
            ORDER BY CASE WHEN status IN ('completed','failed','cancelled') THEN 1 ELSE 0 END,
                created_at DESC,id DESC LIMIT 1)
        LEFT JOIN research_steps step ON step.id=r.step_id AND step.loop_id=s.current_loop
        LEFT JOIN research_runs review ON r.id IS NULL AND review.id=({waiting_review_sql(dialect)})
        WHERE s.id IN ({placeholders})""", values)
    result = {row["id"]: {
        "loop_status": row["loop_status"], "loop_stage": row["loop_stage"],
        "loop_goal_revision": row["loop_goal_revision"], "handoff_status": row["handoff_status"],
        "control": control_view(row), "main_run": None if row["run_id"] is None else {
        "step_number": row["step_number"], "phase": row["step_phase"],
        "id": row["run_id"], "actor": row["actor"], "kind": row["kind"], "status": row["status"],
        "revision": row["revision"], "waiting_reason": row["waiting_reason"],
        "error": json.loads(row["run_error"]) if row["run_error"] is not None else None,
        "delivery_error": row["delivery_error"]}, "pending_work": None} for row in rows}
    waiting = {row["id"]: row for row in rows if row["waiting_review_id"] is not None}
    if waiting:
        for ident, row in waiting.items():
            result[ident]["pending_work"] = {"loop_id": row["current_loop"],
                "review_run_id": row["waiting_review_id"], "step_id": row["waiting_step_id"], "runs": []}
        values = {f"waiting_{index}": ident for index, ident in enumerate(waiting)}
        placeholders = ",".join(f":{name}" for name in values)
        pending = service.store.all(f"""SELECT r.id,r.session_id,r.actor,r.kind,r.status,r.revision,
            {json_text(dialect, 'r.control_data', 'snapshot', 'waiting_reason')} AS waiting_reason,
            {json_text(dialect, 'r.control_data', 'snapshot', 'error_code')} AS error_code
            FROM research_runs r JOIN research_sessions s ON s.id=r.session_id
            WHERE s.id IN ({placeholders}) AND {json_text(dialect, 'r.control_data', 'spec', 'domain', 'loop_id')}=s.current_loop
                AND r.status NOT IN ('completed','failed','cancelled')
            ORDER BY r.created_at,r.id""", values)
        for run in pending:
            result[run.pop("session_id")]["pending_work"]["runs"].append(run)
    return result


def model_attention_sql(dialect, session):
    """A stopped model request is actionable; an earlier error is not activity."""
    reason = json_text(dialect, "r.control_data", "snapshot", "waiting_reason")
    code = json_text(dialect, "r.control_data", "snapshot", "error_code")
    return f"""EXISTS(SELECT 1 FROM research_runs r
        WHERE r.session_id={session} AND r.kind!='auxiliary' AND r.consumed=0
          AND r.status='waiting' AND {reason} IN ('configuration','model_error','model_limit')
          AND COALESCE({code},'')!='')"""


def context_budget_wait_sql(dialect, session):
    """Follow the active owner receipt, then use the organizer's current state."""
    parent_reason = json_text(dialect, "parent.control_data", "snapshot", "waiting_reason")
    organizer_id = json_text(dialect, "request.job", "organizer", "run_id")
    organizer_reason = json_text(dialect, "organizer.control_data", "snapshot", "waiting_reason")
    return f"""EXISTS(
        SELECT 1 FROM research_runs parent
        JOIN research_context_requests request ON request.run_id=parent.id AND request.session_id=parent.session_id
        JOIN research_runs organizer ON organizer.id={organizer_id} AND organizer.session_id=parent.session_id
        WHERE parent.session_id={session} AND parent.kind!='auxiliary' AND parent.consumed=0
          AND parent.status='waiting' AND {parent_reason} IN ('context_limit','context_refresh')
          AND request.state IN ('pending','organizing','resume_pending')
          AND organizer.kind='auxiliary' AND organizer.actor='ContextOrganizer' AND organizer.consumed=0
          AND organizer.status='waiting' AND {organizer_reason} IN ('budget','budget_group'))"""
