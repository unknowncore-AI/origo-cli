"""Propagate Session cancellation to its registered logical support owners."""
from contextlib import ExitStack

from .core.execution_control import interrupted
from .loop_work import coordinate
from .ttcs import TTCSService
from .ttcs._runs import digest


_CURRENT_LOOP = object()


def control(application, research, session_id, action, command_id, *, loop_id=_CURRENT_LOOP):
    """Run before acknowledging the Research domain-control outbox command.

    Omitted loop_id supports old commands; explicit None selects Session-only
    work. Pause/resume belongs to the native domain and never overwrites a task's
    independent manual pause. Owner commands provide cross-database replay.
    """
    if action not in {"pause", "resume", "cancel"}:
        raise ValueError("Use pause, resume or cancel")
    if research.db.in_transaction:
        raise RuntimeError("Support control must run outside a Research SQL transaction")
    if action != "cancel":
        return []
    with coordinate(research, session_id) as check, ExitStack() as stack:
        from .support_parent import MAIN_WORK
        from .preparatory_work import loop_filter
        session = research.store.require("research_sessions", session_id)
        if loop_id is _CURRENT_LOOP:
            loop_id = session["current_loop"]
        clause = "w.loop_id IS NULL" if loop_id is None else f"""({loop_filter(research, session_id, loop_id)} OR
            (w.loop_id IS NULL AND NOT ({MAIN_WORK})))"""
        values = {"session": session_id, "loop": loop_id, "after": ""}
        owners, cancelled = {}, []
        while True:
            works = research.store.all(f"""SELECT w.id,w.kind,w.task_id,w.loop_id FROM research_support_work w
                WHERE w.session_id=:session AND {clause} AND w.id>:after
                ORDER BY w.id LIMIT 200""", values)
            if not works:
                return cancelled
            check()
            for work in works:
                kind = work["kind"]
                if kind not in owners:
                    if kind == "ttcs":
                        owners[kind] = TTCSService(application.db_target(kind), application.gateway)
                    elif kind == "knowledge":
                        from .knowledge import KnowledgeService
                        from .support_api import SupportAPI
                        owners[kind] = KnowledgeService(SupportAPI(application).universe(),
                            state_path=application.db_target(kind), gateway=application.gateway)
                        stack.callback(owners[kind].close)
                    else:
                        raise ValueError("Unknown delegated task owner: " + kind)
                owner = owners[kind]
                if kind == "knowledge":
                    binding = owner.db.execute("SELECT current_task_id FROM knowledge_agent_tasks WHERE task_id=:task",
                                               {"task": work["task_id"]}).fetchone()
                    task = owner.get_task(binding["current_task_id"] if binding else work["task_id"])
                    domain = task["spec"]["domain"]
                    if (domain.get("session_id"), domain.get("loop_id")) != (session_id, work["loop_id"]):
                        raise ValueError("Knowledge task differs from its registered Session/Loop")
                    check()
                    owner.cancel(work["task_id"], scope=task["spec"]["scope"], session_id=session_id,
                                 command_id="support-cancel:" + digest([command_id, work["id"]]))
                    cancelled.append(work["task_id"])
                    continue
                task = owner.get(work["task_id"])
                if (task["parent"].get("session_id"), task["parent"].get("loop_id")) != (session_id, work["loop_id"]):
                    raise ValueError("TTCS task differs from its registered Session/Loop")
                check()
                if task["terminal"]:
                    # A projection may be terminal before a lost control response
                    # is acknowledged. Settle that owner's queue before domain ack.
                    owner.runs.flush("ttcs:" + work["task_id"])
                else:
                    owner.control(work["task_id"], "cancel", "support-cancel:" + digest([command_id, work["id"]]))
                    cancelled.append(work["task_id"])
            values["after"] = works[-1]["id"]


def sync_ttcs(research, owner, task_id):
    """Worker entry: a Session pause holds preparation without changing task control."""
    task = owner.get(task_id)
    session_id = task["parent"].get("session_id")
    if not session_id:
        return owner.sync(task_id, prepare=True)
    if research.db.in_transaction:
        raise RuntimeError("Support synchronization must run outside a Research SQL transaction")
    with coordinate(research, session_id) as check:
        session = research.store.require("research_sessions", session_id)
        loop_id = task["parent"].get("loop_id")
        if loop_id is None:
            from .preparatory_work import first_loop
            if first_loop(research, session_id, session["current_loop"]):
                loop_id = session["current_loop"]
        loop = research.store.require("research_loops", loop_id) if loop_id else None
        if loop and loop["session_id"] != session_id:
            raise ValueError("TTCS task Loop belongs to another Session")
        cancelled = (loop and loop["status"] == "cancelled") or (
            session["cancelled"] and loop_id == session["current_loop"])
        if session["cancelled"] and loop_id is None:
            from .support_parent import MAIN_WORK
            cancelled = bool(research.store.one(f"""SELECT w.id FROM research_support_work w
                WHERE w.kind='ttcs' AND w.task_id=:task AND NOT ({MAIN_WORK})""", {"task": task_id})) or cancelled
        if cancelled and not task["terminal"]:
            work = research.store.one("SELECT * FROM research_support_work WHERE kind='ttcs' AND task_id=:task",
                                      {"task": task_id})
            if not work or (work["session_id"], work["loop_id"]) != (session_id, task["parent"].get("loop_id")):
                return task
            check()
            owner.control(task_id, "cancel", "support-owner-cancel:" + work["id"])
        elif session["paused"] or interrupted(research, session_id):
            return task
        check()
        return owner.sync(task_id, prepare=True)
