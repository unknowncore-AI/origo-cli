"""Connect saved Session Steps, Navigator work and published context."""
import json

from .core.models import resolve
from .database import StorageConfig
from .storage.sql import json_array_length
from .views import decode


def owner(application):
    from .long_memory import LongMemoryService
    from .support_api import SupportAPI, summary_counter
    from .universe_adapter import DreamingPublisher
    from .support_parent import children, publication
    from .long_memory.child_view import read
    api = SupportAPI(application)
    return LongMemoryService(application.db_target("long_memory"), application.gateway,
                             DreamingPublisher(api.universe()), token_counter=summary_counter(),
                             on_run_prepared=api.register_run,
                             child_work=lambda binding, snapshot: children(application, binding, snapshot),
                             child_work_view=lambda binding: read(application, binding),
                             publication_guard=lambda session_id: publication(application, session_id))


def published(application, session_id):
    if not application.has_domain("long_memory"):
        return None
    try:
        return owner(application).context(session_id)
    except KeyError:
        return None


def selected(application, session_id, *, task, exclude_sources=(), history_state=None):
    if not application.has_domain("long_memory"):
        return None
    memory = owner(application)
    try:
        memory.configuration(session_id)
    except KeyError:
        return None
    return memory.select_memory(session_id, task=task, exclude_sources=exclude_sources,
                                history_state=history_state)


def read_source(data_dir, gateway, ref, *, scope, offset=0, limit=65536, storage=None, research=None, caller=None):
    """Expand a selected original through the ordinary Knowledge read action."""
    import base64
    from .long_memory import LongMemoryService
    from .core.store import encode
    if type(offset) is not int or offset < 0 or type(limit) is not int or not 1 <= limit <= 1048576:
        raise ValueError("Use a nonnegative byte offset and a read size from 1 to 1048576")
    config = storage or StorageConfig.from_environment()
    path = config.target(data_dir / "long_memory.sqlite", "long_memory")
    if config.kind == "sqlite" and not path.local_path.is_file():
        raise KeyError(ref.get("version_id"))
    memory = LongMemoryService(path, gateway, None)
    session_id = ref["session_id"]
    owned = memory.configuration(session_id)["scope"]
    if (any(owned.get(key) != scope.get(key) for key in ("user_id", "workspace_id"))
            or (scope.get("project_id") and owned.get("project_id") not in (None, scope["project_id"]))):
        from .core.run_identity import registered
        from .long_memory.sources import inherited_source
        if research is None or caller is None or caller["scope"] != scope:
            raise KeyError(ref["version_id"])
        child = caller.get("domain", {}).get("session_id")
        if not (registered(research, session_id, caller) or (child and registered(research, child, caller)
                and inherited_source(research, ref, scope=scope, session_id=child))):
            raise KeyError(ref["version_id"])
    source = memory.read_source(session_id, ref)
    record = source["record"]
    if ref.get("view"):
        from .long_memory.model_view import record as reading_record
        record = reading_record(record, representation=ref["view"])
    content = encode(record).encode("utf-8")
    chunk = content[offset:offset + limit]
    try:
        text = chunk.decode("utf-8")
    except UnicodeDecodeError:
        text = None
    return {"ref": ref, "media_type": "application/json", "size_bytes": len(content), "offset": offset,
            "text": text, "data_base64": base64.b64encode(chunk).decode("ascii"),
            "next_offset": offset + len(chunk) if offset + len(chunk) < len(content) else None}


def configure(application, research, session_id, *, expected_revision=None, **changes):
    from .core.allowance import sync
    from .ttcs import NotReady
    if not sync(research, session_id):
        raise NotReady("The Session allowance update is still being applied")
    session = decode(research.store.require("research_sessions", session_id), "scope")
    memory = owner(application)
    try:
        current = memory.configuration(session_id)
    except KeyError:
        current = {"revision": 0, "enabled": True, "config": {}}
    if expected_revision is not None and current["revision"] != expected_revision:
        from .ttcs import Conflict
        raise Conflict("Long-memory configuration changed")
    allowed = {"enabled", "dense_interval", "sparse_interval", "output_limits", "models"}
    if set(changes) - allowed:
        raise ValueError("Configure enabled, Dense/Sparse intervals, output limits and module models")
    model, fallbacks = resolve(research, session_id, "Memory/Navigator")
    old = current["config"]
    from .long_memory.agent import execution
    values = {"model": model, "fallback_models": fallbacks, "budget": {},
              "budget_group_id": research.store.one("SELECT group_id FROM research_budget_groups WHERE session_id=:session", {"session": session_id})["group_id"],
              "workspace_root": session["workspace_root"], "working_directory": session["working_directory"],
              "dense_interval": old.get("dense_interval", 9), "sparse_interval": old.get("sparse_interval", 3),
              "output_limits": old.get("output_limits", {"dense": 32000, "sparse": 10000, "review": 10000}),
              "models": old.get("models", {})}
    values.update(execution(research, session))
    enabled = changes.pop("enabled", bool(current["enabled"]))
    values.update(changes)
    goal = research.store.one("SELECT goal FROM research_goals WHERE session_id=:session AND revision=:revision",
                             {"session": session_id, "revision": session["goal_revision"]})["goal"]
    if (old == values and bool(current["enabled"]) == enabled and current.get("goal") == goal
            and current.get("scope") == session["scope"]):
        return current
    return memory.configure(session_id, scope=session["scope"], goal=goal, enabled=enabled,
                            expected_revision=current["revision"], **values)


