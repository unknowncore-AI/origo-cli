"""Retain context work across explicit Session pause and resume."""
import json

from .continuation import CONTEXT_REASONS
from .core.store import encode, now
from .spirit.dialogue import control_epoch


def release_owned_pause(recovery, row, run_id, snapshot):
    """Recover a saved context pause, without releasing an independent Run pause."""
    if snapshot["status"] != "paused" or recovery._held(row):
        return snapshot
    service = recovery.service
    command = service.store.one("""SELECT command_id FROM research_outbox
        WHERE session_id=:session AND run_id=:run AND operation='control' AND state='done'
          AND command_id LIKE :prefix ORDER BY seq DESC LIMIT 1""",
        {"session": row["session_id"], "run": run_id,
         "prefix": f"context-control:{row['id']}:{run_id}:%:pause"})
    if command is None:
        return snapshot
    # The old outbox acknowledges this command. Replaying its receipt does not
    # pause again. A late model/tool result may advance the paused Run, while a
    # later control transition belongs to its own caller.
    receipt = recovery.app.gateway.control(run_id, "pause", command["command_id"])
    if recovery._held(row):
        return snapshot
    if receipt["revision"] != snapshot["revision"]:
        events = [event for event in recovery.app.gateway.events(run_id, after=receipt["last_event_seq"])
                  if event["seq"] <= snapshot["last_event_seq"]]
        if (not events or events[-1]["seq"] != snapshot["last_event_seq"]
                or any(event["kind"] == "status_changed" for event in events)):
            return snapshot
    try:
        return recovery.app.gateway.control(run_id, "resume",
            f"context-release:{row['id']}:{run_id}:{row['control_epoch']}:{snapshot['revision']}",
            expected_revision=snapshot["revision"])
    except Exception as error:
        if getattr(error, "status", None) != 409:
            raise
        return recovery.app.gateway.get(run_id)


def renew(recovery, session_id, *, run_id=None):
    """Rejoin retained requests after resume, before creating another organizer."""
    service = recovery.service
    epoch = control_epoch(service, session_id)
    control = service.store.one("SELECT kind FROM research_events WHERE seq=:seq", {"seq": epoch})
    selected = " AND r.run_id=:run" if run_id is not None else ""
    rows = service.store.all(f"""SELECT r.* FROM research_context_requests r
        WHERE r.session_id=:session AND r.state IN ('pending','organizing','resume_pending','held')
          AND (r.control_epoch<>:epoch OR r.state='held')
          AND NOT EXISTS (SELECT 1 FROM research_context_requests newer
            WHERE newer.run_id=r.run_id AND newer.seq>r.seq
              AND newer.state IN ('pending','organizing','resume_pending','held','resumed','terminal'))
        {selected} ORDER BY r.seq""", {"session": session_id, "epoch": epoch,
                                      **({"run": run_id} if run_id is not None else {})})
    for row in rows:
        changed = row["control_epoch"] != epoch
        if changed and (not control or control["kind"] != "resume"):
            continue
        candidate = {**row, "control_epoch": epoch}
        if recovery._held(candidate):
            continue
        state = row["state"]
        command = None
        if state in {"held", "resume_pending"}:
            job = json.loads(row["job"]) if row["job"] else {}
            if job.get("status") != "applied":
                continue
            current = recovery.app.gateway.get(row["run_id"])
            if current.get("context_source_ref") != job.get("source_ref"):
                continue
            current = release_owned_pause(recovery, candidate, row["run_id"], current)
            if not (current["status"] in {"ready", "running"}
                    or current["status"] == "waiting" and current.get("waiting_reason") in CONTEXT_REASONS):
                continue
            state = "resume_pending"
            command = {"command_id": f"context-resume:{row['id']}:epoch:{epoch}:revision:{current['revision']}",
                       "expected_revision": current["revision"]}
        elif not changed:
            continue
        with service.store.transaction(session_id):
            if recovery._held(candidate):
                continue
            changed_row = service.db.execute("""UPDATE research_context_requests AS r SET control_epoch=:epoch,
                state=:state,resume_command=COALESCE(:command,resume_command),error=NULL,updated_at=:updated
                WHERE r.id=:id AND r.state=:previous AND r.control_epoch=:old
                  AND NOT EXISTS (SELECT 1 FROM research_context_requests newer
                    WHERE newer.run_id=r.run_id AND newer.seq>r.seq
                      AND newer.state IN ('pending','organizing','resume_pending','held','resumed','terminal'))""",
                {"epoch": epoch, "state": state, "updated": now(), "id": row["id"],
                 "previous": row["state"], "old": row["control_epoch"],
                 "command": encode(command) if command else None}).rowcount
            if changed_row:
                recovery._changed(row, state, None)
