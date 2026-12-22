"""Keep a research Loop open until its own delegated and background work returns."""
import json
from contextlib import contextmanager
from contextvars import ContextVar
from pathlib import Path

from .storage.sql import json_text
from .storage.locks import OperationBusy
from .support_parent import MAIN_WORK
from .support_results import TTCS_REPORT, outstanding, ready
from .preparatory_work import first_loop, loop_filter

_held = ContextVar("research_loop_work", default={})
_blocking = ContextVar("research_loop_work_blocking", default=True)


class LoopWorkBusy(OperationBusy):
    pass


@contextmanager
def nonblocking():
    token = _blocking.set(False)
    try:
        yield
    finally:
        _blocking.reset(token)


def check(service, session_id):
    """Verify the original operation lock after I/O, before committing work."""
    guard = _held.get().get((service.db.target, session_id))
    if guard is None:
        raise RuntimeError("Loop work must hold its Session coordination lock")
    guard()


@contextmanager
def coordinate(service, session_id):
    """Serialize changes to one Loop's work graph with its final commit."""
    from .storage.locks import operation_lock
    target = service.db.target
    key = (target, session_id)
    held = _held.get()
    if key in held:
        yield held[key]
        return
    path = Path(target.local_path).with_suffix(".loop-work") / session_id
    entered = False
    try:
        with operation_lock(target, path, "loop-work", session_id, blocking=_blocking.get()) as guard:
            entered = True
            token = _held.set({**held, key: guard})
            try:
                yield guard
                guard()
            finally:
                _held.reset(token)
    except OperationBusy as error:
        if entered or _blocking.get():
            raise
        raise LoopWorkBusy(str(error)) from error


def admit(service, session_id, loop_id):
    session = service.store.require("research_sessions", session_id)
    if session["cancelled"]:
        raise ValueError("The Session is cancelled; retain the task without admitting new work")
    if loop_id is None and session["current_loop"] is not None:
        if not first_loop(service, session_id, session["current_loop"]):
            raise ValueError("Only the first Agent Loop can adopt initial discussion work. "
                             "Delegate new work from the Main of an active Loop.")
        loop_id = session["current_loop"]
    if loop_id:
        loop = service.store.require("research_loops", loop_id)
        if (loop["session_id"] != session_id or session["current_loop"] != loop_id
                or loop["status"] not in {"active", "budget_exhausted"}):
            raise ValueError("New support work must remain in the owning unfinished Agent Loop")


def refresh(service, session_id):
    if service.db.in_transaction:
        raise RuntimeError("Execution observations must be read outside a research transaction")
    with coordinate(service, session_id):
        return _refresh(service, session_id)


def retire_cancelled_creates(service, session_id):
    """Close local preparations only after reconciliation confirmed no native Run."""
    with coordinate(service, session_id), service.store.transaction(session_id):
        check(service, session_id)
        absent = service.store.all("""SELECT id FROM research_runs WHERE session_id=:session
            AND status='pending_create' AND snapshot IS NULL AND EXISTS(
                SELECT 1 FROM research_outbox o WHERE o.run_id=research_runs.id
                AND o.operation='reconcile_create' AND o.state='retained')""", {"session": session_id})
        for run in absent:
            service.db.execute("UPDATE research_runs SET status='cancelled',consumed=1 WHERE id=:id", run)
            service.store.event(session_id, "run_creation_cancelled", {"run_id": run["id"], "native_exists": False})
        check(service, session_id)


def _refresh(service, session_id):
    from .core.dispatch import reconcile_cancelled_create, refresh as refresh_run
    for command in service.store.all("""SELECT * FROM research_outbox WHERE session_id=:session
            AND operation='reconcile_create' AND state='pending' ORDER BY seq""", {"session": session_id}):
        reconcile_cancelled_create(service, command)
        check(service, session_id)
    retire_cancelled_creates(service, session_id)
    session = service.store.require("research_sessions", session_id)
    loop_id = session["current_loop"]
    for run in running_agents(service, session_id, loop_id):
        if run["status"] != "pending_create":
            refresh_run(service, run["id"])
    execution = _execution(service, session)
    execution["support"] = service.support_work(service, session_id, loop_id) if service.support_work else None
    current = getattr(service, "_loop_execution", {})
    current[session_id] = execution
    service._loop_execution = current
    return execution


