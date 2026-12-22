"""Release a dialogue-owned Main pause after merge and explicit human resume."""
import json

from .dialogue import control_epoch


def release(service, source_run_id):
    owned = service.store.one("""SELECT * FROM research_branches
        WHERE source_run_id=:run AND owns_pause=1 ORDER BY rowid DESC LIMIT 1""", {"run": source_run_id})
    if owned is None:
        return
    session = service.store.require("research_sessions", owned["session_id"])
    source = service.store.require("research_runs", source_run_id)
    if (session["paused"] or session["cancelled"]
            or source["status"] in {"completed", "failed", "cancelled"}
            or control_epoch(service, session["id"]) != owned["control_epoch"]
            or service.store.one("""SELECT id FROM research_branches
                WHERE source_run_id=:run AND owns_pause=1 AND status!='merged' LIMIT 1""", {"run": source_run_id})):
        return
    command = f"branch-resume:{owned['id']}:{owned['control_epoch']}"
    if service.store.one("SELECT command_id FROM research_outbox WHERE command_id=:id", {"id": command}):
        return
    service.store.enqueue(session["id"], source_run_id, "control",
        {"operation": "resume", "branch_id": owned["id"], "control_epoch": owned["control_epoch"]}, command)


def human_resume(service, session_id):
    # A later explicit resume renews the existing branch hold. It does not
    # release the Main until all branches holding the pause have returned.
    epoch = control_epoch(service, session_id)
    service.db.execute("""UPDATE research_branches SET control_epoch=:epoch
        WHERE session_id=:session AND owns_pause=1""", {"epoch": epoch, "session": session_id})
    for row in service.store.all("""SELECT DISTINCT source_run_id FROM research_branches
            WHERE session_id=:session AND owns_pause=1""", {"session": session_id}):
        release(service, row["source_run_id"])


def released(service, source_run_id, epoch):
    service.db.execute("""UPDATE research_branches SET owns_pause=0
        WHERE source_run_id=:run AND control_epoch=:epoch AND status='merged'""",
        {"run": source_run_id, "epoch": epoch})


def dispatch_resume(service, command, payload):
    from aros_research.core.dispatch import branch_resume_allowed, observe
    from aros_research.core.store import encode

    if not branch_resume_allowed(service, command, payload):
        return None
    run_id, session_id = command["run_id"], command["session_id"]
    if "expected_revision" not in payload:
        actual = service.gateway.get(run_id)
        observe(service, actual)
        owns_pause = actual["status"] == "paused" and _owns_current_pause(service, command, payload, actual)
        with service.store.transaction(session_id):
            if not branch_resume_allowed(service, command, payload):
                return None
            current = service.store.one("SELECT state,payload FROM research_outbox WHERE command_id=:id",
                                        {"id": command["command_id"]})
            if current["state"] != "pending":
                return None
            payload.update(json.loads(current["payload"]))
            if "expected_revision" not in payload:
                if not owns_pause:
                    _superseded(service, command, payload)
                    return None
                payload["expected_revision"] = actual["revision"]
                payload["expected_event_seq"] = actual.get("last_event_seq")
                service.db.execute("UPDATE research_outbox SET payload=:payload WHERE command_id=:id",
                    {"payload": encode(payload), "id": command["command_id"]})
    # Reuse the accepted request after a lost response, even if a later pause
    # has changed the Run. A new revision would change the command's meaning.
    try:
        return service.gateway.control(run_id, "resume", payload.get("dispatch_id", command["command_id"]),
                                       expected_revision=payload["expected_revision"])
    except Exception as error:
        if getattr(error, "status", None) != 409:
            raise
        actual = service.gateway.get(run_id)
        observe(service, actual)
        if actual["revision"] == payload["expected_revision"]:
            raise
        progress = _noncontrol_progress(service, run_id, payload, actual)
        with service.store.transaction(session_id):
            if branch_resume_allowed(service, command, payload):
                if progress:
                    # The rejected wire was not accepted. Keep the same owner
                    # and outbox, with a distinct receipt for its new revision.
                    updated = {**payload, "expected_revision": actual["revision"],
                               "expected_event_seq": actual["last_event_seq"],
                               "dispatch_id": f"{command['command_id']}:revision:{actual['revision']}"}
                    service.db.execute("""UPDATE research_outbox SET payload=:payload,error=NULL
                        WHERE command_id=:id AND state='pending' AND payload=:previous""",
                        {"payload": encode(updated), "previous": encode(payload), "id": command["command_id"]})
                else:
                    _superseded(service, command, payload)
        return None


def _owns_current_pause(service, command, payload, actual):
    pauses = service.store.all("""SELECT o.command_id,o.state,n.id AS snapshot_id
        FROM research_branches b JOIN research_native_snapshots n ON n.id=b.snapshot_id
        LEFT JOIN research_outbox o ON o.command_id='branch-pause:' || b.id
        WHERE b.source_run_id=:run AND b.control_epoch=:epoch AND b.owns_pause=1
        ORDER BY b.rowid""",
        {"run": command["run_id"], "epoch": payload["control_epoch"]})
    if not pauses or actual.get("last_event_seq") is None:
        return False
    pause = pauses[0]
    source = service.store.one("SELECT snapshot FROM research_native_snapshots WHERE id=:id", {"id": pause["snapshot_id"]})
    snapshot = json.loads(source["snapshot"])
    if snapshot.get("last_event_seq") is None:
        return False
    events = _events_through(service, command["run_id"], snapshot["last_event_seq"], actual["last_event_seq"])
    imported = pause["command_id"] is None
    if (imported and snapshot.get("status") != "paused") or (not imported and pause["state"] != "done"):
        return False
    accepted = {row["command_id"] for row in pauses if row["state"] == "done"}
    owns_pause = imported
    for event in events:
        if event["kind"] != "status_changed":
            continue
        command_id = event["data"].get("command_id")
        if command_id in accepted:
            owns_pause = True
        elif owns_pause or command_id:
            return False
    return owns_pause


def _noncontrol_progress(service, run_id, payload, actual):
    after, through = payload.get("expected_event_seq"), actual.get("last_event_seq")
    if actual["status"] != "paused" or after is None or through is None or through <= after:
        return False
    return all(event["kind"] != "status_changed"
               for event in _events_through(service, run_id, after, through))


def _events_through(service, run_id, after, through):
    events = [event for event in service.gateway.events(run_id, after=after) if event["seq"] <= through]
    if len(events) != through - after or any(event["seq"] != after + index + 1
                                            for index, event in enumerate(events)):
        raise ValueError("Run control history is incomplete")
    return events


def _superseded(service, command, payload):
    service.db.execute("UPDATE research_outbox SET state='superseded',error=NULL WHERE command_id=:id AND state='pending'",
                       {"id": command["command_id"]})
    released(service, command["run_id"], payload["control_epoch"])
