"""SessionSpirit participates once after each completed Core Step."""
from copy import deepcopy
import json

from aros_research.context.compiler import digest, text_message
from aros_research.context.meta_trace import ROLES, PHASES, relay_state
from aros_research.core.store import encode


MAX_PROTOCOL_CORRECTIONS = 2


# Only the current Loop's latest Step can precede the next admission. Imported
# older Steps remain history rather than generating a backlog of model work.
LATEST_STEP = """SELECT t.id,t.ordinal,t.role,t.phase,t.loop_id,t.meta_trace FROM research_steps t JOIN research_sessions s
    ON s.id=t.session_id AND s.current_loop=t.loop_id
    WHERE t.session_id=:session AND t.status='committed'
    ORDER BY t.ordinal DESC LIMIT 1"""

UNPREPARED = """EXISTS(SELECT 1 FROM research_steps t WHERE t.session_id=s.id AND t.loop_id=s.current_loop
    AND t.status='committed' AND NOT EXISTS(SELECT 1 FROM research_steps newer
        WHERE newer.loop_id=t.loop_id AND newer.ordinal>t.ordinal)
    AND NOT EXISTS(SELECT 1 FROM research_runs r WHERE r.step_id=t.id AND r.kind='spirit'))"""


def _terminal(step):
    return relay_state(json.loads(step["meta_trace"])) == "End"


def _latest_run(service, step):
    return service.store.one("""SELECT id,session_id,consumed FROM research_runs WHERE step_id=:step AND kind='spirit'
        ORDER BY created_at DESC,id DESC LIMIT 1""", {"step": step["id"]})


def outcome_id_sql(run_id):
    return f"""COALESCE((SELECT replay.id FROM research_commands replay
        WHERE replay.id='spirit-completion-replay:' || {run_id} AND replay.operation='spirit_completion'),
        'spirit-completion:' || {run_id})"""


def _outcome(service, run_id):
    row = service.store.one(f"""SELECT result FROM research_commands
        WHERE id={outcome_id_sql(':run')} AND operation='spirit_completion'""", {"run": run_id})
    return json.loads(row["result"]) if row else None


def _review(service, run_id):
    row = service.store.one("SELECT checkpoint FROM research_run_contexts WHERE run_id=:run", {"run": run_id})
    checkpoint = json.loads(row["checkpoint"]) if row else {}
    return checkpoint.get("step_handoff") or checkpoint.get("terminal_review")


def recovery_source_ids(service, run):
    previous = run["parent_run_id"]
    if run["kind"] != "spirit" or not run["step_id"] or not previous:
        return set()
    rows = service.store.all("""WITH RECURSIVE reviews(id,parent_run_id) AS (
        SELECT id,parent_run_id FROM research_runs
        WHERE id=:previous AND session_id=:session AND step_id=:step AND kind='spirit'
        UNION
        SELECT r.id,r.parent_run_id FROM research_runs r JOIN reviews p ON r.id=p.parent_run_id
        WHERE r.session_id=:session AND r.step_id=:step AND r.kind='spirit'
    ) SELECT id FROM reviews""", {"previous": previous, "session": run["session_id"], "step": run["step_id"]})
    return {"spirit-review-recovery:" + row["id"] for row in rows}


def _save_outcome(service, run, review, status, *, command_id=None, **fields):
    result = {**review, "run_id": run["id"], "status": status, **fields}
    service.store.remember(command_id or "spirit-completion:" + run["id"], "spirit_completion", review, result)
    service.store.event(run["session_id"], "spirit_completion_reviewed", result)
    return True


def _blocked_work(service, run):
    from aros_research.loop_work import view
    work = view(service, run["session_id"], exclude_run_id=run["id"])
    return [{key: item[key] for key in ("kind", "task_id", "blocked")}
            for item in work["support"] if item.get("blocked")]