def _execution(service, session):
    session_id, loop_id = session["id"], session["current_loop"]
    preparation = first_loop(service, session_id, loop_id)
    reader = getattr(service.gateway, "jobs", None)
    jobs = []
    producers = []
    executions = []
    if reader:
        scope_sql = json_text(service.db.dialect, "control_data", "spec", "scope")
        loop_sql = json_text(service.db.dialect, "control_data", "spec", "domain", "loop_id")
        selected = loop_filter(service, session_id, loop_id, loop_sql)
        scopes = [json.loads(row["scope"]) for row in service.store.all(
            f"SELECT DISTINCT {scope_sql} AS scope FROM research_runs WHERE session_id=:session AND {selected}",
            {"session": session_id, "loop": loop_id})]
        current_scope = json.loads(session["scope"])
        if current_scope not in scopes:
            scopes.append(current_scope)
        for scope in scopes:
            after = None
            while True:
                page = reader(scope, session_id, loop_id=None if preparation else loop_id, outstanding_only=True, after=after)
                jobs.extend(page["items"])
                if after is None:
                    producers.extend(page.get("producer_runs", []))
                    executions.extend(page.get("active_executions", []))
                if not page["has_more"]:
                    break
                after = page["next_after"]
    jobs, producers, executions = _research_execution(service, session_id, jobs, producers, executions)
    if preparation:
        from .support_parent import MEMORY_ACTORS
        loop_sql = json_text(service.db.dialect, "control_data", "spec", "domain", "loop_id")
        sources = service.store.all(f"""SELECT id,kind,actor FROM research_runs
            WHERE session_id=:session AND {loop_sql} IS NULL""", {"session": session_id})
        independent = {row["id"] for row in sources if row["kind"] in {'spirit', 'dialogue', 'branch'}}
        memory = {row["id"] for row in sources if row["actor"] in MEMORY_ACTORS}
        jobs = [row for row in jobs if row["origin_run_id"] not in memory]
        executions = [row for row in executions if row["origin_run_id"] not in memory]
        producers = [row for row in producers if row["run_id"] not in independent | memory]
    return {"loop_id": loop_id, "jobs": jobs, "producer_runs": producers,
            "active_executions": executions}


def _observe_work(service, session_id):
    execution = _execution(service, service.store.require("research_sessions", session_id))
    execution["support"] = (service.support_work(service, session_id, execution["loop_id"], publish_results=False)
                            if service.support_work else None)
    return execution


def read(service, session_id):
    execution = _observe_work(service, session_id)
    with service.db.transaction():
        return view(service, session_id, execution=execution)


def step_work(service, session_id):
    """Count unfinished assignments and commands once. Results have their own delivery."""
    work = _observe_work(service, session_id)
    pending = (work["support"]["pending"] if work["support"] is not None else
               outstanding(service, session_id, work["loop_id"]))
    counts = {}
    for item in pending:
        state = item.get("status") or item["state"]
        if state in {"awaiting_main", "completed", "failed", "cancelled", "partial"}:
            continue
        states = counts.setdefault(item["kind"], {})
        states[state] = states.get(state, 0) + 1
    commands = {item["execution_id"] for item in work["active_executions"]}
    for job in work["jobs"]:
        if (job.get("receipt") or {}).get("status") not in {"completed", "failed", "cancelled", "timed_out"}:
            commands.add(job["execution_id"])
    if commands:
        counts["executions"] = len(commands)
    return {"loop_id": work["loop_id"], "jobs": work["jobs"], "in_flight": counts}


def _research_execution(service, session_id, jobs, producers, executions):
    """Native Session queries also include independently owned observer work."""
    run_ids = sorted({row["run_id"] for row in producers if row.get("domain") is None} |
                     {row["origin_run_id"] for row in [*jobs, *executions] if row.get("domain") is None})
    observers = set()
    for offset in range(0, len(run_ids), 400):
        values = {f"run{index}": value for index, value in enumerate(run_ids[offset:offset + 400])}
        names = ",".join(":" + key for key in values)
        observers.update(row["run_id"] for row in service.store.all(f"""SELECT run_id
            FROM research_observer_runs WHERE session_id=:session AND run_id IN ({names})""",
            {"session": session_id, **values}))
    def observer(row, key):
        domain = row.get("domain")
        return domain["kind"] == "observer" if domain is not None else row[key] in observers

    # Native ownership also covers observer context organizers. Older Host
    # projections without domain retain the existing registered-owner lookup.
    return ([row for row in jobs if not observer(row, "origin_run_id")],
            [row for row in producers if not observer(row, "run_id")],
            [row for row in executions if not observer(row, "origin_run_id")])


