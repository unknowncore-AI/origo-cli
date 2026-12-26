"""Durable Run dispatch and idempotent research-result consumption.

Only the Rust gateway runs models/tools. This module owns the domain outbox,
references to observed Runs, and Core's separate scientific commit.
"""
from __future__ import annotations

from copy import deepcopy
import json

from aros_research.context.compiler import text_message
from aros_research.context.meta_trace import output_object, result_text, relay_state
from aros_research.run_projection import (
    spec_projection, snapshot_projection, spec_control_projection, snapshot_control_projection,
)
from .service import TERMINAL, decoded
from .store import encode, identity, now


def prepare_run(service, session, *, actor, kind, messages, step=None, parent=None,
                parent_spec=None, initial_job_deliveries=(), terminal_review=False, step_handoff=False,
                run_id=None):
    from .allowance import register
    service.lifecycle.ensure_active("session", session["id"])
    if kind != "branch" and parent is None:
        from aros_research.instruction_access import main_tools
        session = {**session, "tools": main_tools(session["tools"], actor, kind=kind)}
    run_id = run_id or identity("run")
    domain_kind = "research_step" if kind == "core" else "standalone" if kind == "dialogue" else "spirit"
    domain = {"kind": domain_kind, "id": step["id"] if kind == "core" else run_id,
              "session_id": session["id"]}
    if step:
        domain.update(step_id=step["id"], loop_id=step["loop_id"])
    elif session.get("current_loop") and service.store.one(
            "SELECT id FROM research_loops WHERE id=:loop AND status='active'", {"loop": session["current_loop"]}):
        domain["loop_id"] = session["current_loop"]
    spec = {"run_id": run_id, "scope": deepcopy(session["scope"]), "domain": domain,
            "budget_group_id": register(service, session["id"]),
            "model": deepcopy(session["model"]), "workspace_root": session["workspace_root"],
            "working_directory": session.get("working_directory", "."),
            "messages": deepcopy(messages), "tools": deepcopy(session["tools"]),
            "external_tools": [tool["name"] for tool in session["tools"]
                               if tool["name"] in {"active", "session", "ttcs", "knowledge", "read_source", "extensions"}]}
    from aros_research.context import ROLES
    if parent and actor in (*ROLES, "SessionSpirit"):
        from aros_research.context.file_locations import notice
        update = notice(spec["messages"], spec, session)
        if update:
            spec["messages"].append(update)
    if kind != "branch":
        from .execution_target import read
        target = deepcopy(parent_spec.get("execution_target")) if parent_spec is not None else read(service, session["id"])
        if target:
            spec["execution_target"] = target
        from .models import resolve
        mode = None
        if kind == "core":
            saved = service.store.require("research_steps", step["id"])
            mode = json.loads(saved["checkpoint"])["mode"]
        model, fallbacks = resolve(service, session["id"], actor, mode=mode)
        spec["model"] = model
        spec["fallback_models"] = fallbacks
        from .context_policy import configuration
        spec["context_policy"] = configuration(service, session["id"], model=model)["context_policy"]
    elif parent:
        if parent_spec is None:
            source = decoded(service.store.require("research_runs", parent), "spec", "snapshot")
            parent_spec = (source["snapshot"] or {}).get("spec", source["spec"])
        source_spec = parent_spec
        if "execution_target" in source_spec:
            spec["execution_target"] = deepcopy(source_spec["execution_target"])
        spec["fallback_models"] = deepcopy(source_spec.get("fallback_models", []))
        spec["context_policy"] = deepcopy(source_spec.get("context_policy"))
    if kind == "core":
        from .finalization import policy
        spec["finalization"] = policy()
    elif kind in {"spirit", "dialogue", "branch"}:
        from aros_research.spirit.finalization import policy
        stage = service.store.require("research_loops", step["loop_id"])["stage"] if terminal_review else None
        spec["finalization"] = policy(actor, kind, terminal_review=terminal_review, step_handoff=step_handoff, stage=stage)
    # Spirit retains its pending conversation even at exhausted allowance;
    # the shared Harness budget waits before any further model attempt.
    if kind != "spirit" and session["max_total_tokens"] is not None:
        remaining = session["max_total_tokens"] - session["usage"]["known_total_tokens"]
        if remaining <= 0:
            raise ValueError("The cumulative token budget is exhausted")
    service.db.execute("""INSERT INTO research_runs
        (id,session_id,step_id,actor,kind,parent_run_id,spec,trace_spec,trace_snapshot,control_data,created_at)
        VALUES(:id,:session,:step,:actor,:kind,:parent,:spec,:trace,'{}',:control,:created)""",
        {"id": run_id, "session": session["id"], "step": step["id"] if step else None, "actor": actor,
         "kind": kind, "parent": parent, "spec": encode(spec),
         "trace": encode(spec_projection(spec, actor)),
         "control": encode({"spec": spec_control_projection(spec), "snapshot": {}}), "created": now()})
    if kind in {"core", "spirit", "dialogue"}:
        from aros_research.support_results import initial_inputs
        spec["messages"].extend(initial_inputs(service, session["id"], domain.get("loop_id"), run_id))
        service.db.execute("UPDATE research_runs SET spec=:spec,trace_spec=:trace,control_data=:control WHERE id=:id",
            {"spec": encode(spec), "trace": encode(spec_projection(spec, actor)),
             "control": encode({"spec": spec_control_projection(spec), "snapshot": {}}), "id": run_id})
    from aros_research.context.measurement import needs_initial_refresh
    initial_refresh = kind in {"core", "spirit", "dialogue", "branch"} and needs_initial_refresh(spec)
    payload = {"spec": spec} if initial_job_deliveries or initial_refresh else spec
    if initial_job_deliveries:
        payload["initial_job_deliveries"] = list(initial_job_deliveries)
    if initial_refresh:
        payload["initial_context_refresh"] = True
    service.store.enqueue(session["id"], run_id, "create", payload, f"create:{run_id}")
    service.store.event(session["id"], "run_prepared", {"run_id": run_id, "actor": actor, "kind": kind,
                                                     "step_id": step["id"] if step else None})
    return service.store.require("research_runs", run_id)