def _retry_requested(service, run):
    outcome = _outcome(service, run["id"])
    if not outcome:
        return False
    if outcome["status"] in {"reassess", "protocol_correction"}:
        return True
    if outcome["status"] == "waiting_for_work":
        from aros_research.loop_work import can_review, refresh
        refresh(service, run["session_id"])
        if can_review(service, run["session_id"], exclude_run_id=run["id"]):
            return True
        return bool(_blocked_work(service, run))
    if outcome["status"] == "waiting_for_human":
        decision = service.store.require("research_decisions", outcome["decision_id"])
        return decision["status"] in {"resolved", "withdrawn"}
    return outcome["status"] == "needs_attention" and service.store.one(
        "SELECT id FROM research_commands WHERE id=:id", {"id": "spirit-completion-retry:" + run["id"]}) is not None


def attention_sql(service):
    """Compact result receipts, never full native snapshots, drive status queries."""
    from aros_research.storage.sql import json_text
    status = json_text(service.db.dialect, "review.result", "status")
    return f"""EXISTS(SELECT 1 FROM research_steps t JOIN research_runs r ON r.step_id=t.id AND r.kind='spirit'
        JOIN research_commands review ON review.id={outcome_id_sql('r.id')}
        WHERE t.session_id=s.id AND t.loop_id=s.current_loop AND {status}='needs_attention'
        AND NOT EXISTS(SELECT 1 FROM research_steps newer WHERE newer.loop_id=t.loop_id AND newer.ordinal>t.ordinal)
        AND NOT EXISTS(SELECT 1 FROM research_runs newer WHERE newer.step_id=t.id AND newer.kind='spirit'
            AND (newer.created_at>r.created_at OR (newer.created_at=r.created_at AND newer.id>r.id)))
        AND NOT EXISTS(SELECT 1 FROM research_commands retry WHERE retry.id='spirit-completion-retry:' || r.id))"""


def needs_attention(service, session_id):
    return service.store.one(f"SELECT s.id FROM research_sessions s WHERE s.id=:session AND {attention_sql(service)}",
                             {"session": session_id}) is not None


def request_retry(service, session_id):
    step = service.store.one(LATEST_STEP, {"session": session_id})
    run = _latest_run(service, step) if step else None
    outcome = _outcome(service, run["id"]) if run else None
    if not outcome or outcome["status"] != "needs_attention":
        return None
    service.store.remember("spirit-completion-retry:" + run["id"], "retry_spirit_completion",
                           {"run_id": run["id"]}, {"step_id": step["id"]})
    service.store.event(session_id, "spirit_completion_retry_requested", {"step_id": step["id"], "run_id": run["id"]})
    return step["id"]


def continuation(service, session_id):
    step = service.store.one(LATEST_STEP, {"session": session_id})
    run = _latest_run(service, step) if step else None
    result = _outcome(service, run["id"]) if run else None
    if result and result["status"] == "continue":
        result.pop("task", None)
        return result
    return None


def defer_decision(service, run, decision):
    review = _review(service, run["id"])
    if review:
        _save_outcome(service, run, review, "waiting_for_human", decision_id=decision["id"])


def _observed_human_seq(service, run, review):
    through = review.get("human_seq", 0)
    humans = service.store.all("""SELECT id,kind,seq,recipient FROM research_messages
        WHERE session_id=:session AND actor='human' AND seq>:after ORDER BY seq""",
        {"session": run["session_id"], "after": through})
    if not humans:
        return through
    for human in humans:
        if human["recipient"] not in (None, "SessionSpirit"):
            break
        through = human["seq"]
    messages = run["snapshot"].get("messages", [])
    final = next((i for i in range(len(messages) - 1, -1, -1)
                  if messages[i].get("role") == "assistant" and not messages[i].get("tool_calls")), 0)
    observed = messages[:final]
    visible = {message.get("message_id") for message in observed}
    missing = [human for human in humans if human["recipient"] in (None, "SessionSpirit")
               and not visible.intersection({human["id"], f"{human['id']}:{run['id']}"})]
    if not missing:
        return through
    if any(human["kind"] != "decision_reply" for human in missing):
        return None
    from aros_research.storage.sql import json_text
    message_id = json_text(service.db.dialect, "e.data", "message_id")
    decision_id = json_text(service.db.dialect, "e.data", "decision_id")
    decisions = service.store.all(f"""SELECT {message_id} AS message_id,d.tool_call_id FROM research_events e
        JOIN research_decisions d ON d.id={decision_id}
        WHERE e.session_id=:session AND e.kind='decision_resolved'
        AND d.run_id=:run AND d.status='resolved'""", {"session": run["session_id"], "run": run["id"]})
    calls = {item["tool_call_id"] for item in observed if item.get("role") == "tool" and item.get("tool_call_id")}
    answered = {decision["message_id"] for decision in decisions if decision["tool_call_id"] in calls}
    return through if all(human["id"] in answered for human in missing) else None


