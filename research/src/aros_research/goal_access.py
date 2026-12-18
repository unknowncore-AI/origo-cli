"""Human corrections and Spirit alignment share the versioned Session goal."""
import json
from .storage.sql import json_text

from .spirit.communication import MAIN_ACTORS, tool_result


def decision_matches_goal(service, session_id, revision, current_revision):
    """An authored clarification does not invalidate an actual human decision."""
    if revision > current_revision:
        return False
    return service.store.one("""SELECT g.revision FROM research_goals g
        LEFT JOIN research_messages m ON m.id=g.source_message_id
        WHERE g.session_id=:session AND g.revision>:revision AND g.revision<=:current
          AND (m.actor IS NULL OR m.actor!='SessionSpirit') LIMIT 1""",
        {"session": session_id, "revision": revision, "current": current_revision}) is None


def human_source(service, session_id, arguments, *, goal_revision=None):
    source = arguments.get("source_message_id")
    decision_id = arguments.get("decision_id")
    if bool(source) == bool(decision_id):
        raise ValueError("Cite one human source_message_id or answered decision_id for this correction")
    if decision_id:
        decision = service.store.require("research_decisions", decision_id)
        if (decision["session_id"] != session_id or decision["status"] != "resolved"
                or (goal_revision is not None and not decision_matches_goal(
                    service, session_id, decision["goal_revision"], goal_revision))):
            raise ValueError("The decision is pending, stale or belongs to another Session")
        event = service.store.one(f"""SELECT data FROM research_events
            WHERE session_id=:session AND kind='decision_resolved'
              AND {json_text(service.db.dialect, 'data', 'decision_id')}=:decision ORDER BY seq DESC LIMIT 1""",
            {"session": session_id, "decision": decision_id})
        if not event:
            raise ValueError("The decision has no saved human response")
        source = json.loads(event["data"])["message_id"]
    message = service.store.require("research_messages", source)
    if (message["session_id"] != session_id or message["actor"] != "human"
            or message["kind"] in {"goal_revision", "mode_revision"}):
        raise ValueError("Cite the original human message, not an agent response or derived goal record")
    return source


def goal_arguments(arguments):
    from .core.service import nonempty
    missing = [field for field in ("goal", "reason", "expected_revision") if field not in arguments]
    if missing:
        raise ValueError("Missing goal update fields: " + ", ".join(missing)
            + ". Supply goal as the complete Session goal, reason for the change, and "
              "expected_revision from session(action='read').goal_revision. task is for a new Agent Loop.")
    goal = nonempty(arguments["goal"], "goal")
    reason = nonempty(arguments["reason"], "reason")
    revision = arguments["expected_revision"]
    if type(revision) is not int or revision < 1:
        raise ValueError("expected_revision must be the current positive goal_revision from session(action='read')")
    return goal, reason, revision


def revise(service, session_id, arguments, *, actor, run_id, tool_call_id):
    if actor not in MAIN_ACTORS:
        raise ValueError("Only a Session Main can apply a human goal correction")
    goal, reason, revision = goal_arguments(arguments)
    source = human_source(service, session_id, arguments, goal_revision=revision)
    service.revise_goal(session_id, goal, reason=reason,
        expected_revision=revision, source_message_id=source,
        command_id=f"goal-tool:{run_id}:{tool_call_id}")
    result = service.store.one("SELECT * FROM research_goals WHERE session_id=:session AND revision=:revision",
                               {"session": session_id, "revision": revision + 1})
    return {"status": "completed", "result": tool_result(tool_call_id, result)}


def align(service, session_id, arguments, *, actor, run_id, tool_call_id):
    """Save a meaningful working-goal refinement with its actual Spirit author."""
    if actor != "SessionSpirit":
        raise ValueError("SessionSpirit maintains the aligned working goal")
    goal, reason, revision = goal_arguments(arguments)
    command = f"goal-alignment:{run_id}:{tool_call_id}"
    request = {"session_id": session_id, "goal": goal, "reason": reason,
               "expected_revision": revision, "run_id": run_id}
    with service.store.transaction(session_id, command_id=command):
        saved = service.store.replay(command, "align_goal", request)
        if saved is None:
            session = service.store.require("research_sessions", session_id)
            if revision != session["goal_revision"]:
                raise ValueError("Goal changed; read its current revision")
            current = service.store.one("SELECT goal FROM research_goals WHERE session_id=:session AND revision=:revision",
                {"session": session_id, "revision": revision})["goal"]
            if goal.strip() != current.strip():
                message = service.store.message(session_id, actor, [{"type": "text", "text": goal}],
                    kind="goal_revision", source_run_id=run_id, source_tool_call_id=tool_call_id)
                service._revise_goal(session, goal, reason, message, actor=actor)
                service._deliver_message(message, source_run_id=run_id)
                revision += 1
            saved = {"revision": revision}
            service.store.remember(command, "align_goal", request, saved)
        result = service.store.one("SELECT * FROM research_goals WHERE session_id=:session AND revision=:revision",
            {"session": session_id, "revision": saved["revision"]})
    return {"status": "completed", "result": tool_result(tool_call_id, result)}
