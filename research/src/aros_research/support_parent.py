"""Ownership of work delegated by an independent support task."""
import json
from contextlib import contextmanager


# Spirit maintains its own memory in an auxiliary Run. Older Runs used Memory/Spirit.
SPIRIT_MEMORY_ACTORS = frozenset({"SessionSpirit", "Memory/Spirit"})
MEMORY_ACTORS = SPIRIT_MEMORY_ACTORS | {"Memory/Navigator"}
MAIN_WORK = """NOT EXISTS(SELECT 1 FROM research_runs origin
    WHERE origin.id=w.origin_run_id AND origin.kind='auxiliary'
    AND origin.actor IN ('Memory/Navigator','SessionSpirit','Memory/Spirit'))"""


def memory_run(run):
    return run["kind"] == "auxiliary" and run["actor"] in MEMORY_ACTORS


@contextmanager
def publication(application, session_id):
    """Coordinate final Memory admission with mutations to its delegated work."""
    from .loop_work import coordinate
    with application.service() as research, coordinate(research, session_id) as check:
        from .purge import ensure_not_purging
        ensure_not_purging(research, "session", session_id)
        yield check
        check()


def admit_continuation(application, research, kind, task_id, session_id, loop_id):
    from .loop_work import admit, check
    check(research, session_id)
    work = research.store.one("""SELECT w.*,r.actor FROM research_support_work w
        LEFT JOIN research_runs r ON r.id=w.origin_run_id AND r.kind='auxiliary'
        WHERE w.kind=:kind AND w.task_id=:task""", {"kind": kind, "task": task_id})
    if not work or work["actor"] not in MEMORY_ACTORS:
        admit(research, session_id, loop_id)
        return
    if work["session_id"] != session_id or work["loop_id"] != loop_id:
        raise ValueError("Continuation must retain the original Memory delegation")
    if work["actor"] == "Memory/Navigator":
        from .long_memory_access import owner
        memory = owner(application)
    else:
        from .spirit.memory_access import owner
        memory = owner(application, research)
    binding = memory.task_binding(work["origin_run_id"])
    job = memory.get(binding["job_id"])
    if (binding["session_id"] != session_id or binding["domain"].get("loop_id") != loop_id
            or job["status"] not in {"running", "ready", "paused", "needs_attention"}):
        raise ValueError("Continue this contribution through its unfinished Memory task")
    session = research.store.require("research_sessions", session_id)
    if session["cancelled"]:
        raise ValueError("The Session is cancelled; retain the task without admitting new work")
    if loop_id is not None:
        admit(research, session_id, loop_id)


def admit_run(service, spec):
    from .loop_work import admit
    domain = spec["domain"]
    run = service.store.one("SELECT * FROM research_runs WHERE id=:run", {"run": spec["run_id"]})
    if run and memory_run(run):
        saved = json.loads(run["spec"])
        if saved["domain"] != domain or saved["scope"] != spec["scope"]:
            raise ValueError("Memory delegation must retain its registered task identity")
        session = service.store.require("research_sessions", run["session_id"])
        if session["paused"] or session["cancelled"] or run["status"] in {"completed", "failed", "cancelled", "paused"}:
            raise ValueError("Stopped Memory work cannot admit a new child task")
        if domain.get("loop_id"):
            admit(service, domain["session_id"], domain["loop_id"])
        return
    admit(service, domain["session_id"], domain.get("loop_id"))


def children(application, binding, snapshot):
    """Return results to the exact Memory batch/job that owns their delegation."""
    from .loop_work import coordinate
    from .support_lifecycle import refresh_works
    from .support_results import observe, _message, _received, TERMINAL
    from .core.dispatch import observe as observe_run
    from .client import HarnessError

    session_id, run_id = binding["session_id"], snapshot["spec"]["run_id"]
    origin_ids = list(dict.fromkeys(binding["run_ids"]))
    with application.service() as research, coordinate(research, session_id) as check:
        session = research.store.require("research_sessions", session_id)
        held = bool(session["paused"] or session["cancelled"])
        from .job_results import memory_children
        jobs = memory_children(research, binding, snapshot, held=held)
        works = []
        for start in range(0, len(origin_ids), 400):
            values = {f"run{i}": value for i, value in enumerate(origin_ids[start:start + 400])}
            names = ",".join(":" + key for key in values)
            works.extend(research.store.all(f"""SELECT * FROM research_support_work
                WHERE session_id=:session AND origin_run_id IN ({names}) ORDER BY created_at,id""",
                {**values, "session": session_id}))
        if not works:
            return {"messages": [], **jobs}
        state = refresh_works(application, research, works)
        received_ids = set()
        observe(research, snapshot, origin_run_ids=origin_ids, received=received_ids)
        check()
        if held:
            return {"pending": [{"state": "cancelled" if session["cancelled"] else "paused"}], "messages": [],
                    "initial_job_deliveries": []}
        messages = []
        current_ids = set(state["current_results"])
        for work in works:
            rows = research.store.all("SELECT * FROM research_support_results WHERE work_id=:work AND observed_at IS NULL",
                                      {"work": work["id"]})
            for row in rows:
                if row["id"] not in current_ids:
                    continue
                if row["id"] in received_ids and snapshot["status"] not in TERMINAL:
                    continue
                # Result identity stays stable through successive native attempts.
                message = _message(research, {**row, "kind": work["kind"]}, work["origin_run_id"],
                                   snapshot["spec"].get("working_directory", "."), spec=snapshot["spec"])
                with research.store.transaction(session_id):
                    research.db.execute("""UPDATE research_support_results SET target_run_id=:run,message_id=:message
                        WHERE id=:id AND observed_at IS NULL""",
                        {"id": row["id"], "run": run_id, "message": message["message_id"]})
                messages.append(message)
                if snapshot["status"] in TERMINAL:
                    continue
                from .support_results import _waiting_for_result
                if (_waiting_for_result(snapshot, work)
                        or any(item["message_id"] == message["message_id"] for item in snapshot["messages"])):
                    continue
                try:
                    updated = research.gateway.input(run_id, message, message["message_id"] + ":" + run_id)
                except HarnessError as error:
                    if error.status != 409 or research.gateway.get(run_id)["status"] not in TERMINAL:
                        raise
                    continue
                observe_run(research, updated)
                _received(research, {**row, "session_id": session_id}, run_id, message["message_id"])
                snapshot = updated
        return {"pending": [*state["pending"], *jobs["pending"]], "messages": messages,
                "initial_job_deliveries": jobs["initial_job_deliveries"]}