def admit_step(service, session_id, *, execution_allowed=None):
    current = service.store.one("SELECT id,run_id,status FROM research_steps WHERE session_id=:session AND status NOT IN ('committed','cancelled')", {"session": session_id})
    if current and current["status"] != "continuation_ready":
        return
    if not service.store.one("SELECT id FROM research_loops WHERE session_id=:session AND status='active'", {"session": session_id}):
        return
    if admission_blocked(service, session_id):
        return
    from .execution_control import blocked
    if execution_allowed is None:
        execution_allowed = not blocked(service, session_id)
    if not execution_allowed:
        return
    if current and consume(service, current["run_id"], retry_step_id=current["id"]):
        return
    prepared_run_id = identity("run") if not current else None
    shared = service.read_shared_context(session_id, for_admission=True, run_id=prepared_run_id) if not current else None
    from aros_research.job_results import pending
    from aros_research.loop_work import step_work
    work = step_work(service, session_id) if shared is not None else None
    initial_jobs = pending(service, session_id, work=work)
    prepared = None
    if shared is not None:
        with service.db.transaction():
            source = service.context_state(session_id)
            context_source = service.admission_context_source(source)
            if context_source != shared["admission_source"]:
                return
            source_loop = next((row for row in source["loops"] if row["status"] == "active"), None)
            if source_loop:
                if work["loop_id"] != source_loop["id"]:
                    return
                source["in_flight"] = work["in_flight"]
                messages, checkpoint = service.compile_context(source, actor=source_loop["next_role"],
                    phase=source_loop["next_phase"], step_index=len(source["steps"]) + 1, shared_snapshot=shared)
                review = shared["completion_review"]
                if review:
                    if not review.get("routing"):
                        messages.append(text_message("spirit-completion:" + review["run_id"], "user",
                            "SessionSpirit's review:\n" + encode(review.get("completion_reason"))))
                    from aros_research.context.compiler import digest
                    checkpoint.update(messages=deepcopy(messages), content_sha256=digest(messages), completion_review=review)
                prepared = context_source, messages, checkpoint
    with service.store.transaction(session_id):
        current = service.store.one("SELECT status FROM research_steps WHERE session_id=:session AND status NOT IN ('committed','cancelled')", {"session": session_id})
        if current and current["status"] != "continuation_ready":
            return
        if not service.store.one("SELECT id FROM research_loops WHERE session_id=:session AND status='active'", {"session": session_id}):
            return
        if admission_blocked(service, session_id):
            return
        service.lifecycle.ensure_active("session", session_id)
        session = service.context_state(session_id)
        if prepared is not None and service.admission_context_source(session) != prepared[0]:
            return
        if session["paused"] or session["cancelled"] or service._pending_decisions(session_id):
            return
        loop = next((row for row in session["loops"] if row["status"] == "active"), None)
        if not loop:
            return
        active = next((row for row in session["steps"] if row["status"] not in {"committed", "cancelled"}), None)
        if active and active["status"] != "continuation_ready":
            return
        usage = session["usage"]["known_total_tokens"]
        token_exhausted = session["max_total_tokens"] is not None and usage >= session["max_total_tokens"]
        loop_used = sum(step["loop_id"] == loop["id"] for step in session["steps"])
        steps_exhausted = session["max_steps"] is not None and len(session["steps"]) >= session["max_steps"]
        loop_exhausted = loop["max_steps"] is not None and loop_used >= loop["max_steps"]
        if token_exhausted or (not active and (steps_exhausted or loop_exhausted)):
            service.db.execute("UPDATE research_loops SET status='budget_exhausted' WHERE id=:id", {"id": loop["id"]})
            service.store.event(session_id, "budget_exhausted", {"loop_id": loop["id"]})
            return
        if active:
            prior = decoded(service.store.require("research_runs", active["run_id"]), "spec", "snapshot")
            if prior["status"] not in TERMINAL:
                raise ValueError("Cannot create a successor while the original Run is still active")
            source_spec = (prior["snapshot"] or {}).get("spec", prior["spec"])
            session = {**session, "tools": deepcopy(source_spec["tools"])}
            saved_step = service.store.require("research_steps", active["id"])
            checkpoint = json.loads(saved_step["checkpoint"])
            from .continuation_context import has_new_inputs, messages as continuation_messages
            messages = continuation_messages(service, session, active, prior, checkpoint)
            new_inputs = has_new_inputs(session, prior, checkpoint, messages)
            messages.append(text_message(identity("continuation"), "user",
                "Continue the SAME research Step from its saved work and the new inputs above. "
                "Do not repeat completed tools. The earlier Run did not commit this Step."))
            checkpoint.setdefault("continuation_result_assets", []).extend(
                deepcopy(((prior["snapshot"] or {}).get("result") or {}).get("assets", [])))
            from .closure import guidance
            closure_input = guidance(checkpoint, prior, saved_step, new_inputs=new_inputs)
            if closure_input:
                messages.append(closure_input)
            goal_input = None
            goal_input_id = None
            if checkpoint["goal_revision"] != session["goal_revision"]:
                from .continuation_context import received_conversation_id
                goal_input = decoded(service.store.one("""SELECT id,content FROM research_messages
                    WHERE session_id=:session AND kind='goal_revision' ORDER BY seq DESC LIMIT 1""", {"session": session_id}), "content")
                if goal_input:
                    goal_input_id = received_conversation_id(service, saved_step, messages, goal_input["id"])
                    if goal_input_id is None:
                        goal_input_id = goal_input["id"]
                        messages.append({"message_id": goal_input_id, "role": "user", "content": [
                            {"type": "text", "text": f"Current working goal revision {session['goal_revision']}. "
                                "Reassess the saved work against this correction before completing the Step."},
                            *deepcopy(goal_input["content"])]})
            run = prepare_run(service, session, actor=active["role"], kind="core", messages=messages,
                              step=active, parent=prior["id"], parent_spec=(prior["snapshot"] or {}).get("spec", prior["spec"]),
                              initial_job_deliveries=initial_jobs)
            repair = checkpoint.get("meta_trace_repair")
            if repair and repair.get("active"):
                repair.update(continuation_run_id=run["id"],
                              message_ids=[message["message_id"] for message in messages])
            if goal_input:
                # This records a successor's input, not acceptance by the original Step/Run.
                checkpoint.setdefault("continuation_goal_inputs", []).append({
                    "run_id": run["id"], "parent_run_id": prior["id"],
                    "goal_revision": session["goal_revision"], "message_id": goal_input_id,
                    "source_message_id": goal_input["id"]})
            service.db.execute("UPDATE research_steps SET run_id=:run,status='prepared',checkpoint=:checkpoint,error=NULL WHERE id=:id",
                               {"run": run["id"], "checkpoint": encode(checkpoint), "id": active["id"]})
            return run["id"]
        index = len(session["steps"]) + 1
        if prepared is None:
            return
        _, messages, checkpoint = prepared
        step_id = identity("step")
        service.db.execute("""INSERT INTO research_steps
            (id,session_id,loop_id,ordinal,role,phase,status,checkpoint,created_at)
            VALUES(:id,:session,:loop,:ordinal,:role,:phase,'prepared',:checkpoint,:created)""",
            {"id": step_id, "session": session_id, "loop": loop["id"], "ordinal": index,
             "role": loop["next_role"], "phase": loop["next_phase"], "checkpoint": encode(checkpoint), "created": now()})
        step = service.store.require("research_steps", step_id)
        run = prepare_run(service, session, actor=step["role"], kind="core", messages=messages, step=step,
                          initial_job_deliveries=initial_jobs, run_id=prepared_run_id)
        service.db.execute("UPDATE research_steps SET run_id=:run WHERE id=:id", {"run": run["id"], "id": step_id})
        service.store.event(session_id, "step_prepared", {"step_id": step_id, "ordinal": index, "run_id": run["id"]})
        return run["id"]


