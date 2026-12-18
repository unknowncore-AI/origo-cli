"""Current Main selection shared by live human delivery and durable replies."""
from aros_research.core.service import TERMINAL


def branch_plan(service, source_run_id, *, create=True):
    pending = service.store.one("""SELECT b.run_id,b.id FROM research_branches b JOIN research_runs r ON r.id=b.run_id
        WHERE b.source_run_id=:source AND b.status='running' AND r.status NOT IN ('completed','failed','cancelled')
        ORDER BY b.rowid DESC LIMIT 1""", {"source": source_run_id})
    return ({"kind": "reuse", "run_id": pending["run_id"], "branch_id": pending["id"]} if pending
            else {"kind": "branch", "source_run_id": source_run_id} if create else None)


def current_main(service, session_id, recipient=None):
    current = service.store.one("""SELECT r.id,r.actor,r.kind,r.status,r.consumed,t.id AS step_id
        FROM research_runs r JOIN research_steps t ON t.run_id=r.id
        WHERE r.session_id=:session AND r.kind='core' AND t.status NOT IN ('committed','cancelled')
        ORDER BY t.ordinal DESC LIMIT 1""", {"session": session_id})
    if current and recipient in (None, current["actor"]):
        if current["status"] in TERMINAL:
            dialogue = service.store.one("""SELECT id,actor,kind,status,consumed FROM research_runs
                WHERE session_id=:session AND step_id=:step AND actor=:actor AND kind='dialogue'
                ORDER BY rowid DESC LIMIT 1""",
                {"session": session_id, "step": current["step_id"], "actor": current["actor"]})
            if dialogue:
                return dialogue
        return current
    params = {"session": session_id}
    actor_filter = ""
    if recipient:
        actor_filter = "AND actor=:actor"
        params["actor"] = recipient
    return service.store.one(f"""SELECT id,actor,kind,status,consumed FROM research_runs
        WHERE session_id=:session AND kind IN ('spirit','dialogue') {actor_filter}
        AND consumed=0 AND status NOT IN ('completed','failed','cancelled')
        ORDER BY rowid DESC LIMIT 1""", params)


def reply_route(service, session_id, recipient=None):
    """Return the responsible Main and its reply plan; never start or advance work."""
    current = current_main(service, session_id, recipient)
    if current is None:
        plan = ({"kind": "dialogue", "actor": recipient} if recipient and recipient != "SessionSpirit"
                else {"kind": "spirit"})
    elif current["status"] in {"pending_create", "ready"}:
        plan = branch_plan(service, current["id"], create=False) or {"kind": "reuse", "run_id": current["id"]}
    elif current["status"] in TERMINAL and current["consumed"]:
        plan = ({"kind": "spirit"} if current["actor"] == "SessionSpirit" else
                {"kind": "dialogue", "actor": current["actor"]})
        plan["source_run_id"] = current["id"]
    else:
        plan = branch_plan(service, current["id"])
    return current, plan