def pending_capture(research):
    from .long_memory.human_inputs import CAPTURE_COMMAND
    steps = json_array_length(research.db.dialect, "i.payload", "steps")
    return [row[0] for row in research.db.execute(f"""SELECT DISTINCT s.session_id FROM research_steps s
        LEFT JOIN research_history_cursors c ON c.session_id=s.session_id
        WHERE s.status='committed' AND s.ordinal>COALESCE(c.ordinal,0)
        UNION SELECT i.session_id FROM research_inherited_context i
        LEFT JOIN research_inherited_history_cursors c ON c.session_id=i.session_id
        WHERE {steps}>COALESCE(c.position,0)
        UNION SELECT c.session_id FROM research_history_cursors c
        WHERE c.ordinal>0 AND NOT EXISTS(SELECT 1 FROM research_commands r WHERE r.id=:prefix || c.session_id)
        UNION SELECT c.session_id FROM research_inherited_history_cursors c
        WHERE c.position>0 AND NOT EXISTS(SELECT 1 FROM research_commands r WHERE r.id=:prefix || c.session_id)""",
        {"prefix": CAPTURE_COMMAND})]


def capture(application, research, session_id):
    from .loop_work import coordinate
    from .purge import session_selected
    with coordinate(research, session_id):
        if session_selected(research, session_id):
            return
        return _capture(application, research, session_id)


def _capture(application, research, session_id):
    from .long_memory.human_inputs import attach, upgrade_capture
    configure(application, research, session_id)
    upgrade_capture(research, session_id)
    memory = owner(application)
    steps = json_array_length(research.db.dialect, "i.payload", "steps")
    inherited = research.store.one(f"""SELECT i.payload,COALESCE(c.position,0) AS position
        FROM research_inherited_context i LEFT JOIN research_inherited_history_cursors c ON c.session_id=i.session_id
        WHERE i.session_id=:session AND {steps}>COALESCE(c.position,0)""", {"session": session_id})
    if inherited:
        from .context import history_step_is_complete
        from .context.history_selection import inherited_records
        payload = json.loads(inherited["payload"])
        sources = inherited_records(payload)
        batch = sources[inherited["position"]:inherited["position"] + 32]
        memory.record_steps(session_id, attach(research, session_id,
            [step for step in batch if history_step_is_complete(step)], inherited=payload))
        position = inherited["position"] + len(batch)
        with research.store.transaction(session_id):
            research.db.execute("""INSERT INTO research_inherited_history_cursors(session_id,position)
                VALUES(:session,:position) ON CONFLICT(session_id) DO UPDATE SET position=CASE
                WHEN research_inherited_history_cursors.position>excluded.position THEN research_inherited_history_cursors.position
                ELSE excluded.position END""", {"session": session_id, "position": position})
        if position < len(sources):
            return
    rows = research.store.all("""SELECT s.id,s.ordinal,s.role,s.phase,s.meta_trace,s.artifacts,s.loop_id,s.run_id,s.status
        FROM research_steps s LEFT JOIN research_history_cursors c ON c.session_id=s.session_id
        WHERE s.session_id=:session AND s.status='committed' AND s.ordinal>COALESCE(c.ordinal,0)
        ORDER BY s.ordinal LIMIT 32""", {"session": session_id})
    if not rows:
        return
    memory.record_steps(session_id, attach(research, session_id, [decode(row, "meta_trace", "artifacts") for row in rows]))
    with research.store.transaction(session_id):
        research.db.execute("""INSERT INTO research_history_cursors(session_id,ordinal) VALUES(:session,:ordinal)
            ON CONFLICT(session_id) DO UPDATE SET ordinal=CASE
            WHEN research_history_cursors.ordinal>excluded.ordinal THEN research_history_cursors.ordinal
            ELSE excluded.ordinal END""", {"session": session_id, "ordinal": rows[-1]["ordinal"]})


def admit(application, research, session_id):
    session = research.store.require("research_sessions", session_id)
    if session["paused"] or session["cancelled"]:
        return None
    configure(application, research, session_id)
    job = owner(application).tick(session_id)
    if job:
        observe(application, research, job)
    return job


