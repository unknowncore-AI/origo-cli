"""Observed model application for products; never part of frozen research context."""
import json

from aros_research.human_identity import current_user_id
from .models import configuration, same_choice


def applications(service, session_id):
    rows = service.store.all("""SELECT r.id,r.actor,r.status,r.snapshot,
            o.command_id,o.payload,o.state AS command_state,o.error
        FROM (SELECT id,actor,status,snapshot,created_at FROM research_runs
              WHERE session_id=:session AND consumed=0
              UNION ALL
              SELECT r.run_id AS id,'Copilot' AS actor,r.status,r.snapshot,r.created_at
              FROM research_observer_runs r WHERE r.session_id=:session AND r.role='copilot'
                AND EXISTS(SELECT 1 FROM research_observer_copilot_messages m
                    WHERE m.run_id=r.run_id AND COALESCE(m.human_user_id,'')=:human)) r
        LEFT JOIN research_outbox o
          ON o.run_id=r.id AND o.operation='model'
          AND NOT EXISTS(SELECT 1 FROM research_outbox newer
              WHERE newer.run_id=r.id AND newer.operation='model' AND newer.seq>o.seq)
        WHERE r.status IN ('pending_create','ready','running','waiting','paused')
        ORDER BY r.created_at,r.id""", {"session": session_id, "human": current_user_id() or ""})
    result = []
    for row in rows:
        snapshot = json.loads(row["snapshot"]) if row["snapshot"] else {}
        spec = snapshot.get("spec") or {}
        model = spec.get("model")
        fallbacks = spec.get("fallback_models") or []
        index = int(snapshot.get("model_index") or 0)
        actual = model if index == 0 else fallbacks[index - 1] if index <= len(fallbacks) else None
        item = {"run_id": row["id"], "actor": row["actor"], "run_status": row["status"],
                "actual_model": actual, "pending_model": None, "state": "unchanged"}
        pending = snapshot.get("pending_model_update")
        run_error = (snapshot.get("error") or {}).get("message")
        requested = json.loads(row["payload"]) if row["payload"] else None
        # The latest undelivered domain choice supersedes the older Host projection.
        if row["command_state"] == "pending":
            item.update(state="error" if row["error"] else "queued", pending_model=requested["model"],
                        command_id=row["command_id"])
            if row["error"]:
                item["error"] = row["error"]
        elif pending:
            item.update(state="pending", pending_model=pending["model"], command_id=pending["command_id"])
            if row["status"] in {"waiting", "paused"} and run_error:
                item.update(state="error", error=run_error)
        elif row["command_state"] == "done" and same_choice(model, fallbacks, requested):
            item.update(state="applied", command_id=row["command_id"])
        result.append(item)
    return result


def view(service, session_id):
    return {**configuration(service, session_id), "applications": applications(service, session_id)}