def admission_blocked(service, session_id):
    from aros_research.spirit.boundary import waiting as spirit_waiting
    from aros_research.storage.sql import json_text
    plan_kind = json_text(service.db.dialect, "q.plan", "kind")
    session = service.store.require("research_sessions", session_id)
    return (session["paused"] or session["cancelled"] or service._pending_decisions(session_id)
            or spirit_waiting(service, session_id)
            or service.store.one("""SELECT b.id FROM research_branches b JOIN research_runs r ON r.id=b.source_run_id
                WHERE b.session_id=:session AND b.owns_pause=1 AND b.status!='merged' AND r.kind='core' LIMIT 1""",
                {"session": session_id})
            or service.store.one(f"""SELECT q.message_id FROM research_replies q
                WHERE q.session_id=:session AND q.state='pending' AND COALESCE({plan_kind},'')!='branch' LIMIT 1""",
                {"session": session_id}))


def normalized_usage(snapshot):
    usage = (snapshot.get("result") or {}).get("usage")
    if usage is None:
        return None
    result = {key: value for key, value in usage.items() if key in {"input_tokens", "output_tokens", "total_tokens"}
              and type(value) is int and value >= 0}
    if "total_tokens" not in result and "input_tokens" in result and "output_tokens" in result:
        result["total_tokens"] = result["input_tokens"] + result["output_tokens"]
    return result or None


def observe(service, snapshot):
    run_id = snapshot["spec"]["run_id"]
    query = "SELECT session_id,revision,control_data,snapshot IS NOT NULL AS observed FROM research_runs WHERE id=:id"
    run = service.store.one(query, {"id": run_id})
    if run is None:
        raise KeyError(run_id)
    session_id = run["session_id"]
    if snapshot["spec"]["domain"].get("session_id") != session_id:
        raise ValueError("Harness snapshot belongs to another Session")
    revision = snapshot["revision"]
    if revision < run["revision"] or revision == run["revision"] and run["observed"]:
        return
    payload = encode(snapshot)
    trace = encode(snapshot_projection(snapshot))
    # Preparing native history can be expensive; reserve the writer only to publish it.
    with service.store.transaction(session_id):
        run = service.store.one(query, {"id": run_id})
        if run is None:
            raise KeyError(run_id)
        if revision < run["revision"] or revision == run["revision"] and run["observed"]:
            return
        control = json.loads(run["control_data"])
        control["snapshot"] = snapshot_control_projection(snapshot)
        service.db.execute("""UPDATE research_runs SET snapshot=:snapshot,trace_snapshot=:trace,control_data=:control,
            revision=:revision,status=:status WHERE id=:id""",
            {"snapshot": payload, "trace": trace, "control": encode(control),
             "revision": revision, "status": snapshot["status"], "id": run_id})
        if run["revision"] != revision:
            service.store.event(session_id, "run_observed", {"run_id": run_id, "status": snapshot["status"],
                                                             "revision": revision})


def refresh(service, run_id):
    """Fetch native context only when the Harness has a new durable revision."""
    saved = service.store.one("SELECT revision,snapshot IS NOT NULL AS observed FROM research_runs WHERE id=:id",
                              {"id": run_id})
    current = service.gateway.state(run_id)
    if current["run_id"] != run_id:
        raise ValueError("Harness state belongs to another Run")
    if not saved["observed"] or current["revision"] > saved["revision"]:
        observe(service, service.gateway.get(run_id))


def collect_usage(service, run_id):
    """Project actual Harness usage events, including running auxiliary work."""
    from .allowance import refresh_usage
    refresh_usage(service, run_id)
    cursor = service.store.one("SELECT event_seq,tool_event_seq FROM research_run_cursors WHERE run_id=:id", {"id": run_id})
    after = min(cursor["event_seq"], cursor["tool_event_seq"] or 0) if cursor else 0
    events = service.gateway.events(run_id, after)
    if not events and cursor and cursor["tool_event_seq"] is not None:
        return True
    session_id = service.store.one("SELECT session_id FROM research_runs WHERE id=:id", {"id": run_id})["session_id"]
    if not events:
        # A retained/imported Run can lack native events. Remember the read
        # without inventing a zero count or repeatedly scanning empty history.
        with service.store.transaction(session_id):
            service.db.execute("""INSERT INTO research_run_cursors(run_id,event_seq,tool_event_seq)
                VALUES(:run,:after,:after) ON CONFLICT(run_id) DO UPDATE
                SET tool_event_seq=COALESCE(research_run_cursors.tool_event_seq,excluded.tool_event_seq)""",
                {"run": run_id, "after": after})
        return True
    with service.store.transaction(session_id):
        for event in events:
            if event["run_id"] != run_id:
                raise ValueError("Run event belongs to a different Run")
            if event["kind"] == "usage_recorded":
                usage = normalized_usage({"result": {"usage": event["data"].get("usage")}})
                service.db.execute("""INSERT INTO research_usage_events(run_id,seq,usage)
                    VALUES(:run,:seq,:usage) ON CONFLICT(run_id,seq) DO NOTHING""",
                    {"run": run_id, "seq": event["seq"], "usage": encode(usage) if usage is not None else None})
        last = max(event["seq"] for event in events)
        service.db.execute("""INSERT INTO research_run_cursors(run_id,event_seq) VALUES(:run,:seq)
            ON CONFLICT(run_id) DO UPDATE SET event_seq=CASE
              WHEN research_run_cursors.event_seq>excluded.event_seq THEN research_run_cursors.event_seq
              ELSE excluded.event_seq END""", {"run": run_id, "seq": last})
        from aros_research.run_statistics import observe as observe_statistics
        observe_statistics(service, run_id, events)
        from aros_research.trace_files import enqueue_native
        enqueue_native(service, run_id=run_id, through_event=last)
    # Read the latest observed boundary after publishing this event batch. A
    # concurrent observation can advance it, but must not make partial usage final.
    from aros_research.storage.sql import json_int
    through = json_int(service.db.dialect, "control_data", "snapshot", "last_event_seq")
    run = service.store.one(f"SELECT COALESCE({through},:last) AS through_event FROM research_runs WHERE id=:id",
                            {"id": run_id, "last": last})
    if run is None:
        raise KeyError(run_id)
    return last >= run["through_event"]


def dispatch_domain_controls(service, session_id):
    from .execution_control import dispatch_controls
    return dispatch_controls(service, session_id)