def running_agents(service, session_id, loop_id, *, exclude_run_id=None):
    loop = json_text(service.db.dialect, "control_data", "spec", "domain", "loop_id")
    selected = f"{loop}=:loop" if loop_id else f"{loop} IS NULL"
    if first_loop(service, session_id, loop_id):
        selected = f"({selected} OR ({loop} IS NULL AND kind='auxiliary' AND actor NOT IN ('Memory/Navigator','Memory/Spirit')))"
    exclude = "AND id!=:exclude" if exclude_run_id else ""
    return service.store.all(f"""SELECT id,actor,kind,status FROM research_runs
        WHERE session_id=:session AND {selected} AND status NOT IN ('completed','failed','cancelled')
        {exclude} ORDER BY created_at,id""",
        {"session": session_id, "loop": loop_id, "exclude": exclude_run_id})


def view(service, session_id, *, exclude_run_id=None, execution=None):
    session = service.store.require("research_sessions", session_id)
    loop_id = session["current_loop"]
    if execution is None:
        execution = getattr(service, "_loop_execution", {}).get(session_id)
    if execution and execution["loop_id"] != loop_id:
        execution = None
    jobs = execution["jobs"] if execution else None
    agents = running_agents(service, session_id, loop_id, exclude_run_id=exclude_run_id)
    producers = [run for run in (execution or {}).get("producer_runs", [])
                 if run.get("run_id") != exclude_run_id]
    executions = (execution or {}).get("active_executions", [])
    support = _support(service, session_id, loop_id, execution)
    pending_commits = service.store.all("""SELECT s.id AS step_id,s.run_id,s.ordinal,s.role,s.phase,s.error
        FROM research_steps s JOIN research_runs r ON r.id=s.run_id
        WHERE s.session_id=:session AND s.loop_id=:loop
        AND s.status NOT IN ('committed','cancelled') AND r.kind='core'
        AND r.status='completed' AND r.consumed=0 ORDER BY s.ordinal""",
        {"session": session_id, "loop": loop_id})
    return {"loop_id": loop_id, "agents": agents, "producer_runs": producers,
            "active_executions": executions, "support": support, "jobs": jobs,
            "pending_commits": pending_commits,
            "ready_to_finish": not agents and not producers and not executions and not support
                               and not pending_commits and jobs == []}


def _support(service, session_id, loop_id, execution):
    if service.support_work:
        from .support_lifecycle import unobserved
        owner = (execution or {}).get("support")
        if owner is None:
            return [{"state": "not_observed"}]
        pending = [{**item, "state": item["status"]} for item in owner["pending"]]
        if not owner["current_results"]:
            return pending
        for result_id in unobserved(service, owner["current_results"]):
            row = service.store.one("""SELECT w.id,w.kind,w.task_id FROM research_support_work w
                JOIN research_support_results r ON r.work_id=w.id WHERE r.id=:result""", {"result": result_id})
            pending.append({**(row or {}), "result_id": result_id, "state": "awaiting_main"})
    else:
        pending = outstanding(service, session_id, loop_id)
    # A terminal receipt can reach Main before an earlier branch finding.
    # Keep one entry per assignment without reopening previously closed Loops.
    selected = loop_filter(service, session_id, loop_id)
    covered = {item["id"] for item in pending if "id" in item}
    for report in service.store.all(f"""SELECT w.id,w.kind,w.task_id,r.id AS result_id
        FROM research_support_work w JOIN research_support_results r ON r.work_id=w.id
        WHERE w.session_id=:session AND {selected} AND {MAIN_WORK} AND w.kind='ttcs'
        AND EXISTS(SELECT 1 FROM research_loops WHERE id=:loop AND status='active')
        AND r.source_version LIKE '{TTCS_REPORT}%' AND r.observed_at IS NULL
        ORDER BY r.created_at,r.id""", {"session": session_id, "loop": loop_id}):
        if report["id"] not in covered:
            pending.append({**report, "state": "awaiting_main"})
            covered.add(report["id"])
    return pending


