"""Single-call Session actions with explicit human provenance; no language heuristics."""
from __future__ import annotations

from copy import deepcopy
import json

from .communication import MAIN_ACTORS, tool_result
from aros_research.loop_compat import LOOP_STARTED_KINDS, metadata


def _current_start_basis(service, session, *, message=None, decision=None):
    """Keep a new Loop's human basis after its actual goal and dialogue boundary."""
    from aros_research.storage.sql import json_text
    if message and message["kind"] == "goal_revision":
        raise ValueError("Cite the original human instruction rather than a derived goal record")
    key, identifier, kind = (("message_id", message["id"], "message") if message else
                             ("decision_id", decision["id"], "decision_requested"))
    position = service.store.one(f"""SELECT seq FROM research_events WHERE session_id=:session
        AND kind=:kind AND {json_text(service.db.dialect, 'data', key)}=:id ORDER BY seq LIMIT 1""",
        {"session": session["id"], "kind": kind, "id": identifier})
    goal = service.store.one("""SELECT g.source_message_id FROM research_goals g
        LEFT JOIN research_messages m ON m.id=g.source_message_id
        WHERE g.session_id=:session AND (m.actor IS NULL OR m.actor!='SessionSpirit')
        ORDER BY g.revision DESC LIMIT 1""", {"session": session["id"]})
    # One explicit instruction may revise the goal and request work. Its exact
    # recorded goal source remains valid without another round of confirmation.
    same_goal_source = bool(message and goal and goal["source_message_id"] == message["id"])
    boundary = service.store.one(f"""SELECT COALESCE(MAX(seq),0) AS seq FROM research_events
        WHERE session_id=:session AND (
            (kind='goal_revised' AND :same_goal_source=0
                AND COALESCE({json_text(service.db.dialect, 'data', 'actor')},'human')!='SessionSpirit') OR kind='cancel'
            OR (kind IN {LOOP_STARTED_KINDS} AND {json_text(service.db.dialect, 'data', 'loop_id')}=:loop)
            OR (kind='spirit_completion_reviewed'
                AND {json_text(service.db.dialect, 'data', 'loop_id')}=:loop
                AND {json_text(service.db.dialect, 'data', 'status')}='stop'
                AND (CAST(:message AS TEXT) IS NULL OR COALESCE({json_text(service.db.dialect, 'data', 'source_message_id')},'')!=:message)))""",
        {"session": session["id"], "loop": session["current_loop"], "same_goal_source": int(same_goal_source),
         "message": message["id"] if message else None})
    if position is None or position["seq"] <= boundary["seq"]:
        raise ValueError("This instruction precedes the current goal or Agent Loop boundary; discuss the next goal and plan and use a fresh human reply or decision")


def _model_selection(choices):
    from aros_research.core.models import ACTORS, _role_source
    roles = {}
    for target in sorted(ACTORS):
        source = _role_source(choices, target)
        selected = choices["roles"].get(source, choices["default"])
        own = choices["default"] if target == "default" else choices["roles"].get(target, {})
        roles[target] = {"revision": own.get("revision", 0),
                         "source": source, "source_revision": selected["revision"],
                         "model": deepcopy(selected["model"]),
                         "fallback_models": deepcopy(selected.get("fallback_models", []))}
    return {"session_id": choices["session_id"], "roles": roles,
            **({"modes": deepcopy(choices["modes"])} if choices.get("modes") else {})}


def _available_models(service):
    from aros_research.client import HarnessError
    read = getattr(service.gateway, "model_connections", None)
    result = {"source": "host_saved_connections", "availability_checked": False, "connections": []}
    if read is None:
        return {**result, "status": "unavailable"}
    try:
        connections = read()
    except (HarnessError, OSError):
        return {**result, "status": "unavailable"}
    result["connections"] = [{"connection_id": item["connection_id"], "label": item["label"],
                              "configured": item["configured"], "model": deepcopy(item["model"]),
                              "model_selected": bool(item["model"].get("model", "").strip())}
                             for item in connections]
    return {**result, "status": "available"}