def dispatch(service, session_id, *, command_ids=None):
    if command_ids is not None and not command_ids:
        return set()
    dispatch_domain_controls(service, session_id)
    parameters = {"session": session_id}
    selected = ""
    if command_ids is not None:
        parameters.update({f"command{index}": command_id for index, command_id in enumerate(command_ids)})
        selected = " AND command_id IN (" + ",".join(f":command{index}" for index in range(len(command_ids))) + ")"
    commands = service.store.all(f"""SELECT * FROM research_outbox WHERE session_id=:session
        AND operation NOT IN ('domain_control','domain_interruption','trace_export') AND state='pending'
        {selected} ORDER BY seq""", parameters)
    deferred_budgets, blocked = set(), set()
    for command in commands:
        # Re-read before dispatch: another worker may already have delivered it.
        command = service.store.one("SELECT * FROM research_outbox WHERE command_id=:id", {"id": command["command_id"]})
        if command["state"] != "pending":
            continue
        payload = json.loads(command["payload"])
        owner = ("run", command["run_id"]) if command["run_id"] else (command["operation"], payload.get("target"))
        if owner in blocked:
            continue
        # Only a branch holding its Main's pause depends on that control.
        # The branch keeps this identity even when its response Run is replaced.
        if command["operation"] == "create" and service.store.one("""SELECT b.id
                FROM research_branches b JOIN research_outbox o ON o.command_id='branch-pause:' || b.id
                WHERE b.run_id=:run AND o.state='pending'""", {"run": command["run_id"]}):
            blocked.add(owner)
            continue
        try:
            _dispatch_command(service, command, payload, deferred_budgets)
        except Exception as exc:
            # A busy database defers this owner until the next worker poll.
            # Keep the command pending with the same ID, even if the gateway
            # already replied. Other owners can still make progress.
            from aros_research.continuation_errors import category
            if category(exc) == "contention":
                blocked.add(owner)
                continue
            with service.store.transaction(session_id):
                service.db.execute("UPDATE research_outbox SET error=:error WHERE command_id=:id AND state='pending'",
                                   {"error": f"{type(exc).__name__}: {exc}", "id": command["command_id"]})
            # Retain this request and its order; do not fail independent reply work.
            blocked.add(owner)
        _delivery_changed(service, command)
    return {owner[1] for owner in blocked if owner[0] == "run"}


def _delivery_changed(service, command):
    from aros_research.storage.sql import json_text

    query = "SELECT error FROM research_outbox WHERE command_id=:id"
    params = {"id": command["command_id"]}
    if service.store.one(query, params)["error"] == command["error"]:
        return
    with service.store.transaction(command["session_id"]):
        current = service.store.one(query, params)
        if current["error"] == command["error"]:
            return
        # Concurrent replay may observe the same change. Events only invalidate
        # projections; the outbox remains the delivery state owner.
        command_key = json_text(service.db.dialect, "data", "command_id")
        previous = service.store.one(f"""SELECT data FROM research_events
            WHERE session_id=:session AND kind='outbox_delivery_changed' AND {command_key}=:command
            ORDER BY seq DESC LIMIT 1""", {"session": command["session_id"], "command": command["command_id"]})
        if previous and json.loads(previous["data"])["error"] == current["error"]:
            return
        service.store.event(command["session_id"], "outbox_delivery_changed",
            {"command_id": command["command_id"], "run_id": command["run_id"],
             "operation": command["operation"], "error": current["error"]})


def _dispatch_command(service, command, payload, deferred_budgets):
    session_id, operation = command["session_id"], command["operation"]
    if operation == "instruction_sync":
        from aros_research.instruction_files import advance as sync_instructions
        sync_instructions(service, command)
        return
    observer = service.store.one("SELECT * FROM research_observer_runs WHERE run_id=:run",
                                 {"run": command["run_id"]}) if operation == "model" else None
    run = {**observer, "id": observer["run_id"]} if observer else service.store.require("research_runs", command["run_id"])
    def observe_result(snapshot):
        if observer:
            from aros_research.observers.runs import observe as observe_observer
            observe_observer(service, observer, snapshot)
        else:
            observe(service, snapshot)
    session = service.store.require("research_sessions", session_id)
    if operation == "reconcile_create":
        reconcile_cancelled_create(service, command)
        return
    if operation == "budget" and run["id"] in deferred_budgets:
        return
    from .execution_control import blocked
    if operation == "create" and blocked(service, session_id):
        # A response can be lost after create took effect. Reconcile that
        # identity before allowing the queued human pause/cancel to proceed.
        if command["error"]:
            snapshot = service.gateway.get(run["id"])
            observe(service, snapshot)
            with service.store.transaction(session_id):
                service.db.execute("UPDATE research_outbox SET state='done',error=NULL WHERE command_id=:id", {"id": command["command_id"]})
        return
    if operation != "create" and run["status"] == "pending_create":
        return
    budget_intent = operation == "budget" and "changes" in payload
    if operation in {"input", "control", "tool_result", "budget", "model", "context_policy"} and run["status"] in TERMINAL and not budget_intent:
        with service.store.transaction(session_id):
            service.db.execute("UPDATE research_outbox SET state='retained',error=:error WHERE command_id=:id",
                {"error": "Run is terminal; input/result retained in domain history", "id": command["command_id"]})
        return
    try:
        if operation == "create":
            if "spec" in payload:
                snapshot = service.gateway.create(payload["spec"], command["command_id"],
                    **{key: payload[key] for key in ("initial_job_deliveries", "initial_context_refresh") if key in payload})
            else:
                snapshot = service.gateway.create(payload, command["command_id"])
        elif operation == "input":
            from aros_research.context.file_locations import prepare_input
            payload = prepare_input(service, command, payload)
            snapshot = service.gateway.input(run["id"], payload, command["command_id"])
        elif operation == "tool_result":
            snapshot = service.gateway.tool_result(run["id"], payload, command["command_id"])
        elif operation == "budget":
            if "changes" in payload:
                snapshot = dispatch_budget_intent(service, command)
                if snapshot is None:
                    deferred_budgets.add(run["id"])
                    return
            else:
                # Old complete requests retain their original replay identity.
                snapshot = service.gateway.update_budget(run["id"], payload["budget"], command["command_id"],
                                                        expected_revision=payload.get("expected_revision"))
        elif operation == "context_policy":
            snapshot = service.gateway.update_context_policy(run["id"], payload["context_policy"], command["command_id"])
        elif operation == "model":
            snapshot = service.gateway.update_model(run["id"], payload["model"], command["command_id"],
                fallback_models=payload.get("fallback_models", []), expected_revision=payload.get("expected_revision"))
        else:
            if payload.get("branch_id") and payload["operation"] == "resume":
                from aros_research.spirit.branch_pause import dispatch_resume
                snapshot = dispatch_resume(service, command, payload)
                if snapshot is None:
                    return
            else:
                snapshot = service.gateway.control(run["id"], payload["operation"], command["command_id"])
        observe_result(snapshot)
    except Exception:
        if operation in {"input", "control", "tool_result", "budget", "model", "context_policy"}:
            try:
                actual = service.gateway.get(run["id"])
                observe_result(actual)
            except Exception:
                actual = None
            if actual and actual["status"] in TERMINAL and not budget_intent:
                with service.store.transaction(session_id):
                    service.db.execute("UPDATE research_outbox SET state='retained',error=:error WHERE command_id=:id",
                        {"error": "Observed terminal Run after delivery; original payload retained", "id": command["command_id"]})
                return
        raise
    with service.store.transaction(session_id):
        service.db.execute("UPDATE research_outbox SET state='done',error=NULL WHERE command_id=:id", {"id": command["command_id"]})
        if operation == "control" and payload.get("branch_id") and payload["operation"] == "resume":
            from aros_research.spirit.branch_pause import released
            released(service, run["id"], payload["control_epoch"])
        if operation == "budget" and payload.get("migration_group_id"):
            service.db.execute("UPDATE research_budget_members SET migrated=1 WHERE run_id=:run AND group_id=:group",
                               {"run": run["id"], "group": payload["migration_group_id"]})