def observe(application, research, job, *, on_run_observed=None):
    memory = None
    for branch in job["branches"]:
        run_id = branch.get("run_id")
        if not run_id:
            if branch.get("native_created") is False and branch["status"] in {"failed", "cancelled"}:
                from .support_results import _retire_uncreated
                _retire_uncreated(research, job["session_id"], branch["planned_run_id"], job["job_id"],
                                  status=branch["status"])
            continue
        saved = research.store.one("SELECT revision,consumed FROM research_runs WHERE id=:run", {"run": run_id})
        if saved and saved["consumed"] and saved["revision"] == branch.get("revision"):
            continue
        snapshot = branch.get("snapshot")
        if snapshot is None:
            memory = memory or owner(application)
            snapshot = memory.run_snapshot(job["job_id"], run_id)
        if snapshot is not None:
            research.observe_related_run(snapshot, actor="Memory/Navigator")
            if on_run_observed is not None:
                on_run_observed(snapshot)
            from .auxiliary_recovery import at_capacity
            if at_capacity(snapshot):
                from .context_recovery import ContextRecovery
                ContextRecovery(application, research).automatic(job["session_id"], run_id=run_id)


def advance(application, research, job_id, *, on_run_observed=None):
    memory = owner(application)
    job = memory.sync(job_id)
    observe(application, research, job, on_run_observed=on_run_observed)
    from .long_memory.revisions import latest, resume
    authored = latest(memory, job["session_id"])
    if authored and authored["status"] == "publishing":
        resume(memory, job["session_id"], authored["revision"])
        _revision_feedback(research, memory, job["session_id"])
    result = memory.publish(job_id) if job["status"] in {"ready", "publishing"} else job
    if result["status"] == "published":
        from .long_memory.files import sync
        sync(memory, job["session_id"])
        _revision_feedback(research, memory, job["session_id"])
    return result


def _author():
    from .human_identity import current_user_id
    return {"kind": "human", "user_id": current_user_id()}


def _revision_feedback(research, memory, session_id):
    from .context.compiler import text_message
    from .core.store import encode
    from .long_memory.revisions import latest
    record = latest(memory, session_id)
    if not record or record["status"] != "published":
        return
    command = f"memory-revision-feedback:{session_id}:{record['revision']}"
    request = {"ref": record["ref"]}
    with research.store.transaction(session_id, command_id=command):
        if research.store.replay(command, "memory_revision_feedback", request):
            return
        for run in research.store.all("""SELECT id FROM research_runs WHERE session_id=:session
                AND kind IN ('core','spirit','dialogue') AND consumed=0
                AND status IN ('pending_create','ready','running','waiting','paused')""", {"session": session_id}):
            notice = {"revision": record["revision"], "source": record["request"]["source"],
                      "changed_modules": list(record["request"]["modules"]),
                      "previous_ref": record["request"]["expected_ref"],
                      "read": {"action": "read", "ref": record["ref"]},
                      "changes": {"action": "read", "ref": record["ref"], "pointer": "/amendment"}}
            ident = command + ":" + run["id"]
            message = text_message(ident, "user", "The formal memory for this Session was revised. "
                "Read the exact amendment and published version for the current work. Original human input, "
                "goal, conditions and completed tool observations remain authoritative.\n" + encode(notice))
            research.store.enqueue(session_id, run["id"], "input", message, ident)
        research.store.remember(command, "memory_revision_feedback", request, {"accepted": True})


def revise(application, research, session_id, *, expected_ref, modules, command_id):
    research.store.require("research_sessions", session_id)
    memory = owner(application)
    result = memory.revise(session_id, expected_ref=expected_ref, modules=modules, command_id=command_id, source=_author())
    _revision_feedback(research, memory, session_id)
    application.wake(session_id)
    return result


def sync_files(application, research, session_id):
    """Run at file-change/active-Session boundaries, not a whole-tree scan."""
    from .long_memory.files import sync
    research.store.require("research_sessions", session_id)
    memory = owner(application)
    try:
        memory.configuration(session_id)
    except KeyError:
        return []  # No Navigator publication/configuration yet.
    result = sync(memory, session_id)
    _revision_feedback(research, memory, session_id)
    return result


def task_input(application, research, session_id, job_id, *, text, command_id):
    research.store.require("research_sessions", session_id)
    memory = owner(application)
    if memory.get(job_id)["session_id"] != session_id:
        raise KeyError(job_id)
    memory.input(job_id, text, command_id, source=_author())
    application.wake(session_id)
    return memory.get(job_id)


def view(application, research, session_id):
    research.store.require("research_sessions", session_id)
    memory = owner(application)
    try:
        config = memory.configuration(session_id)
    except KeyError:
        return {"session_id": session_id, "configured": False, "active_job_id": None, "published_memory": None}
    return {**config, "configured": True, "plan": memory.plan(session_id),
            "active_job_id": config["active_job"],
            "published_memory": memory.context(session_id)}


def job_action(application, research, session_id, job_id, action=None, *, command_id=None,
               child_after=None, child_limit=100):
    research.store.require("research_sessions", session_id)
    memory = owner(application)
    job = memory.get(job_id, child_after=child_after, child_limit=child_limit)
    if job["session_id"] != session_id:
        raise KeyError(job_id)
    if action == "retry":
        result = memory.retry(job_id, command_id)
    elif action in {"pause", "resume", "cancel"}:
        result = memory.control(job_id, action, command_id)
    elif action is None:
        return job
    else:
        raise ValueError("Choose pause, resume, cancel or retry")
    observe(application, research, result)
    return result
