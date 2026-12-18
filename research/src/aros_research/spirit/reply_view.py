"""Message reply progress from its existing owner records, without Harness I/O."""
import json

from aros_research.storage.sql import json_text


def _reply(session, row):
    reply = {key: row[key] for key in ("state", "run_id", "generation")}
    if row["state"] == "answered":
        return reply

    plan = json.loads(row["plan"]) if row["plan"] else {}
    # Completed or independently resumed Runs must not inherit an old organizer
    # failure. Only the latest request at the current capacity wait is relevant.
    context_wait = (row["run_status"] in {"waiting", "paused"}
                    and row["run_waiting_reason"] in {"context_limit", "context_refresh"}
                    and row["context_state"] not in {None, "resumed", "terminal"})
    plan_wait = plan.get("waiting_reason") if row["state"] == "pending" else None
    reply["error"] = (row["delivery_error"] or row["branch_pause_error"]
                      or (row["context_error"] if context_wait else None)
                      or (row["run_error"] if row["run_status"] in {"waiting", "paused", "failed"} else None)
                      or (plan.get("error") if plan_wait else None))
    if session["cancelled"]:
        reply["waiting_reason"] = "session_cancelled"
    elif session["paused"]:
        reply["waiting_reason"] = "session_paused"
    elif row["delivery_error"] or row["branch_pause_error"]:
        reply["waiting_reason"] = "delivery_error"
    elif row["branch_pause_pending"]:
        reply["waiting_reason"] = "branch_pause"
    elif context_wait:
        reply["waiting_reason"] = "context_" + row["context_state"]
    elif row["run_status"] in {"waiting", "paused"} and row["run_waiting_reason"]:
        reply["waiting_reason"] = row["run_waiting_reason"]
    else:
        reply["waiting_reason"] = plan_wait
    return {key: value for key, value in reply.items()
            if key not in {"waiting_reason", "error"} or value is not None}


def query(dialect):
    """Join compact owner fields into the existing bounded conversation query."""
    plan_run = json_text(dialect, "q.plan", "run_id")
    plan_source = json_text(dialect, "q.plan", "source_run_id")
    columns = f"""q.state AS reply_state,q.run_id AS reply_run_id,
        q.generation AS reply_generation,q.plan AS reply_plan,r.status AS reply_run_status,
        {json_text(dialect, 'r.control_data', 'snapshot', 'waiting_reason')} AS reply_run_waiting_reason,
        {json_text(dialect, 'r.control_data', 'snapshot', 'error')} AS reply_run_error,
        c.state AS reply_context_state,c.error AS reply_context_error,
        bp.seq AS reply_branch_pause_pending,
        (SELECT o.error FROM research_outbox o
            WHERE o.session_id=q.session_id AND o.run_id=bp.run_id AND o.seq<=bp.seq
            AND o.state='pending' AND o.error IS NOT NULL AND o.error!=''
            AND o.operation NOT IN ('domain_control','trace_export')
            ORDER BY o.seq LIMIT 1) AS reply_branch_pause_error,
        (SELECT o.error FROM research_outbox o
            WHERE o.session_id=q.session_id AND o.run_id=r.id AND o.state='pending'
            AND o.error IS NOT NULL AND o.error!=''
            AND o.operation NOT IN ('domain_control','trace_export')
            ORDER BY o.seq LIMIT 1) AS reply_delivery_error"""
    joins = f"""LEFT JOIN research_replies q
            ON q.message_id=m.id AND q.session_id=m.session_id AND m.actor='human'
        LEFT JOIN research_runs r
            ON q.state!='answered' AND r.id=COALESCE(q.run_id,{plan_run},{plan_source}) AND r.session_id=q.session_id
        LEFT JOIN research_branches b ON b.run_id=r.id AND b.session_id=q.session_id
        LEFT JOIN research_outbox bp ON bp.command_id='branch-pause:' || b.id
            AND bp.session_id=q.session_id AND bp.state='pending' AND r.status='pending_create'
        LEFT JOIN research_context_requests c ON c.seq=(
            SELECT MAX(seq) FROM research_context_requests
            WHERE session_id=q.session_id AND run_id=r.id)"""
    return columns, joins


def message(session, item):
    row = {key.removeprefix("reply_"): item.pop(key)
           for key in list(item) if key.startswith("reply_")}
    if item["actor"] == "human":
        error = json.loads(row["run_error"]) if row["run_error"] else None
        row["run_error"] = error.get("message") if error else None
        item["reply"] = _reply(session, row) if row["state"] is not None else None
    return item