def reconcile_cancelled_create(service, command):
    from aros_research.client import HarnessError
    absent = False
    try:
        snapshot = service.gateway.get(command["run_id"])
    except (KeyError, HarnessError) as error:
        if isinstance(error, HarnessError) and error.status != 404:
            raise
        absent = True
    else:
        # The original create may have succeeded before its acknowledgement
        # was lost. Its result and usage still belong to the cancelled Step.
        observe(service, snapshot)
    with service.store.transaction(command["session_id"]):
        if absent:
            changed = service.db.execute("""UPDATE research_runs SET status='cancelled',consumed=1
                WHERE id=:id AND status='pending_create' AND snapshot IS NULL""",
                {"id": command["run_id"]}).rowcount
            if changed:
                service.store.event(command["session_id"], "run_creation_cancelled",
                                    {"run_id": command["run_id"], "command_id": command["command_id"]})
        service.db.execute("""UPDATE research_outbox SET state='retained',
            error='Session cancelled; original creation was not replayed'
            WHERE command_id=:id AND operation='reconcile_create' AND state='pending'""", {"id": command["command_id"]})


def dispatch_budget_intent(service, command):
    """Freeze one CAS request per observed revision; timeouts never rebase it."""
    from aros_research.client import HarnessError
    saved = decoded(service.store.one("SELECT state,payload FROM research_outbox WHERE command_id=:id",
                                     {"id": command["command_id"]}), "payload")
    if saved["state"] != "pending":
        return None
    payload = saved["payload"]
    wire = payload.get("wire")
    if wire is None:
        actual = service.gateway.get(command["run_id"])
        observe(service, actual)
        if actual["status"] in TERMINAL:
            with service.store.transaction(command["session_id"]):
                service.db.execute("UPDATE research_outbox SET state='retained',error=:error WHERE command_id=:id AND state='pending' AND payload=:payload",
                    {"error": "Run is terminal; budget intent retained", "id": command["command_id"], "payload": encode(payload)})
            return None
        if actual["status"] not in {"ready", "waiting", "paused"}:
            return None
        with service.store.transaction(command["session_id"]):
            saved = decoded(service.store.one("SELECT state,payload FROM research_outbox WHERE command_id=:id",
                                             {"id": command["command_id"]}), "payload")
            if saved["state"] != "pending":
                return None
            payload = saved["payload"]
            wire = payload.get("wire")
            if wire is None:
                wire = {"dispatch_id": f"{command['command_id']}:revision:{actual['revision']}",
                        "expected_revision": actual["revision"],
                        "budget": {**actual["spec"].get("budget", {}), **payload["changes"]}}
                payload["wire"] = wire
                service.db.execute("UPDATE research_outbox SET payload=:payload,error=NULL WHERE command_id=:id",
                                   {"payload": encode(payload), "id": command["command_id"]})
    try:
        return service.gateway.update_budget(command["run_id"], wire["budget"], wire["dispatch_id"],
                                             expected_revision=wire["expected_revision"])
    except HarnessError as exc:
        if exc.status != 409:
            raise
        actual = service.gateway.get(command["run_id"])
        observe(service, actual)
        if actual["revision"] == wire["expected_revision"] and actual["status"] in {"ready", "waiting", "paused"}:
            raise
        # Only a definite rejection permits replacing the frozen wire request.
        # A concurrent dispatcher may already have rebased or completed it.
        with service.store.transaction(command["session_id"]):
            next_payload = {key: value for key, value in payload.items() if key != "wire"}
            service.db.execute("UPDATE research_outbox SET payload=:next,state=:state,error=:error WHERE command_id=:id AND state='pending' AND payload=:previous",
                {"next": encode(next_payload), "state": "retained" if actual["status"] in TERMINAL else "pending",
                 "error": str(exc), "id": command["command_id"], "previous": encode(payload)})
        return None


def branch_resume_allowed(service, command, payload):
    from aros_research.spirit.dialogue import control_epoch
    session = service.store.require("research_sessions", command["session_id"])
    blocked = (session["paused"] or session["cancelled"]
               or control_epoch(service, session["id"]) != payload["control_epoch"]
               or service.store.one("SELECT id FROM research_branches WHERE source_run_id=:run AND owns_pause=1 AND status!='merged' LIMIT 1", {"run": command["run_id"]}))
    if blocked:
        with service.store.transaction(command["session_id"]):
            service.db.execute("UPDATE research_outbox SET state='superseded' WHERE command_id=:id", {"id": command["command_id"]})
    return not blocked


def consume(service, run_id, *, retry_step_id=None):
    row = service.store.one("SELECT kind,session_id,consumed,status FROM research_runs WHERE id=:id", {"id": run_id})
    if row is None:
        raise KeyError(run_id)
    if retry_step_id is None and row["kind"] == "spirit" and not row["consumed"] and row["status"] in TERMINAL:
        from aros_research.loop_work import coordinate
        with coordinate(service, row["session_id"]):
            return _consume(service, run_id)
    return _consume(service, run_id, retry_step_id=retry_step_id)