def handoff_response(record):
    if "Method" not in record and "understanding" in record and "handoff" in record:
        return {**record, "Method": "Spirit-Response"}
    return record


def completion_decision(review, record):
    if review.get("routing"):
        handoff = record.get("handoff")
        state = handoff.get("state") if isinstance(handoff, dict) else None
        if state == "End":
            return "stop" if record.get("completion") == "stop" else "complete"
        return "continue" if state == "Continue" else None
    value = record.get("completion")
    return value if isinstance(value, str) else None


def _handoff_error(review, record):
    from aros_research.core.loops import valid_route
    from aros_research.core.service import MODES

    handoff = record.get("handoff")
    if not isinstance(handoff, dict):
        return "handoff must be a top-level JSON object alongside Method"
    decision = completion_decision(review, record)
    if record.get("Method") != "Spirit-Response" or decision is None:
        return "Step handoff requires Spirit-Response and handoff.state=Continue|End"
    if decision != "continue" and not record.get("understanding"):
        return "Explain the basis for ending the Loop in understanding"
    if decision == "continue" and (handoff.get("agent") not in ROLES or handoff.get("phase") not in PHASES):
        return "A Continue handoff requires agent=Agent1|Agent2|Agent3|Agent4 and phase=Explore|Execute|Express"
    next_loop = handoff.get("next_loop")
    if next_loop is not None and (
            decision != "complete" or not isinstance(next_loop, dict)
            or not valid_route(next_loop.get("agent"), next_loop.get("phase"))
            or next_loop.get("stage") not in ("research", "delivery")
            or not isinstance(next_loop.get("mode"), str) or next_loop["mode"] not in MODES):
        return ("An End handoff.next_loop requires stage=research|delivery and a supported mode. "
                "If choosing the first Core, supply both agent and phase.")
    return None