def _configure(service, session_id, arguments, *, actor, run_id, tool_call_id):
    from aros_research.core.budget import update_budget
    from aros_research.core.models import ACTORS, configure
    from aros_research.goal_access import human_source

    if actor not in MAIN_ACTORS:
        raise ValueError("Only a Session Main can apply a human configuration request")
    action = arguments["action"]
    if action == "configure_models":
        target = arguments["target"]
        if target not in ACTORS:
            raise ValueError("Unknown research model role")
        revision = arguments["expected_revision"]
        if type(revision) is not int or revision < 0:
            raise ValueError("Read the target model revision before configuring it")
        if type(arguments.get("apply_to_waiting", True)) is not bool:
            raise ValueError("apply_to_waiting must be a boolean")
    else:
        changes = {key: arguments[key] for key in
                   ("max_steps", "max_total_tokens", "loop_max_steps", "run_max_turns") if key in arguments}
        if not changes:
            raise ValueError("Supply an explicit human budget change; omitted limits stay unchanged")

    command = f"session-configuration:{run_id}:{tool_call_id}"
    request = {"session_id": session_id, "actor": actor, "arguments": arguments}
    # Persist the human basis before the owner runs; budget observation performs I/O.
    with service.store.transaction(session_id, command_id=command):
        source = service.store.replay(command, "session_configuration_source", request)
        if source is None:
            current = service.store.require("research_sessions", session_id)
            message_id = human_source(service, session_id, arguments, goal_revision=current["goal_revision"])
            source = {"source_message_id": message_id, "decision_id": arguments.get("decision_id")}
            service.store.remember(command, "session_configuration_source", request, source)

    if action == "configure_models":
        from aros_research.core.model_view import applications
        result = configure(service, session_id, model=arguments["model"], actor=target,
                           mode=arguments.get("mode"),
                           fallback_models=arguments.get("fallback_models", []),
                           apply_to_waiting=arguments.get("apply_to_waiting", True),
                           expected_revision=revision, command_id=command + ":apply")
        result = {"model_selection": _model_selection(result), "updated_runs": result["updated_runs"],
                  "applications": applications(service, session_id)}
    else:
        update_budget(service, session_id, **changes, command_id=command + ":apply")
        result = service.store.replay(command + ":apply", "update_budget", {"session_id": session_id, **changes})
    return {"status": "completed", "result": tool_result(tool_call_id, {"action": action, **source, **result})}


def _active_loop_arguments(arguments, active):
    if arguments.get("stage") is not None and arguments["stage"] != active["stage"]:
        raise ValueError("Continuing the current Agent Loop keeps its stage; align a new stage after this Loop finishes")
    if arguments.get("task") is not None:
        raise ValueError("task selects a new Agent Loop; an active Loop continues its current task and human corrections")
    if arguments.get("delivery_task") is not None:
        raise ValueError("delivery_task records the agreed plan when research starts")
    if "loop_max_steps" in arguments:
        raise ValueError("Use update_budget to change an existing Agent Loop limit")


def _check_agreed_delivery_start(service, session_id, arguments):
    if arguments.get("action") != "start_loop" or arguments.get("stage") != "delivery":
        return
    if service.store.one("""SELECT id FROM research_loops
            WHERE session_id=:session AND status='active' AND stage='delivery' LIMIT 1""",
            {"session": session_id}):
        raise ValueError(
            "A delivery Loop is already running with its saved task. Read the current Session before "
            "changing that task; starting another Loop does not update the work already in progress.")
    from aros_research.core.loops import agreed_delivery_of_active_research
    if agreed_delivery_of_active_research(service, session_id):
        raise ValueError(
            "A delivery is already recorded with the active research Loop. Its saved plan continues through "
            "that Loop's completion handoff, subject to human controls and budgets. Continue unfinished research. "
            "Only the Main assigned the Step handoff may return End, and only when the research task is complete. "
            "Do not start the same delivery separately or ask for authorization again.")