def _consume(service, run_id, *, retry_step_id=None):
    state = service.store.one("SELECT consumed,status FROM research_runs WHERE id=:id", {"id": run_id})
    if state is None:
        raise KeyError(run_id)
    if (state["consumed"] and retry_step_id is None) or state["status"] not in TERMINAL:
        return
    run = decoded(service.store.require("research_runs", run_id), "snapshot")
    if retry_step_id is not None:
        if (run["kind"] != "core" or run["status"] != "completed" or not run["consumed"]
                or run["step_id"] != retry_step_id):
            return False
        step = service.store.require("research_steps", retry_step_id)
        if step["run_id"] != run_id or step["status"] != "continuation_ready":
            return False
        from aros_research.context.meta_trace import parse_meta_trace
        try:
            parse_meta_trace(result_text(run["snapshot"]), step_id=step["ordinal"], actor=step["role"])
        except ValueError:
            return False
        from .execution_control import blocked, command_cursor
        retry_control_cursor = command_cursor(service, run["session_id"])
        if blocked(service, run["session_id"]):
            return False
    if run["kind"] == "dialogue":
        from aros_research.spirit.dialogue import consume_dialogue
        consume_dialogue(service, run_id)
        return
    if run["kind"] == "auxiliary":
        with service.store.transaction(run["session_id"]):
            from aros_research.trace_files import enqueue_run
            enqueue_run(service, run)
            service.db.execute("UPDATE research_runs SET consumed=1 WHERE id=:id", {"id": run_id})
        return
    snapshot = run["snapshot"]
    output = result_text(snapshot)
    response_error = None
    try:
        obj = output_object(output)
    except ValueError as error:
        obj = {}
        if run["kind"] in {"spirit", "branch"}:
            from aros_research.spirit.boundary import _review
            from aros_research.spirit.response_recovery import response_marker
            if response_marker(output) or (run["kind"] == "spirit" and _review(service, run["id"])):
                response_error = error
    if run["status"] == "completed" and obj.get("Method") == "Research-Decision":
        command_id = f"result-decision:{run_id}"
        with service.store.transaction(run["session_id"], command_id=command_id):
            if service.store.require("research_runs", run_id)["consumed"]:
                return
            session = service.store.require("research_sessions", run["session_id"])
            step = service.store.require("research_steps", run["step_id"]) if run["step_id"] else None
            retired = session["cancelled"] or (step and (
                step["status"] == "cancelled" or (run["kind"] == "core" and (
                    step["run_id"] != run_id or step["status"] == "committed"))))
            if not retired:
                decision = service.request_decision(run["session_id"], obj.get("question", ""), obj.get("options", []),
                    actor=run["actor"], questions=obj.get("questions"), step_id=run["step_id"],
                    run_id=run_id, command_id=command_id)
                if run["kind"] == "spirit":
                    from aros_research.spirit.boundary import defer_decision
                    defer_decision(service, run, decision)
                if run["kind"] == "core":
                    service.db.execute("UPDATE research_steps SET status='waiting_for_human' WHERE id=:id AND run_id=:run", {"id": run["step_id"], "run": run_id})
            if run["kind"] == "branch":
                service.db.execute("UPDATE research_branches SET status=:status WHERE run_id=:run", {"status": run["status"], "run": run_id})
            from aros_research.trace_files import enqueue_run
            enqueue_run(service, run)
            service.db.execute("UPDATE research_runs SET consumed=1 WHERE id=:id", {"id": run_id})
        return
    from aros_research.history import capture_run
    try:
        capture_run(service, run)
    except Exception as exc:
        error = f"Checkpoint save failed: {exc}"
        with service.store.transaction(run["session_id"]):
            changed = service.db.execute("""UPDATE research_steps SET error=:error
                WHERE id=:step AND run_id=:run AND status NOT IN ('committed','cancelled')
                AND (error IS NULL OR error!=:error)""",
                {"error": error, "step": run["step_id"], "run": run_id}).rowcount
            if changed:
                service.store.event(run["session_id"], "step_checkpoint_deferred",
                                    {"step_id": run["step_id"], "run_id": run_id, "error": error})
        raise
    if run["kind"] == "spirit":
        from aros_research.spirit.boundary import _review, completion_decision
        review = _review(service, run["id"])
        if review and completion_decision(review, obj) in {"complete", "stop"}:
            from aros_research.loop_work import refresh as refresh_work
            refresh_work(service, run["session_id"])
    with service.store.transaction(run["session_id"]):
        if run["kind"] == "spirit":
            from aros_research.loop_work import check
            check(service, run["session_id"])
        run = decoded(service.store.require("research_runs", run_id), "snapshot")
        if run["consumed"] and retry_step_id is None:
            return
        if retry_step_id is not None:
            step = service.store.require("research_steps", retry_step_id)
            if (step["run_id"] != run_id or step["status"] != "continuation_ready"
                    or admission_blocked(service, run["session_id"])
                    or command_cursor(service, run["session_id"]) != retry_control_cursor
                    or not service.store.one("SELECT id FROM research_loops WHERE id=:loop AND status='active'",
                                             {"loop": step["loop_id"]})):
                return False
            session = service.context_state(run["session_id"])
            checkpoint = json.loads(step["checkpoint"])
            from .continuation_context import has_new_inputs, messages as continuation_messages
            prior = decoded(run, "spec")
            messages = continuation_messages(service, session, step, prior, checkpoint)
            if has_new_inputs(session, prior, checkpoint, messages):
                return False
        if run["kind"] == "branch":
            if run["status"] == "completed" and response_error is not None:
                from aros_research.spirit.response_recovery import recover
                if not recover(service, run, response_error):
                    return
            service.db.execute("UPDATE research_branches SET status=:status WHERE run_id=:run", {"status": run["status"], "run": run_id})
        elif run["kind"] == "spirit":
            from aros_research.spirit.boundary import consume_review, handoff_response
            routing = review and review.get("routing")
            if routing:
                obj = handoff_response(obj)
            if not consume_review(service, run, obj, response_error=response_error):
                return
            if run["status"] == "completed" and response_error is not None:
                # Terminal review already owns its one bounded correction chain.
                if not review:
                    from aros_research.spirit.response_recovery import recover
                    if not recover(service, run, response_error):
                        return
            elif run["status"] == "completed" and not routing:
                from aros_research.spirit.publication import publish_result
                publish_result(service, run, obj, fallback=output)
        else:
            step = service.store.require("research_steps", run["step_id"])
            if step["run_id"] != run_id or step["status"] in {"committed", "cancelled"}:
                service.db.execute("UPDATE research_runs SET consumed=1 WHERE id=:id", {"id": run_id})
                return
            if service._pending_decisions(run["session_id"]):
                service.db.execute("UPDATE research_steps SET status='waiting_for_human' WHERE id=:id", {"id": step["id"]})
                return
            record = None
            goal_unobserved = False
            try:
                if run["status"] != "completed":
                    raise ValueError(f"Run {run['status']}: {snapshot.get('error', {})}")
                from .closure import read_record
                record = read_record(service, step, run, output)
                session = service.store.require("research_sessions", run["session_id"])
                checkpoint = json.loads(service.store.require("research_steps", step["id"])["checkpoint"])
                goal_application = None
                if checkpoint["goal_revision"] != session["goal_revision"]:
                    latest_goal_input = service.store.one("SELECT id FROM research_messages WHERE session_id=:session AND kind='goal_revision' ORDER BY seq DESC LIMIT 1", {"session": run["session_id"]})
                    from .continuation_context import received_conversation_id
                    applied = received_conversation_id(service, step, snapshot.get("messages", []),
                                                       latest_goal_input["id"]) if latest_goal_input else None
                    if applied is None:
                        goal_unobserved = True
                        raise ValueError("Current goal revision was not observed by this Run; continue this Step with the recorded update")
                    goal_application = {"run_id": run_id, "goal_revision": session["goal_revision"],
                                        "message_id": applied, "source_message_id": latest_goal_input["id"]}
            except ValueError as exc:
                if retry_step_id is not None:
                    return False
                from .closure import schedule
                if goal_unobserved:
                    service.db.execute("UPDATE research_steps SET status='continuation_ready',error=:error WHERE id=:id",
                                       {"error": str(exc), "id": step["id"]})
                    service.store.event(run["session_id"], "goal_continuation_requested",
                        {"step_id": step["id"], "run_id": run_id, "goal_revision": session["goal_revision"]})
                elif run["status"] != "completed" or record is not None or not schedule(service, step, run, exc):
                    service.db.execute("UPDATE research_steps SET status='needs_attention',error=:error WHERE id=:id", {"error": str(exc), "id": step["id"]})
                    service.store.event(run["session_id"], "step_needs_attention", {"step_id": step["id"], "error": str(exc)})
            else:
                from .closure import recovered_assets
                artifacts = (record.get("artifacts", []) + (snapshot.get("result") or {}).get("assets", [])
                             + checkpoint.get("continuation_result_assets", []) + recovered_assets(checkpoint))
                unique = {encode(item): item for item in artifacts}
                native = service.store.one("SELECT id FROM research_native_snapshots WHERE run_id=:run AND revision=:revision", {"run": run_id, "revision": snapshot["revision"]})
                snapshot_id = native["id"] if native else identity("native")
                if not native:
                    service.db.execute("""INSERT INTO research_native_snapshots(id,session_id,run_id,revision,snapshot,created_at)
                        VALUES(:id,:session,:run,:revision,:snapshot,:created)""",
                        {"id": snapshot_id, "session": run["session_id"], "run": run_id, "revision": snapshot["revision"],
                         "snapshot": encode(snapshot), "created": now()})
                normalization = record.pop("_meta_trace_syntax_normalization", None)
                if normalization:
                    checkpoint["meta_trace_syntax_normalization"] = {
                        **normalization, "run_id": run_id, "revision": snapshot["revision"]}
                compatibility = record.pop("_meta_trace_field_normalization", None)
                if compatibility:
                    checkpoint["meta_trace_field_normalization"] = {
                        **compatibility, "run_id": run_id, "revision": snapshot["revision"]}
                checkpoint["initial_goal_revision"] = checkpoint["goal_revision"]
                checkpoint["goal_revision"] = session["goal_revision"]
                if goal_application:
                    checkpoint["goal_revision_application"] = goal_application
                checkpoint.update(completed_run_snapshot={"id": snapshot_id, "run_id": run_id, "revision": snapshot["revision"]},
                                  result_artifacts=list(unique.values()))
                if "context_policy" in snapshot["spec"]:
                    checkpoint["context_policy"] = deepcopy(snapshot["spec"]["context_policy"])
                frozen = service.store.one("SELECT reference FROM research_workspace_snapshots WHERE step_id=:step AND run_id=:run", {"step": step["id"], "run": run_id})
                checkpoint["workspace_snapshot"] = json.loads(frozen["reference"]) if frozen else None
                from aros_research.history import snapshot_working_directory
                checkpoint["workspace_working_directory"] = snapshot_working_directory(
                    checkpoint, checkpoint["workspace_snapshot"], run["session_id"])
                environments = service.store.one("SELECT content FROM research_environment_snapshots WHERE step_id=:step AND run_id=:run",
                                                 {"step": step["id"], "run": run_id})
                if environments:
                    checkpoint["execution_environments"] = json.loads(environments["content"])
                checkpoint["session_config"] = {key: json.loads(session[key]) if key in {"scope", "model", "tools"} else session[key]
                    for key in ("original_goal", "scope", "model", "tools", "mode", "instructions", "workspace_root", "working_directory", "session_directory")}
                checkpoint["session_config"]["mode"] = checkpoint["mode"]
                from .models import configuration
                checkpoint["role_models"] = configuration(service, run["session_id"])
                from aros_research.outputs import authored
                from aros_research.run_projection import step_projection
                checkpoint["outputs"] = authored(run, record, checkpoint=checkpoint)
                service.db.execute("""UPDATE research_steps SET status='committed',meta_trace=:trace,artifacts=:artifacts,
                    committed_at=:committed,checkpoint=:checkpoint,trace_record=:trace_record,error=NULL WHERE id=:id""",
                    {"trace": encode(record), "artifacts": encode(list(unique.values())), "committed": now(),
                     "checkpoint": encode(checkpoint), "trace_record": encode(step_projection(record, checkpoint["outputs"])),
                     "id": step["id"]})
                terminal_candidate = relay_state(record) == "End"
                from aros_research.spirit.publication import publish_result
                publish_result(service, run, record, outputs=checkpoint["outputs"])
                service.store.event(run["session_id"], "step_committed", {"step_id": step["id"], "run_id": run_id,
                    "loop_completed": False, "terminal_candidate": terminal_candidate,
                    "awaiting_spirit": True})
                from aros_research.trace_files import enqueue_step
                enqueue_step(service, step)
        from aros_research.trace_files import enqueue_run
        enqueue_run(service, run)
        if not run["consumed"]:
            service.db.execute("UPDATE research_runs SET consumed=1 WHERE id=:id", {"id": run_id})
            service.store.event(run["session_id"], "run_consumed", {"run_id": run_id, "kind": run["kind"]})
        return True