def consume_review(service, run, record, *, command_id=None, response_error=None):
    review = _review(service, run["id"])
    if not review:
        return True

    def save(status, **fields):
        return _save_outcome(service, run, review, status, command_id=command_id, **fields)

    session = service.store.require("research_sessions", run["session_id"])
    latest = service.store.one(LATEST_STEP, {"session": run["session_id"]})
    if (session["cancelled"] or session["current_loop"] != review["loop_id"]
            or not latest or latest["id"] != review["step_id"]):
        return save("superseded")
    if session["paused"] or service._pending_decisions(run["session_id"]):
        return False
    loop = service.store.require("research_loops", review["loop_id"])
    if session["goal_revision"] != review["goal_revision"]:
        aligned = service.store.one("""SELECT m.source_run_id FROM research_goals g
            JOIN research_messages m ON m.id=g.source_message_id
            WHERE g.session_id=:session AND g.revision=:revision AND m.actor='SessionSpirit'""",
            {"session": run["session_id"], "revision": session["goal_revision"]})
        if aligned and aligned["source_run_id"] == run["id"]:
            # The same Spirit just authored this alignment. Keep its frozen
            # context intact and record the goal actually judged in the receipt.
            review = {**review, "goal_revision": session["goal_revision"]}
    error = str(response_error) if response_error is not None else None
    if run["status"] != "completed":
        error = "Spirit handoff Run " + run["status"] + "; the next research responsibility remains undecided"
    elif session["goal_revision"] != review["goal_revision"]:
        return save("reassess",
                             reason="The goal changed during the handoff; read the current working goal")
    elif (observed_seq := _observed_human_seq(service, run, review)) is None:
        return save("reassess",
                             reason="A human input was not observed before the handoff")
    handoff = record.get("handoff") or {}
    if not isinstance(handoff, dict):
        handoff = {}
    next_loop = handoff.get("next_loop")
    decision = completion_decision(review, record)
    if review.get("routing"):
        reason = record.get("understanding")
        if error is None:
            error = _handoff_error(review, record)
    else:
        # A frozen pre-upgrade review finishes under the contract it received.
        reason = record.get("completion_reason")
        decisions = {"complete", "continue", "stop"} if loop["stage"] else {"complete", "continue"}
        if error is None and (record.get("Method") != "Spirit-Response" or not isinstance(decision, str) or decision not in decisions
                              or not isinstance(reason, str) or not reason.strip()):
            error = "Terminal review requires Spirit-Response, completion=complete|continue and completion_reason"
    if error is None and decision == "stop":
        source = service.store.one("SELECT id FROM research_messages WHERE id=:id AND session_id=:session AND actor='human'",
            {"id": record.get("source_message_id"), "session": run["session_id"]})
        if not source:
            error = "A human-requested stop must cite its source_message_id in this Session"
    if error is None and decision in {"complete", "stop"}:
        blocked = _blocked_work(service, run)
        if blocked:
            review = {**review, "blocked_work": blocked}
            error = ("The Loop still owns unfinished blocked tasks. An End response does not cancel them. "
                     "Use the task's control action to cancel work that is no longer needed, or return Continue "
                     "with the remaining research responsibility. If a necessary input is missing, use the "
                     "existing decision or wait tool. Preserve completed results and the original goal.")
    if error and run["status"] == "completed":
        corrections = review.get("protocol_corrections", 0)
        if corrections < MAX_PROTOCOL_CORRECTIONS:
            return save("protocol_correction", error=error,
                                 protocol_corrections=corrections + 1)
    if error:
        return save("needs_attention", error=error)
    if decision in {"complete", "stop"}:
        from aros_research.loop_work import view
        work = view(service, run["session_id"], exclude_run_id=run["id"])
        if not work["ready_to_finish"]:
            return save("waiting_for_work", work=work)
    role = handoff["agent"] if review.get("routing") and decision == "continue" else "Agent1"
    phase = handoff["phase"] if review.get("routing") and decision == "continue" else "Explore"
    if review.get("routing"):
        from aros_research.core.loops import agreed_delivery_of_active_research
        from .publication import publish_handoff
        final = decision == "stop" or (decision == "complete" and next_loop is None
                                       and not agreed_delivery_of_active_research(service, run["session_id"]))
        publish_handoff(service, run, record, final=final)
    service.db.execute("UPDATE research_loops SET status=:status,next_role=:role,next_phase=:phase WHERE id=:id",
        {"status": "active" if decision == "continue" else "completed",
         "role": role if decision == "continue" else latest["role"],
         "phase": phase if decision == "continue" else latest["phase"], "id": review["loop_id"]})
    result = {"completion_reason": reason} if reason else {}
    if review.get("routing") and next_loop is not None:
        result["next_loop"] = {key: next_loop[key] for key in ("stage", "mode", "agent", "phase")
                               if next_loop.get(key) is not None}
        result["human_seq"] = observed_seq
    if decision == "continue":
        result.update(next_role=role, next_phase=phase)
    if loop["stage"]:
        result["stage"] = loop["stage"]
    if decision == "stop":
        result["source_message_id"] = record["source_message_id"]
    return save(decision, **result)


