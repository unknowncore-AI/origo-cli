"""The exact lineage of a research Session, from committed research records.

Loops, Steps with their Cell-Relay handoffs and declared outputs, delegated
support work and where its results returned, historical forks, and human
interventions. Nothing here is interpreted; the Progress overview adds interpretation
with references back to these identities.
"""
from __future__ import annotations

import json

from aros_research.storage.sql import json_text
from aros_research.context.meta_trace import research_relay, relay_state
from aros_research.run_projection import step_relay_sql
from aros_research.trace_views import runs as run_relations

TEXT_LIMIT = 600


def _text(value, limit=TEXT_LIMIT):
    if not isinstance(value, str):
        value = "" if value is None else json.dumps(value, ensure_ascii=False)
    value = " ".join(value.split())
    return value if len(value) <= limit else value[: limit - 1] + "…"


def _message_text(content):
    blocks = json.loads(content) if isinstance(content, str) else content
    if isinstance(blocks, str):
        return blocks
    return "\n".join(block.get("text", "") for block in blocks if isinstance(block, dict) and block.get("type") == "text")


def through_event(service, session_id):
    return service.db.execute("SELECT COALESCE(MAX(seq),0) FROM research_events WHERE session_id=:session",
                              {"session": session_id}).fetchone()[0]


def _outputs(outputs):
    outputs = outputs or {}
    declared = outputs.get("artifacts") or []
    files = []
    for item in outputs.get("files") or []:
        artifact = declared[item["artifact_index"]] if item["artifact_index"] < len(declared) else {}
        label = artifact.get("description") or artifact.get("label") or artifact.get("title") if isinstance(artifact, dict) else None
        files.append({"path": item["path"], "label": _text(label, 200) if label else None,
                      "snapshot_id": item.get("snapshot_id"), "snapshot_path": item.get("snapshot_path")})
    return files


def lineage(service, session_id):
    session = service.store.require("research_sessions", session_id)
    values = {"session": session_id}
    goal = service.store.one("""SELECT revision,goal FROM research_goals WHERE session_id=:session
        ORDER BY revision DESC LIMIT 1""", values)
    loops = service.store.all("""SELECT id,ordinal,goal_revision,mode,stage,status,created_at FROM research_loops
        WHERE session_id=:session ORDER BY ordinal""", values)
    steps = []
    by_step = {}
    for row in service.store.all(f"""SELECT id,loop_id,ordinal,role,phase,status,run_id,trace_record,
            CASE WHEN trace_record IS NULL THEN {step_relay_sql(service.db.dialect, 'meta_trace')} END AS relay,
            CASE WHEN trace_record IS NULL AND status='committed'
                THEN {json_text(service.db.dialect, 'checkpoint', 'outputs')} END AS outputs,
            created_at,committed_at FROM research_steps WHERE session_id=:session ORDER BY ordinal""", values):
        if row["trace_record"] is None:
            relay = research_relay({"Research-Relay": json.loads(row["relay"] or "null")})
            outputs = json.loads(row["outputs"]) if row["outputs"] else None
        else:
            saved = json.loads(row["trace_record"])
            relay, outputs = saved["relay"], saved["outputs"]
        step = {"id": row["id"], "loop_id": row["loop_id"], "ordinal": row["ordinal"], "role": row["role"],
                "phase": row["phase"], "status": row["status"], "created_at": row["created_at"],
                "committed_at": row["committed_at"], "state": relay_state({"Research-Relay": relay}),
                "task": _text(relay.get("tx_task")) or None,
                "next": {"agent": relay.get("rx_agent"), "stage": relay.get("rx_stage"),
                         "task": _text(relay.get("rx_task")) or None} if relay else None,
                "outputs": _outputs(outputs) if row["status"] == "committed" else [],
                "guidance": None, "support": []}
        steps.append(step)
        by_step[row["id"]] = step
    relations = run_relations(service, session_id)
    from aros_research.run_statistics import step_counts
    step_counts(steps, relations)
    run_step = {run["id"]: run["step_id"] for run in relations if run["step_id"]}
    support = []
    for run in relations:
        if run["kind"] == "spirit" and run["after_step_id"] in by_step:
            by_step[run["after_step_id"]]["guidance"] = {"run_id": run["id"], "status": run["status"]}
        for work in run["delegations"]:
            origin = run["step_id"] or run_step.get(run.get("parent_run_id"))
            returned = sorted({run_step[result["target_run_id"]] for result in work["results"]
                               if result["target_run_id"] in run_step})
            item = {"id": work["id"], "kind": work["kind"], "task_id": work["task_id"],
                    "origin_step_id": origin, "origin_run_id": run["id"], "created_at": work["created_at"],
                    "state": "returned" if work["results"] else "working", "returned_to": returned}
            support.append(item)
            if origin in by_step:
                by_step[origin]["support"].append(work["id"])
    events = []
    for row in service.store.all("""SELECT id,content,step_id,created_at FROM research_messages
            WHERE session_id=:session AND actor='human' AND kind='communication' ORDER BY seq""", values):
        events.append({"kind": "instruction", "id": row["id"], "text": _text(_message_text(row["content"]), 280),
                       "step_id": row["step_id"], "at": row["created_at"]})
    for row in service.store.all("""SELECT id,question,status,answer,step_id,created_at,resolved_at FROM research_decisions
            WHERE session_id=:session ORDER BY created_at,id""", values):
        events.append({"kind": "decision", "id": row["id"], "text": _text(row["question"], 280),
                       "status": row["status"], "answer": _text(row["answer"], 200) if row["answer"] else None,
                       "step_id": row["step_id"], "at": row["created_at"]})
    for row in service.store.all("""SELECT revision,goal,reason,created_at FROM research_goals
            WHERE session_id=:session AND revision>0 ORDER BY revision""", values):
        events.append({"kind": "goal", "id": f"goal:{row['revision']}", "text": _text(row["goal"], 280),
                       "reason": _text(row["reason"], 200), "at": row["created_at"]})
    for row in service.store.all("""SELECT revision,mode,effective_from_step,created_at FROM research_mode_versions
            WHERE session_id=:session AND revision>0 ORDER BY revision""", values):
        events.append({"kind": "mode", "id": f"mode:{row['revision']}", "text": row["mode"],
                       "effective_from_step": row["effective_from_step"], "at": row["created_at"]})
    events.sort(key=lambda item: item["at"])
    origin_session = json_text(service.db.dialect, "payload", "origin", "session_id")
    origin_step = json_text(service.db.dialect, "payload", "origin", "step_id")
    forks = [{"session_id": row["session_id"], "step_id": row["step_id"]} for row in service.store.all(
        f"""SELECT session_id,{origin_step} AS step_id FROM research_inherited_context
            WHERE {origin_session}=:session ORDER BY session_id""", values)]
    origin = service.store.one(f"""SELECT {origin_session} AS session_id,{origin_step} AS step_id
        FROM research_inherited_context WHERE session_id=:session""", values)
    return {"session_id": session_id, "through_event": through_event(service, session_id),
            "goal": {"original": session["original_goal"], "current": goal["goal"] if goal else session["original_goal"],
                     "revision": goal["revision"] if goal else 0},
            "origin": origin if origin and origin["session_id"] else None,
            "loops": loops, "steps": steps, "support": support, "events": events, "forks": forks}