def _start_question(session):
    goal = session["original_goal"] or ""
    if any("\u4e00" <= char <= "\u9fff" for char in goal):
        return "按现在的目标继续做吗？", ["继续", "先讨论"]
    return "Go on with the research as the goal now stands?", ["Go on", "Keep discussing"]


def _input_start_source(service, run, tool_call_id):
    from aros_research.storage.sql import json_text

    snapshot = json.loads(run["snapshot"] or "{}")
    messages = snapshot.get("messages", [])
    boundary = next((index for index, message in enumerate(messages)
                     if message.get("role") == "assistant" and any(
                         call.get("tool_call_id") == tool_call_id
                         for call in message.get("tool_calls", []))), None)
    if boundary is None:
        return None
    inputs = messages[:boundary]
    bindings = service.store.all("""SELECT q.message_id,q.input_id,m.seq FROM research_replies q
        JOIN research_messages m ON m.id=q.message_id AND m.session_id=q.session_id
        WHERE q.session_id=:session AND q.run_id=:run AND m.actor='human'""",
        {"session": run["session_id"], "run": run["id"]})
    input_id = json_text(service.db.dialect, "o.payload", "message_id")
    bindings.extend(service.store.all(f"""SELECT m.id AS message_id,m.seq,{input_id} AS input_id
        FROM research_outbox o JOIN research_messages m ON m.session_id=o.session_id
          AND o.command_id='input:' || :run || ':' || m.id
        WHERE o.run_id=:run AND o.session_id=:session AND o.operation='input'
          AND m.actor='human' AND m.kind NOT IN ('goal_revision','mode_revision')""",
        {"session": run["session_id"], "run": run["id"]}))
    context = service.store.one("SELECT checkpoint FROM research_run_contexts WHERE run_id=:run",
                                {"run": run["id"]})
    source = json.loads(context["checkpoint"]).get("source_message_id") if context else None
    if source:
        original = service.store.one("""SELECT id AS message_id,seq FROM research_messages
            WHERE id=:id AND session_id=:session AND actor='human'""",
            {"id": source, "session": run["session_id"]})
        if original:
            bindings.append(original)
    mapped = {identifier: row for row in bindings
              for identifier in (row["message_id"], row.get("input_id")) if identifier}
    for index in range(len(inputs) - 1, -1, -1):
        message = inputs[index]
        if message.get("role") != "user":
            continue
        identifier = message["message_id"]
        if identifier in mapped:
            return mapped[identifier]["message_id"]
        if identifier.startswith("continuation-memory-"):
            from .continuity import organized_inputs
            covered = organized_inputs(service, run["id"], inputs[:index + 1])
            sources = [mapped[item] for item in covered if item in mapped]
            if sources:
                return max(sources, key=lambda row: row["seq"])["message_id"]
    return None


def handle_session(service, session_id, arguments, *, actor, run_id, tool_call_id):
    arguments = metadata(arguments)
    if arguments.get("action") in {"start_loop", "continue_research"}:
        from aros_research.loop_work import coordinate, refresh
        with coordinate(service, session_id):
            run = service.store.require("research_runs", run_id)
            if run["session_id"] != session_id or run["actor"] != actor:
                raise ValueError("Use the actual Run actor and Session")
            if run["status"] != "pending_create":
                from aros_research.support_results import observe
                observe(service, service.gateway.get(run_id))
            refresh(service, session_id)
            return _handle_session(service, session_id, arguments, actor=actor, run_id=run_id, tool_call_id=tool_call_id)
    return _handle_session(service, session_id, arguments, actor=actor, run_id=run_id, tool_call_id=tool_call_id)


