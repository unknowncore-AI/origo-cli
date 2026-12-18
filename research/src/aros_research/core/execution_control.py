"""Native Session execution state and the Research owner's durable control stream."""
from __future__ import annotations

import json

from aros_research.client import HarnessError
from .store import encode, now


def command_cursor(service, session_id):
    return service.db.execute("""SELECT COALESCE(MAX(seq),0) FROM research_outbox
        WHERE session_id=:session AND operation IN ('domain_control','domain_interruption')""",
        {"session": session_id}).fetchone()[0]


def read(service, session_id, *, scope=None):
    if service.db.in_transaction:
        raise RuntimeError("Execution-domain I/O must run outside a Research transaction")
    if scope is None:
        scope = json.loads(service.store.require("research_sessions", session_id)["scope"])
    state = service.gateway.domain_state(scope, session_id)
    if not isinstance(state, dict) or not {"scope", "session_id", "state", "revision", "interruption"} <= state.keys():
        raise RuntimeError("The Harness did not return execution-domain state")
    return state


def detail(service, session):
    session["execution_control"] = None
    if not service.db.in_transaction:
        try:
            session["execution_control"] = read(service, session["id"], scope=session["scope"])
        except Exception:
            pass
    return session


def details(service, sessions):
    for session in sessions:
        session["execution_control"] = None
    if not sessions or service.db.in_transaction:
        return sessions
    try:
        states = service.gateway.domain_states([
            {**session["scope"], "session_id": session["id"]} for session in sessions])
        by_session = {(state["scope"]["user_id"], state["scope"]["workspace_id"], state["session_id"]): state
                      for state in states
                      if {"scope", "session_id", "state", "revision", "interruption"} <= state.keys()}
        for session in sessions:
            key = (session["scope"]["user_id"], session["scope"]["workspace_id"], session["id"])
            session["execution_control"] = by_session.get(key)
    except Exception:
        pass
    return sessions


def blocked(service, session_id):
    session = service.store.require("research_sessions", session_id)
    if session["paused"] or session["cancelled"] or service.store.one("""SELECT command_id
            FROM research_outbox WHERE session_id=:session AND
            ((state='pending' AND operation IN ('domain_control','domain_interruption'))
             OR (state='rejected' AND operation='domain_interruption')) LIMIT 1""", {"session": session_id}):
        return True
    try:
        state = read(service, session_id, scope=json.loads(session["scope"]))
    except Exception:
        return True
    return state["state"] != "running" or state["interruption"] is not None


def interrupted(service, session_id):
    if service.store.one("""SELECT command_id FROM research_outbox
            WHERE session_id=:session AND operation='domain_interruption'
                AND state IN ('pending','rejected') LIMIT 1""", {"session": session_id}):
        return True
    return read(service, session_id)["interruption"] is not None


def interrupt_continuation(service, session_id, *, code, message, work):
    state = read(service, session_id)
    if state["interruption"] is not None:
        return
    with service.store.transaction(session_id):
        pending = service.store.one("""SELECT command_id FROM research_outbox
            WHERE session_id=:session AND operation='domain_interruption'
                AND state IN ('pending','rejected') LIMIT 1""", {"session": session_id})
        if pending is not None:
            return
        detected_at = now()
        service.store.event(session_id, "execution_interrupted", {"code": code, "message": message, "work": work})
        source = {"kind": "session", "session_id": session_id,
                  "event_seq": service.store.event_cursor(session_id)}
        service.store.enqueue(session_id, None, "domain_interruption", {
            "scope": state["scope"], "expected_revision": state["revision"],
            "interruption": {"code": code, "message": message, "detected_at": detected_at, "source": source}},
            f"session-interruption:{session_id}:{source['event_seq']}")
    dispatch_controls(service, session_id)


def _pending_error(service, command, error):
    with service.store.transaction(command["session_id"]):
        changed = service.db.execute("""UPDATE research_outbox SET error=:error
            WHERE command_id=:id AND state='pending' AND (error IS NULL OR error!=:error)""",
            {"error": f"{type(error).__name__}: {error}", "id": command["command_id"]}).rowcount
        if changed:
            service.store.event(command["session_id"], "domain_control_pending",
                                {"command_id": command["command_id"], "error": str(error)})