def pending_runs(service, session_id=None):
    selected = " AND r.session_id=:session" if session_id is not None else ""
    return service.store.all(f"""SELECT r.id,r.session_id,r.status,r.kind,r.revision,r.consumed FROM research_runs r
        WHERE r.kind!='auxiliary' AND r.status!='pending_create'
        AND (r.consumed=0 OR EXISTS(SELECT 1 FROM research_branches b
            WHERE b.run_id=r.id AND b.status IN ('completed','failed','cancelled')
            AND NOT EXISTS(SELECT 1 FROM research_decisions d WHERE d.run_id=r.id AND d.status='pending')))
        AND NOT EXISTS(SELECT 1 FROM research_deleted_objects d
            WHERE d.kind='session' AND d.id=r.session_id AND d.deleted_at IS NOT NULL)
        {selected} ORDER BY r.created_at,r.id""", {"session": session_id} if selected else {})


def collect_run(service, run_id):
    from aros_research.support_results import observe_run
    run = service.store.one("SELECT status,consumed FROM research_runs WHERE id=:id", {"id": run_id})
    if run is None:
        raise KeyError(run_id)
    if run["status"] == "pending_create":
        return
    if not run["consumed"]:
        if run["status"] not in TERMINAL:
            refresh(service, run_id)
        observe_run(service, run_id)
        state = service.store.one("SELECT status FROM research_runs WHERE id=:run", {"run": run_id})
        if state["status"] in TERMINAL and collect_usage(service, run_id):
            consume(service, run_id)
    branch = service.store.one("""SELECT id FROM research_branches
        WHERE run_id=:run AND status IN ('completed','failed','cancelled')
        AND NOT EXISTS(SELECT 1 FROM research_decisions d WHERE d.run_id=:run AND d.status='pending')""",
        {"run": run_id})
    if branch:
        service.merge_branch(branch["id"], command_id=f"auto-merge:{branch['id']}")