def _reconsume_handoff(service, previous):
    from aros_research.context.meta_trace import output_object, result_text
    from aros_research.core.service import decoded
    from aros_research.loop_work import check, refresh

    command = "spirit-completion-replay:" + previous["id"]
    review = _review(service, previous["id"])
    outcome = _outcome(service, previous["id"])
    if (not review or not review.get("routing") or not outcome
            or outcome["status"] not in {"needs_attention", "protocol_correction"} or outcome.get("blocked_work")
            or service.store.one(
                "SELECT id FROM research_commands WHERE id=:id", {"id": command})):
        return False
    run = decoded(service.store.require("research_runs", previous["id"]), "snapshot")
    if run["status"] != "completed":
        return False
    try:
        original = output_object(result_text(run["snapshot"]))
    except ValueError:
        return False
    record = handoff_response(original)
    if _handoff_error(review, record):
        return False
    if completion_decision(review, record) in {"complete", "stop"}:
        refresh(service, run["session_id"])
    with service.store.transaction(run["session_id"]):
        check(service, run["session_id"])
        latest = service.store.one(LATEST_STEP, {"session": run["session_id"]})
        if not latest or _latest_run(service, latest) != previous:
            return True
        consume_review(service, run, record, command_id=command)
    return True


def waiting(service, session_id):
    from aros_research.loop_compat import LOOP_STARTED_KINDS
    step = service.store.one(LATEST_STEP, {"session": session_id})
    if not step:
        from aros_research.storage.sql import json_text
        purpose = json_text(service.db.dialect, "c.checkpoint", "purpose")
        initiation = service.store.one(f"""WITH RECURSIVE initiating(id) AS (
            SELECT {json_text(service.db.dialect, 'e.data', 'initiator_run_id')} FROM research_sessions s
                JOIN research_events e ON e.session_id=s.id AND e.kind IN {LOOP_STARTED_KINDS}
                AND {json_text(service.db.dialect, 'e.data', 'loop_id')}=s.current_loop
                WHERE s.id=:session AND {json_text(service.db.dialect, 'e.data', 'initiator_run_id')} IS NOT NULL
            UNION ALL
            SELECT {json_text(service.db.dialect, 'e.data', 'run_id')} FROM research_events e
                JOIN initiating p ON {json_text(service.db.dialect, 'e.data', 'source_run_id')}=p.id
                WHERE e.session_id=:session AND e.kind IN
                    ('spirit_response_continuation_requested','dialogue_response_continuation_requested'))
            SELECT EXISTS(SELECT 1 FROM initiating) AS present,
                EXISTS(SELECT 1 FROM initiating p JOIN research_runs r ON r.id=p.id
                    WHERE r.session_id=:session AND r.consumed=0
                    AND NOT EXISTS(SELECT 1 FROM research_waits w WHERE w.run_id=r.id AND w.status='waiting')
                ) AS pending""", {"session": session_id})
        if initiation["present"]:
            return bool(initiation["pending"])
        return service.store.one(f"""SELECT r.id FROM research_runs r
            JOIN research_run_contexts c ON c.run_id=r.id
            WHERE r.session_id=:session AND r.kind='spirit' AND r.step_id IS NULL
                AND r.consumed=0 AND {purpose}='initial_dialogue'
                AND NOT EXISTS(SELECT 1 FROM research_steps t WHERE t.session_id=r.session_id)
                AND NOT EXISTS(SELECT 1 FROM research_waits w WHERE w.run_id=r.id AND w.status='waiting')
            LIMIT 1""", {"session": session_id}) is not None
    run = _latest_run(service, step)
    if run and (_review(service, run["id"]) or _terminal(step)):
        result = _outcome(service, run["id"])
        if not run["consumed"] or (result and result["status"] in {
                "needs_attention", "waiting_for_human", "reassess", "protocol_correction", "waiting_for_work"}):
            return True
    return run is None or (not run["consumed"] and not service.store.one(
        "SELECT id FROM research_waits WHERE run_id=:run AND status='waiting' LIMIT 1", {"run": run["id"]}))


def _route_reminder(steps, step):
    """Review a repeated route once per milestone, using only committed Steps in this Loop."""
    def streak(key):
        count = 0
        for row in reversed(steps):
            if row["loop_id"] != step["loop_id"] or row["status"] != "committed" or row[key] != step[key]:
                break
            count += 1
        return count

    role, phase = streak("role"), streak("phase")
    pair = min(role, phase)
    facts = []
    if pair and pair % 3 == 0:
        facts.append(f"{step['role']} in {step['phase']} for {pair} consecutive Steps")
    if role > pair and role % 6 == 0:
        facts.append(f"{step['role']} for {role} consecutive Steps across phases")
    if phase > pair and phase % 6 == 0:
        facts.append(f"{step['phase']} for {phase} consecutive Steps across agents")
    if not facts:
        return ""
    return (", ".join(facts) + ". Keep a productive route. If progress has stalled, reconsider "
            "the approach, agent or phase.\n")