def _freeze_revision(service, command):
    payload = json.loads(command["payload"])
    if "expected_revision" in payload or (command["operation"] == "domain_control" and payload["action"] != "resume"):
        return payload
    actual = read(service, command["session_id"], scope=payload["scope"])
    with service.store.transaction(command["session_id"]):
        current = service.store.one("SELECT state,payload FROM research_outbox WHERE command_id=:id",
                                    {"id": command["command_id"]})
        if current["state"] != "pending":
            return None
        payload = json.loads(current["payload"])
        if (command["operation"] == "domain_interruption"
                and payload["interruption"]["code"] == "research_process_restart"
                and actual["interruption"] is not None):
            service.db.execute("UPDATE research_outbox SET state='superseded' WHERE command_id=:id AND state='pending'",
                               {"id": command["command_id"]})
            return None
        if "expected_revision" not in payload:
            if command["operation"] == "domain_control":
                if service.store.one("""SELECT command_id FROM research_outbox
                        WHERE session_id=:session AND operation='domain_control' AND seq>:seq LIMIT 1""",
                        {"session": command["session_id"], "seq": command["seq"]}):
                    service.db.execute("UPDATE research_outbox SET state='superseded' WHERE command_id=:id AND state='pending'",
                                       {"id": command["command_id"]})
                    return None
                if actual["interruption"] is not None:
                    # Missing revision cannot authorize clearing a new hold.
                    # Only the native owner returns a definitive wire conflict.
                    return payload
            payload["expected_revision"] = actual["revision"]
            service.db.execute("UPDATE research_outbox SET payload=:payload WHERE command_id=:id",
                               {"payload": encode(payload), "id": command["command_id"]})
            journal = service.store.one("SELECT result FROM research_commands WHERE id=:id",
                                        {"id": command["command_id"]})
            if journal:
                result = {**json.loads(journal["result"]), "expected_domain_revision": actual["revision"]}
                service.db.execute("UPDATE research_commands SET result=:result WHERE id=:id",
                                   {"result": encode(result), "id": command["command_id"]})
    return payload


def _raise_rejected(service, command_id):
    if command_id is None:
        return
    command = service.store.one("SELECT state,error FROM research_outbox WHERE command_id=:id", {"id": command_id})
    if command and command["state"] == "rejected":
        raise HarnessError(409, json.loads(command["error"]))


def retired_restart_commands(service, session_id=None):
    from aros_research.storage.sql import json_text
    code = json_text(service.db.dialect, "payload", "interruption", "code")
    session = "AND session_id=:session" if session_id is not None else ""
    rows = service.store.all(f"""SELECT * FROM research_outbox
        WHERE operation='domain_interruption' AND state='rejected' AND run_id IS NULL
          AND {code}='research_process_restart' {session} ORDER BY seq""",
        {"session": session_id} if session_id is not None else {})
    for command in rows:
        interruption = json.loads(command["payload"])["interruption"]
        source = interruption["source"]
        seq = source.get("event_seq")
        if (source.get("kind") != "session" or source.get("session_id") != command["session_id"]
                or not isinstance(seq, int) or seq <= 0 or interruption.get("message") is not None
                or command["command_id"] != f"session-interruption:{command['session_id']}:{seq}"):
            continue
        event = service.store.one("""SELECT kind,data FROM research_events
            WHERE session_id=:session AND seq=:seq""", {"session": command["session_id"], "seq": seq})
        if event and event["kind"] == "execution_interrupted" and json.loads(event["data"]) == {"code": "research_process_restart"}:
            yield command