def advance(service, session_id, *, include_snapshot=True, observe_runs=True):
    service.store.require("research_sessions", session_id)
    dispatch_domain_controls(service, session_id)
    from .allowance import sync
    if not sync(service, session_id):
        return service.snapshot(session_id) if include_snapshot else {"id": session_id}
    from aros_research.spirit.boundary import prepare as prepare_spirit
    from .execution_control import blocked
    execution_allowed = not blocked(service, session_id)
    if execution_allowed:
        prepare_spirit(service, session_id)
    admit_step(service, session_id, execution_allowed=execution_allowed)
    failed_deliveries = dispatch(service, session_id)
    from aros_research.job_results import deliver
    from aros_research.support_results import deliver as deliver_support
    failure = None
    for delivery in (deliver, deliver_support):
        try:
            delivery(service, session_id)
        except Exception as error:
            if failure is None:
                failure = error
    spirit_consumed = False
    runs = pending_runs(service, session_id) if observe_runs else []
    for run in runs:
        # A failed command already attempted to reconcile its Run. Do not let
        # another read of that endpoint prevent independent completed replies.
        if run["id"] in failed_deliveries:
            continue
        try:
            collect_run(service, run["id"])
            if service.store.one("SELECT status FROM research_runs WHERE id=:run", {"run": run["id"]})["status"] not in TERMINAL:
                collect_usage(service, run["id"])
            if run["kind"] == "spirit" and service.store.one(
                    "SELECT consumed FROM research_runs WHERE id=:id", {"id": run["id"]})["consumed"]:
                spirit_consumed = True
        except Exception as error:
            if failure is None:
                failure = error
    from aros_research.spirit.replies import reconcile_replies
    reconcile_replies(service, session_id)
    prepared = []
    if execution_allowed:
        from .loops import continue_handoff
        continue_handoff(service, session_id)
        spirit = prepare_spirit(service, session_id)
        if spirit is not None:
            prepared.append(spirit["id"])
    if execution_allowed:
        if spirit_consumed:
            prepared.append(admit_step(service, session_id))
        dispatch(service, session_id, command_ids=[f"create:{run_id}" for run_id in prepared if run_id is not None])
    if failure is not None:
        raise failure
    if include_snapshot:
        return service.snapshot(session_id)
    return {"id": session_id, "last_event_seq": service.db.execute(
        "SELECT COALESCE(MAX(seq),0) FROM research_events WHERE session_id=:session", {"session": session_id}).fetchone()[0]}


def related_run_registered(service, spec):
    from .run_identity import same_owner
    from aros_research.purge import ensure_not_purging

    session_id = spec["domain"].get("session_id")
    with service.db.session():
        existing = service.store.one("SELECT kind,session_id,control_data FROM research_runs WHERE id=:id",
                                     {"id": spec["run_id"]})
        if existing is None:
            return False
        ensure_not_purging(service, "session", session_id)
        if service.store.one("SELECT id FROM research_sessions WHERE id=:id", {"id": session_id}) is None:
            raise KeyError(session_id)
    if existing["kind"] != "auxiliary" or existing["session_id"] != session_id:
        raise ValueError("An existing owning Run cannot be reclassified as auxiliary")
    if not same_owner(spec, json.loads(existing["control_data"])["spec"]):
        raise ValueError("Related Run ownership differs from its registered identity")
    return True


def register_related_run(service, spec, actor="auxiliary"):
    """Associate support work before dispatch so human control includes it."""
    from .run_identity import registered_scope, same_scope
    if related_run_registered(service, spec):
        return
    session_id = spec["domain"].get("session_id")
    with service.store.transaction(session_id):
        if related_run_registered(service, spec):
            return
        from aros_research.purge import ensure_not_purging
        ensure_not_purging(service, "session", session_id)
        session = service.store.one("SELECT scope,current_loop FROM research_sessions WHERE id=:id", {"id": session_id})
        if session is None:
            raise KeyError(session_id)
        session = decoded(session, "scope")
        if not same_scope(spec["scope"], session["scope"]):
            if not registered_scope(service, session_id, spec["scope"]):
                raise ValueError("Related Run scope is not registered to this Session")
        loop_id = spec["domain"].get("loop_id")
        if loop_id:
            loop = service.store.require("research_loops", loop_id)
            if loop["session_id"] != session_id:
                raise ValueError("Related Run Loop belongs to another Session")
            organizing = (actor in {"Explanation", "ContextOrganizer"}
                          and not spec.get("tools") and not spec.get("external_tools"))
            if not organizing and (loop_id != session["current_loop"]
                                   or loop["status"] not in {"active", "budget_exhausted"}):
                raise ValueError("New research work requires this Session's current unfinished Loop")
        service.db.execute("""INSERT INTO research_runs
            (id,session_id,step_id,actor,kind,spec,trace_spec,trace_snapshot,control_data,created_at)
            VALUES(:id,:session,:step,:actor,'auxiliary',:spec,:trace,'{}',:control,:created)""",
            {"id": spec["run_id"], "session": session_id, "step": spec["domain"].get("step_id"),
             "actor": actor, "spec": encode(spec), "trace": encode(spec_projection(spec, actor)),
             "control": encode({"spec": spec_control_projection(spec), "snapshot": {}}), "created": now()})


def observe_related_run(service, snapshot, actor="auxiliary"):
    spec = snapshot["spec"]
    register_related_run(service, spec, actor)
    existing = service.store.one("SELECT kind,session_id,consumed,status,revision FROM research_runs WHERE id=:id",
                                 {"id": spec["run_id"]})
    if (existing and existing["kind"] == "auxiliary" and existing["session_id"] == spec["domain"].get("session_id")
            and existing["consumed"] and existing["status"] in TERMINAL
            and existing["revision"] >= snapshot["revision"]):
        return decoded(service.store.require("research_runs", spec["run_id"]), "spec", "snapshot", "usage")
    observe(service, snapshot)
    if collect_usage(service, spec["run_id"]):
        consume(service, spec["run_id"])
    return decoded(service.store.require("research_runs", spec["run_id"]), "spec", "snapshot", "usage")