def can_start(service, session_id, *, caller_run_id=None):
    if caller_run_id is not None:
        from .spirit.communication import MAIN_ACTORS
        caller = service.store.require("research_runs", caller_run_id)
        independent = caller["kind"] in {"spirit", "dialogue"}
        if caller["kind"] == "branch":
            parent = service.store.one("SELECT kind FROM research_runs WHERE id=:run",
                                       {"run": caller["parent_run_id"]})
            independent = parent is not None and parent["kind"] in {"spirit", "dialogue"}
        if caller["session_id"] != session_id or caller["actor"] not in MAIN_ACTORS or not independent:
            raise ValueError("Only this Session's initiating independent Main may be excluded")
    state = view(service, session_id, exclude_run_id=caller_run_id)
    if state["ready_to_finish"]:
        return True
    session = service.store.require("research_sessions", session_id)
    if state["loop_id"] is None and not session["cancelled"]:
        allowed = {row["id"] for row in service.store.all("""SELECT id FROM research_runs
            WHERE session_id=:session AND kind IN ('auxiliary','spirit','dialogue','branch')""",
            {"session": session_id})}
        if caller_run_id:
            allowed.add(caller_run_id)
        background = {row["id"] for row in service.store.all("""SELECT id FROM research_support_work
            WHERE session_id=:session AND loop_id IS NULL AND delivery_mode='background'""",
            {"session": session_id})}
        return (state["jobs"] is not None and not state["pending_commits"]
                and all(row["id"] in allowed for row in state["agents"])
                and all(row["run_id"] in allowed for row in state["producer_runs"])
                and all(row.get("origin_run_id") in allowed for row in [*state["jobs"], *state["active_executions"]])
                and all(row.get("id") in background for row in state["support"]))
    if cancelled_handoff(service, session_id) is None:
        return False
    # Explicit cancellation retains terminal work for human inspection. It must
    # not require another model response or carry running work into a new Loop.
    return (not state["agents"] and not state["producer_runs"] and not state["active_executions"]
            and state["jobs"] is not None and all(
                (job.get("receipt") or {}).get("status") in {"completed", "failed", "cancelled", "timed_out"}
                for job in state["jobs"])
            and all(item["state"] == "awaiting_main" for item in state["support"]))


def cancelled_handoff(service, session_id):
    session = service.store.require("research_sessions", session_id)
    loop_id = session["current_loop"]
    loop = service.store.require("research_loops", loop_id) if loop_id else None
    if not session["cancelled"] and (not loop or loop["status"] != "cancelled"):
        return None
    selected = loop_filter(service, session_id, loop_id)
    results = service.store.all(f"""SELECT r.id FROM research_support_results r
        JOIN research_support_work w ON w.id=r.work_id WHERE w.session_id=:session
        AND {selected} AND r.observed_at IS NULL ORDER BY r.created_at,r.id""",
        {"session": session_id, "loop": loop_id})
    execution = getattr(service, "_loop_execution", {}).get(session_id) or {}
    return {"disposition": "retained_after_cancel", "source_loop_id": loop_id,
            "result_ids": [row["id"] for row in results],
            "execution_ids": [job["execution_id"] for job in execution.get("jobs", [])]}


def can_review(service, session_id, *, exclude_run_id=None):
    state = view(service, session_id, exclude_run_id=exclude_run_id)
    loop_id = state["loop_id"]
    # Completed support contributions are read by the concluding Main. They
    # need not have been read by the Main that originally delegated the work.
    execution_finished = state["jobs"] is not None and all(
        (job.get("receipt") or {}).get("status") in {"completed", "failed", "cancelled", "timed_out"}
        for job in state["jobs"])
    support_finished = (all(item["state"] == "awaiting_main" for item in state["support"])
                        if service.support_work else not loop_id or ready(service, session_id, loop_id))
    return (not state["agents"] and not state["producer_runs"] and not state["active_executions"]
            and execution_finished and support_finished)
