"""Human budget changes preserve consumed work and absolute Harness counters."""
import json

from .store import identity
from .dispatch import collect_usage, observe
from .allowance import register

UNSET = object()


def positive(value, name):
    if type(value) is not int or value <= 0:
        raise ValueError(f"{name} must be a positive integer")
    return value


def update_budget(service, session_id, *, max_steps=UNSET, max_total_tokens=UNSET,
                  loop_max_steps=UNSET, run_max_turns=UNSET, command_id=None, include_snapshot=True):
    changes = {key: value for key, value in {
        "max_steps": max_steps, "max_total_tokens": max_total_tokens,
        "loop_max_steps": loop_max_steps, "run_max_turns": run_max_turns,
    }.items() if value is not UNSET}
    if not changes:
        raise ValueError("Supply a Session, Loop or Run budget change")
    for key, value in changes.items():
        if value is not None:
            if key == "max_steps":
                if type(value) is not int or value < 0:
                    raise ValueError("max_steps must be a nonnegative integer")
            else:
                positive(value, key)
    request = {"session_id": session_id, **changes}
    command_id = command_id or identity("budget")
    if service.store.replay(command_id, "update_budget", request):
        return service.snapshot(session_id) if include_snapshot else {"id": session_id}
    service.store.require("research_sessions", session_id)
    candidates = service.store.all("""SELECT id FROM research_runs
        WHERE session_id=:session AND consumed=0
        AND status NOT IN ('pending_create','completed','failed','cancelled')""", {"session": session_id})
    for row in candidates:
        observed = service.gateway.get(row["id"])
        observe(service, observed)
        collect_usage(service, row["id"])
    with service.store.transaction(session_id, command_id=command_id):
        if not service.store.replay(command_id, "update_budget", request):
            current = service.store.require("research_sessions", session_id)
            used = service._usage(session_id)["known_total_tokens"]
            step_count = service._step_count(session_id)
            total = current["max_total_tokens"] if max_total_tokens is UNSET else max_total_tokens
            steps = current["max_steps"] if max_steps is UNSET else max_steps
            if (steps is not None and steps < step_count) or (total is not None and total < used):
                raise ValueError("A budget cannot be less than already consumed Steps or known tokens")
            service.db.execute("UPDATE research_sessions SET max_steps=:steps,max_total_tokens=:tokens WHERE id=:id",
                               {"steps": steps, "tokens": total, "id": session_id})
            if max_total_tokens is not UNSET:
                register(service, session_id)
                service.db.execute("UPDATE research_budget_groups SET revision=revision+1 WHERE session_id=:session", {"session": session_id})
            loop = service.store.one("SELECT * FROM research_loops WHERE id=:id", {"id": current["current_loop"]})
            if loop_max_steps is not UNSET:
                if loop is None or loop["status"] in {"completed", "cancelled"}:
                    raise ValueError("There is no unfinished Loop to resize")
                loop_used = service.db.execute("SELECT COUNT(*) FROM research_steps WHERE loop_id=:loop", {"loop": loop["id"]}).fetchone()[0]
                if loop_max_steps is not None and (loop_max_steps < loop_used or
                        (steps is not None and loop_max_steps > steps - (step_count - loop_used))):
                    raise ValueError("Loop budget must fit remaining Session Steps and already consumed work")
                service.db.execute("UPDATE research_loops SET max_steps=:steps WHERE id=:id", {"steps": loop_max_steps, "id": loop["id"]})
                loop["max_steps"] = loop_max_steps
            if loop and loop["status"] == "budget_exhausted":
                loop_used = service.db.execute("SELECT COUNT(*) FROM research_steps WHERE loop_id=:loop", {"loop": loop["id"]}).fetchone()[0]
                if ((steps is None or step_count < steps) and
                        (loop["max_steps"] is None or loop_used < loop["max_steps"]) and
                        (total is None or used < total)):
                    service.db.execute("UPDATE research_loops SET status='active' WHERE id=:id", {"id": loop["id"]})
            updated = []
            if run_max_turns is not UNSET:
                for row in service.store.all("""SELECT id,snapshot,usage FROM research_runs
                        WHERE session_id=:session AND consumed=0
                        AND status NOT IN ('completed','failed','cancelled')""", {"session": session_id}):
                    snapshot = json.loads(row["snapshot"]) if row["snapshot"] else None
                    if run_max_turns is not None and snapshot is not None and run_max_turns < snapshot["turn_count"]:
                        raise ValueError("Run turn budget cannot discard already completed turns")
                    service.store.enqueue(session_id, row["id"], "budget",
                        {"changes": {"max_turns": run_max_turns}}, f"{command_id}:{row['id']}")
                    updated.append(row["id"])
            result = {"session_id": session_id, "changes": changes, "updated_runs": updated}
            service.store.event(session_id, "budget_updated", result)
            service.store.remember(command_id, "update_budget", request, result)
    return service.snapshot(session_id) if include_snapshot else {"id": session_id}