def _handoff_in_progress(service, session_id):
    return service.store.one("""SELECT r.id FROM research_runs r
        WHERE r.session_id=:session AND r.consumed=0 AND (
            r.kind='core' OR (r.step_id IS NOT NULL AND (
                (r.kind='spirit' AND NOT EXISTS(SELECT 1 FROM research_waits w
                    WHERE w.run_id=r.id AND w.status='waiting'))
                OR (r.kind='branch' AND EXISTS(SELECT 1 FROM research_branches b
                    WHERE b.run_id=r.id AND b.owns_pause=1)))))
        LIMIT 1""", {"session": session_id})


def prepare(service, session_id):
    from aros_research.loop_work import coordinate
    from aros_research.core.dispatch import prepare_run
    with coordinate(service, session_id):
        session = service.store.require("research_sessions", session_id)
        if session["paused"] or session["cancelled"] or service._pending_decisions(session_id):
            return
        step = service.store.one(LATEST_STEP, {"session": session_id})
        if not step:
            return
        previous = _latest_run(service, step)
        if previous and not _retry_requested(service, previous):
            return
        if _handoff_in_progress(service, session_id):
            return
        if previous and _reconsume_handoff(service, previous):
            return
    shared = service.read_shared_context(session_id)
    from aros_research.job_results import pending
    initial_jobs = pending(service, session_id)
    from .dialogue import _dialogue_source
    with service.db.transaction():
        latest_step = service.store.one(LATEST_STEP, {"session": session_id})
        if not latest_step or latest_step["id"] != step["id"] or _latest_run(service, step) != previous:
            return
        session = service.context_state(session_id)
        prepared_source = _dialogue_source(service, session, "SessionSpirit", "spirit", previous["id"] if previous else None)
        # Recovery below retains each prior review's additions. Do not also
        # copy those observations through the ordinary historical projection.
        recovered_runs = {row["id"] for row in service.store.all(
            "SELECT id FROM research_runs WHERE step_id=:step AND kind='spirit'", {"step": step["id"]})} if previous else set()
        messages, checkpoint = service.compile_context(session, actor="SessionSpirit", shared_snapshot=shared,
                                                       purpose="step_boundary",
                                                       step_event_excluded_runs=recovered_runs)
        stage = next(loop["stage"] for loop in session["loops"] if loop["id"] == step["loop_id"])
        from .finalization import handoff_contract
        reminder = "" if previous else _route_reminder(session["steps"], step)
        messages.append(text_message(f"spirit-boundary:{step['id']}", "user",
            f"Core Step {step['ordinal']} ({step['role']}, {step['phase']}) has committed its Meta-Trace. "
            "Read the research-history record above and the latest human input. "
            "Finish this Step's strategic handoff so the next Core can proceed.\n" + reminder + handoff_contract()))
        checkpoint["after_step_id"] = step["id"]
        human = service.store.one("""SELECT seq FROM research_messages WHERE session_id=:session AND actor='human'
            AND (recipient IS NULL OR recipient='SessionSpirit') ORDER BY seq DESC LIMIT 1""", {"session": session_id})
        checkpoint["step_handoff"] = {"step_id": step["id"], "loop_id": step["loop_id"], "routing": True,
            "goal_revision": session["goal_revision"], "human_seq": human["seq"] if human else 0}
        if stage:
            checkpoint["step_handoff"]["stage"] = stage
        if previous:
            from .observations import model_messages
            from aros_research.context.native_source import reference
            outcome = _outcome(service, previous["id"])
            blocked = (_blocked_work(service, previous) if outcome["status"] == "waiting_for_work"
                       else outcome.get("blocked_work", []))
            if blocked:
                checkpoint["step_handoff"]["blocked_work"] = blocked
                messages.append(text_message("spirit-work-failure:" + previous["id"], "user",
                    "Delegated work cannot progress because of the observed execution errors. "
                    "Use these observed failures to decide the remaining work. The tasks remain unfinished; "
                    "preserve their saved results and do not repeat completed actions.\n" + encode(blocked)))
            # Explicit retry starts a new correction allowance; human decisions
            # and changed goals preserve the existing response-repair count.
            checkpoint["step_handoff"]["protocol_corrections"] = (
                0 if outcome["status"] == "needs_attention" else outcome.get("protocol_corrections", 0))
            old = service.store.require("research_runs", previous["id"])
            snapshot = json.loads(old["snapshot"] or "{}")
            original = snapshot.get("spec", json.loads(old["spec"])).get("messages", [])
            recovered_ids = recovery_source_ids(service, old)
            recovered = [deepcopy(item) for item in snapshot.get("messages", [])
                         if item["message_id"] in recovered_ids]
            messages.extend(recovered)
            original_ids = {item["message_id"] for item in original}
            additions = [item for item in snapshot.get("messages", []) if item["message_id"] not in original_ids]
            source = {"run_id": previous["id"], "revision": old["revision"], "messages": additions}
            observations = {"messages": model_messages(source, read_refs=[
                reference({**source, "message_id": item["message_id"]}) for item in additions])}
            recovery = text_message("spirit-review-recovery:" + previous["id"], "user",
                "Continue the saved Step handoff using these original observations; do not repeat completed tools. "
                "The previous judgment does not authorize continuation or establish completion. "
                "Read the complete original human instructions and current goal above before deciding again; "
                "a prior assistant suggestion cannot replace them. Preserve the same authorized work and budget.\n"
                + encode(observations))
            messages.append(recovery)
            checkpoint["derived_message_ids"] = list(dict.fromkeys([
                *checkpoint.get("derived_message_ids", []),
                *(item["message_id"] for item in recovered), recovery["message_id"]]))
            if old["status"] == "completed" and outcome.get("error"):
                from aros_research.context.meta_trace import output_object, result_text
                response_error = outcome["error"]
                try:
                    output_object(result_text(snapshot))
                except ValueError as error:
                    response_error = str(error)
                messages.append(text_message("spirit-review-protocol:" + previous["id"], "user",
                    f"The saved Step handoff did not satisfy its response contract: {response_error}. "
                    "Use the retained evidence and original human goal to return the required Spirit-Response. "
                    "This is a protocol correction, not a new research task. Preserve uncertainties and unresolved "
                    "requirements; do not infer completion merely from having written an answer. "
                    "Do not repeat completed tools to reconstruct their saved results."))
            checkpoint["previous_review_run_id"] = previous["id"]
            from aros_research.core.decisions import withdrawn_inputs
            messages.extend(withdrawn_inputs(service, {previous["id"]}))
        checkpoint["messages"] = deepcopy(messages)
        checkpoint["content_sha256"] = digest(messages)
    with coordinate(service, session_id), service.store.transaction(session_id):
        from aros_research.loop_work import check
        check(service, session_id)
        current = service.store.require("research_sessions", session_id)
        if current["paused"] or current["cancelled"] or current["current_loop"] != step["loop_id"]:
            return
        if service._pending_decisions(session_id) or _handoff_in_progress(service, session_id):
            return
        latest_step = service.store.one(LATEST_STEP, {"session": session_id})
        if not latest_step or latest_step["id"] != step["id"] or _latest_run(service, step) != previous:
            return
        session = service.context_state(session_id)
        if _dialogue_source(service, session, "SessionSpirit", "spirit", previous["id"] if previous else None) != prepared_source:
            return
        run = prepare_run(service, session, actor="SessionSpirit", kind="spirit", messages=messages, step=step,
                          parent=previous["id"] if previous else None, step_handoff=True,
                          initial_job_deliveries=initial_jobs)
        service.store.save_run_context(run["id"], checkpoint)
        service.store.event(session_id, "spirit_boundary_prepared", {"step_id": step["id"], "run_id": run["id"]})
        return run