def _handle_session(service, session_id, arguments, *, actor, run_id, tool_call_id):
    from aros_research.instruction_access import SESSION_OPERATIONS

    run = service.store.require("research_runs", run_id)
    if run["session_id"] != session_id or run["actor"] != actor:
        raise ValueError("Use the actual Run actor and Session")
    action = arguments.get("action")
    operation = SESSION_OPERATIONS.get(action, {})
    required = set(operation.get("required", ()))
    missing = required - arguments.keys()
    if missing:
        raise ValueError(f"session {action} requires {', '.join(sorted(required))}; "
                         f"missing: {', '.join(sorted(missing))}. " + operation["description"])
    if action in {"configure_models", "update_budget"}:
        return _configure(service, session_id, arguments, actor=actor, run_id=run_id, tool_call_id=tool_call_id)
    if action == "wait_for":
        from .awaiting import handle_wait
        return handle_wait(service, session_id, arguments, actor=actor, run_id=run_id, tool_call_id=tool_call_id)
    if action == "revise_mode":
        from aros_research.core.modes import tool
        return tool(service, session_id, arguments, actor=actor, run_id=run_id, tool_call_id=tool_call_id)
    if action == "revise_goal":
        from aros_research.goal_access import revise
        return revise(service, session_id, arguments, actor=actor, run_id=run_id, tool_call_id=tool_call_id)
    if action == "align_goal":
        from aros_research.goal_access import align
        return align(service, session_id, arguments, actor=actor, run_id=run_id, tool_call_id=tool_call_id)
    if action in {"read_instructions", "revise_instructions"}:
        from aros_research.instruction_access import tool
        return tool(service, session_id, arguments, actor=actor, run_id=run_id, tool_call_id=tool_call_id)
    if action == "read":
        from .session_read import read
        content = read(service, session_id, arguments, run)
        return {"status": "completed", "result": tool_result(tool_call_id, content)}
    if action not in {"start_loop", "continue_research"}:
        raise ValueError("Unsupported Session action")
    independent = run["kind"] in {"spirit", "dialogue"}
    if run["kind"] == "branch":
        source = service.store.one("SELECT kind FROM research_runs WHERE id=:id", {"id": run["parent_run_id"]})
        independent = source is not None and source["kind"] in {"spirit", "dialogue"}
    if actor not in MAIN_ACTORS or not independent:
        raise ValueError("Only an independent Main dialogue may start or continue a Loop; a Core Step cannot start another Loop")
    source_message = arguments.get("source_message_id")
    decision_id = arguments.get("decision_id")
    if not source_message and not decision_id:
        source_message = _input_start_source(service, run, tool_call_id)
    if source_message:
        message = service.store.require("research_messages", source_message)
        if message["session_id"] != session_id or message["actor"] != "human":
            raise ValueError("The cited instruction must be a human message in this Session")
        authorization = f"human-message:{source_message}"
    elif decision_id:
        decision = service.store.require("research_decisions", decision_id)
        current = service.store.require("research_sessions", session_id)
        from aros_research.goal_access import decision_matches_goal
        if (decision["session_id"] != session_id or decision["status"] != "resolved"
                or not decision_matches_goal(service, session_id, decision["goal_revision"], current["goal_revision"])):
            raise ValueError("The decision is pending, stale or belongs to another Session")
        authorization = f"human-decision:{decision_id}"
    else:
        _check_agreed_delivery_start(service, session_id, arguments)
        active = service.store.one("SELECT id,stage FROM research_loops WHERE session_id=:session AND status='active'",
                                   {"session": session_id})
        if action == "continue_research" and active:
            _active_loop_arguments(arguments, active)
        question, options = _start_question(service.store.require("research_sessions", session_id))
        decision = service.request_decision(session_id, question, options,
            actor=actor, run_id=run_id, tool_call_id=tool_call_id,
            command_id=f"session-decision:{run_id}:{tool_call_id}")
        return {"status": "waiting_for_human", "decision": decision}
    command = f"research-control:{session_id}:{authorization}"
    request = {"action": action, "mode": arguments.get("mode"), "authorization": authorization}
    if arguments.get("stage") is not None:
        request["stage"] = arguments["stage"]
    if arguments.get("task") is not None:
        from aros_research.core.service import nonempty
        request["task"] = nonempty(arguments["task"], "task")
    if arguments.get("delivery_task") is not None:
        from aros_research.core.service import nonempty
        request["delivery_task"] = nonempty(arguments["delivery_task"], "delivery_task")
    if "loop_max_steps" in arguments:
        request["loop_max_steps"] = arguments["loop_max_steps"]
    with service.store.transaction(session_id, command_id=command,
            owners=[("command", f"{command}:resume"), ("command", f"{command}:start"),
                    ("command", f"{command}:retry")]):
        try:
            saved = service.store.replay(command, "session_action", request)
        except ValueError:
            _check_agreed_delivery_start(service, session_id, arguments)
            raise
        if saved:
            return _loop_result(service, tool_call_id, saved)
        _check_agreed_delivery_start(service, session_id, arguments)
        service.lifecycle.ensure_active("session", session_id)
        current = service.store.require("research_sessions", session_id)
        if current["cancelled"]:
            raise ValueError("Cancelled research requires an explicit new Agent Loop through the human control interface")
        if not source_message and decision_id and not decision_matches_goal(
                service, session_id, decision["goal_revision"], current["goal_revision"]):
            raise ValueError("The human decision belongs to an earlier goal revision")
        _current_start_basis(service, current, message=message if source_message else None,
                             decision=decision if not source_message else None)
        active = service.store.one("SELECT id,stage FROM research_loops WHERE session_id=:session AND status='active'", {"session": session_id})
        if action == "continue_research" and active:
            _active_loop_arguments(arguments, active)
        if current["paused"]:
            # An earlier message must not overrule a later explicit pause.
            last_pause = service.store.one("SELECT created_at FROM research_events WHERE session_id=:session AND kind='pause' ORDER BY seq DESC LIMIT 1", {"session": session_id})
            basis_time = message["created_at"] if source_message else decision["resolved_at"]
            if last_pause and basis_time <= last_pause["created_at"]:
                raise ValueError("A newer human pause supersedes this earlier instruction")
            service.resume(session_id, command_id=f"{command}:resume", include_snapshot=False)
        if action == "start_loop" or not active:
            limits = {"max_steps": arguments["loop_max_steps"]} if "loop_max_steps" in arguments else {}
            state = service.start_loop(session_id, mode=arguments.get("mode"), command_id=f"{command}:start",
                                        stage=arguments.get("stage"), task=arguments.get("task"),
                                        delivery_task=arguments.get("delivery_task"), caller_run_id=run_id,
                                        include_snapshot=False, **limits)
            loop_id = state["current_loop"]
        else:
            loop_id = active["id"]
            unfinished = service.store.one("""SELECT id FROM research_steps
                WHERE loop_id=:loop AND status='needs_attention' LIMIT 1""", {"loop": loop_id})
            from .boundary import needs_attention
            if unfinished or needs_attention(service, session_id):
                service.retry_step(session_id, command_id=f"{command}:retry", include_snapshot=False)
        result = {"status": "recorded", "loop_id": loop_id, "authorization": authorization,
                  "stage": service.store.require("research_loops", loop_id)["stage"],
                  "message": "Agent Loop scheduled."}
        service.store.remember(command, "session_action", request, result)
        from aros_research.loop_work import check
        check(service, session_id)
    return _loop_result(service, tool_call_id, result)


def _loop_result(service, tool_call_id, saved):
    loop = service.store.require("research_loops", saved["loop_id"])
    visible = {key: saved[key] for key in ("status", "stage", "message") if key in saved}
    visible["loop"] = loop["ordinal"]
    return {"status": "completed", "result": tool_result(tool_call_id, visible)}