def dispatch_controls(service, session_id, *, raise_for=None):
    """Deliver in outbox order; only a direct native control 409 is definitive."""
    if service.db.in_transaction:
        raise RuntimeError("Execution-domain dispatch must run outside a Research transaction")
    for command in retired_restart_commands(service, session_id):
        with service.store.transaction(session_id):
            service.db.execute("""UPDATE research_outbox SET state='superseded'
                WHERE command_id=:id AND state='rejected'""", {"id": command["command_id"]})
    _raise_rejected(service, raise_for)
    commands = service.store.all("""SELECT * FROM research_outbox WHERE session_id=:session
        AND operation IN ('domain_control','domain_interruption') AND state='pending' ORDER BY seq""", {"session": session_id})
    pending = False
    for command in commands:
        action = json.loads(command["payload"]).get("action")
        # An unknown request cannot admit a later resume. Stop intent can still
        # reach the native owner, whose revision protects it from an old resume.
        if pending and action not in {"pause", "cancel"}:
            continue
        current = service.store.one("SELECT state FROM research_outbox WHERE command_id=:id", {"id": command["command_id"]})
        if current["state"] != "pending":
            continue
        try:
            payload = _freeze_revision(service, command)
        except Exception as error:
            _pending_error(service, command, error)
            pending = True
            continue
        if payload is None:
            continue
        if command["operation"] == "domain_interruption":
            try:
                receipt = service.gateway.interrupt_domain(payload["scope"], session_id, payload["interruption"],
                    command["command_id"], expected_revision=payload["expected_revision"])
            except HarnessError as error:
                if error.status != 409:
                    _pending_error(service, command, error)
                    pending = True
                    continue
                with service.store.transaction(session_id):
                    service.db.execute("""UPDATE research_outbox SET state='rejected',error=:error
                        WHERE command_id=:id AND state='pending'""", {"error": encode(error.error), "id": command["command_id"]})
                    service.store.event(session_id, "execution_interruption_rejected",
                                        {"command_id": command["command_id"], "error": error.error})
                continue
            except Exception as error:
                _pending_error(service, command, error)
                pending = True
                continue
        else:
            try:
                revision = ({"expected_revision": payload["expected_revision"]} if "expected_revision" in payload else {})
                receipt = service.gateway.control_domain(payload["scope"], session_id, payload["action"],
                                                         command["command_id"], **revision)
            except HarnessError as error:
                if error.status != 409:
                    _pending_error(service, command, error)
                    pending = True
                    continue
                conflict = {**error.error, "code": "execution_control_conflict"}
                with service.store.transaction(session_id):
                    changed = service.db.execute("""UPDATE research_outbox SET state='rejected',error=:error
                        WHERE command_id=:id AND state='pending'""", {"error": encode(conflict), "id": command["command_id"]}).rowcount
                    if changed:
                        loop = service.store.one("""SELECT id FROM research_loops WHERE session_id=:session
                            AND 'loop-domain-resume:' || id=:command AND status='active'""",
                            {"session": session_id, "command": command["command_id"]})
                        if loop:
                            service.db.execute("UPDATE research_loops SET status='cancelled' WHERE id=:id",
                                               {"id": loop["id"]})
                            latest = service.store.one("""SELECT command_id FROM research_outbox
                                WHERE session_id=:session AND operation='domain_control' ORDER BY seq DESC LIMIT 1""",
                                {"session": session_id})
                            if latest["command_id"] == command["command_id"]:
                                service.db.execute("""UPDATE research_sessions SET cancelled=1
                                    WHERE id=:session AND current_loop=:loop""",
                                    {"session": session_id, "loop": loop["id"]})
                        service.store.event(session_id, "domain_control_rejected", {"command_id": command["command_id"], "error": conflict})
                _raise_rejected(service, raise_for)
                continue
            except Exception as error:
                _pending_error(service, command, error)
                pending = True
                continue
            try:
                if service.support_control:
                    loop_id = payload.get("loop_id", service.store.require("research_sessions", session_id)["current_loop"])
                    service.support_control(service, session_id, payload["action"], command["command_id"], loop_id=loop_id)
            except Exception as error:
                _pending_error(service, command, error)
                pending = True
                continue
        with service.store.transaction(session_id):
            changed = service.db.execute("""UPDATE research_outbox SET state='done',error=NULL
                WHERE command_id=:id AND state='pending'""", {"id": command["command_id"]}).rowcount
            if not changed:
                continue
            if command["operation"] == "domain_control" and payload["action"] == "resume":
                latest = service.store.one("""SELECT command_id FROM research_outbox WHERE session_id=:session
                    AND operation='domain_control' ORDER BY seq DESC LIMIT 1""", {"session": session_id})
                if latest["command_id"] == command["command_id"]:
                    cleared = service.db.execute("UPDATE research_sessions SET paused=0 WHERE id=:id AND cancelled=0",
                                                 {"id": session_id}).rowcount
                    if cleared:
                        from aros_research.spirit.branch_pause import human_resume
                        human_resume(service, session_id)
                service.db.execute("""UPDATE research_outbox SET state='superseded'
                    WHERE session_id=:session AND operation='domain_interruption' AND state='rejected' AND seq<:seq""",
                    {"session": session_id, "seq": command["seq"]})
            kind = "domain_control_applied" if command["operation"] == "domain_control" else "execution_interruption_registered"
            service.store.event(session_id, kind, {"command_id": command["command_id"], "receipt": receipt})
    return not pending
