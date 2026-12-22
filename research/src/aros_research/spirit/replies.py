"""Durable human reply obligations, independent of a Run's delivery lifetime."""
from __future__ import annotations

from aros_research.context.compiler import text_message
from aros_research.core.service import TERMINAL, decoded
from aros_research.core.store import encode, now
from aros_research.human_identity import message_author
from aros_research.ttcs import Conflict
from .dialogue import DialoguePreparationChanged, NativeBranchUnavailable, association, branch, main_dialogue, spirit
from .routing import branch_plan, reply_route


def reply_record(service, message_id):
    return decoded(service.store.one("SELECT * FROM research_replies WHERE message_id=:message", {"message": message_id}), "plan", "result")


def _assignment_wait(service, reply, error):
    plan = reply["plan"]
    reason, detail = error.reason, str(error)
    if plan.get("waiting_reason") == reason and plan.get("error") == detail:
        return
    plan = {**plan, "waiting_reason": reason, "error": detail}
    service.db.execute("UPDATE research_replies SET plan=:plan WHERE message_id=:message",
                       {"plan": encode(plan), "message": reply["message_id"]})
    service.store.event(reply["session_id"], "reply_waiting", {
        "message_id": reply["message_id"], "generation": reply["generation"],
        "source_run_id": plan.get("source_run_id"), "waiting_reason": reason, "error": detail})


def _has_answer(service, run, messages):
    from aros_research.core.active_numbers import message_id
    from aros_research.context.meta_trace import output_object, result_text
    from aros_research.outputs import messages as authored_messages
    from .publication import _published
    from .response_recovery import publications

    native_ids = {message["message_id"] for message in messages}
    responses = service.store.all("""SELECT id,content,source_message_id FROM research_messages
        WHERE session_id=:session AND source_run_id=:run AND actor=:actor
        AND kind IN ('response','branch_result')""",
        {"session": run["session_id"], "run": run["id"], "actor": run["actor"]})
    responses = [decoded(response, "content") for response in responses
                 if response["source_message_id"] in native_ids]
    for response in authored_messages(service, responses):
        if (any(block.get("text", "").strip() for block in response["content"])
                or (response["outputs"] or {}).get("artifacts")):
            return True
    calls = {call["tool_call_id"] for message in messages for call in message.get("tool_calls", [])
             if call.get("name") == "active"}
    for item in publications(service, run, include_recovery=True):
        published = _published(service, run, item["id"], include_recovery=True)
        if published is None:
            continue
        if published["source_message_id"] in native_ids:
            return True
        if published["source_message_id"] is None:
            # Legacy active messages have no source columns; the retained tool
            # receipt still ties the publication to its actual native call.
            for message in messages:
                if message.get("role") != "tool" or message.get("tool_call_id") not in calls:
                    continue
                try:
                    receipt = output_object(result_text({"result": {"content": message.get("content", [])}}))
                except ValueError:
                    continue
                ref = receipt.get("published_message_id", receipt.get("message_id"))
                if message_id(service, run["session_id"], ref) == item["id"]:
                    return True
    return False


def response_to_message(service, session_id, message_id, command_id=None):
    message = service.store.require("research_messages", message_id)
    if message["session_id"] != session_id or message_author(message) != "human":
        raise ValueError("Reply to an actual human message in this Session")
    command_id = command_id or f"respond:{message_id}"
    request = dict(session_id=session_id, message_id=message_id)
    with service.store.transaction(session_id, command_id=command_id):
        saved = service.store.replay(command_id, "response_to_message", request)
        service.db.execute("""INSERT INTO research_replies(message_id,session_id,created_at)
            VALUES(:message,:session,:created) ON CONFLICT(message_id) DO NOTHING""",
            {"message": message_id, "session": session_id, "created": now()})
        if not saved:
            service.store.remember(command_id, "response_to_message", request, {"message_id": message_id})
        elif saved.get("id") and not reply_record(service, message_id)["run_id"]:
            # Adopt a pre-reply-ledger command without dispatching it again.
            delivered = decoded(service.store.one("SELECT payload FROM research_outbox WHERE command_id=:id",
                                {"id": f"input:{saved['id']}:{message_id}"}), "payload")
            input_id = delivered["payload"]["message_id"] if delivered else message_id
            service.db.execute("UPDATE research_replies SET state='awaiting',run_id=:run,input_id=:input,result=:result WHERE message_id=:message",
                               {"run": saved["id"], "input": input_id, "result": encode(saved), "message": message_id})
    return assign_reply(service, message_id)


def retry_reply(service, session_id, message_id, *, command_id):
    """Explicitly continue one unanswered input using its existing reply ledger."""
    from aros_research.core.service import nonempty

    nonempty(command_id, "command_id")
    request = dict(session_id=session_id, message_id=message_id)
    with service.store.transaction(session_id, command_id=command_id):
        saved = service.store.replay(command_id, "retry_reply", request)
        if saved is None:
            service.lifecycle.ensure_active("session", session_id)
            session = service.store.require("research_sessions", session_id)
            if session["cancelled"]:
                raise Conflict("Session is cancelled")
            message = service.store.require("research_messages", message_id)
            reply = reply_record(service, message_id)
            if message["session_id"] != session_id or message_author(message) != "human":
                raise ValueError("Retry an actual human message in this Session")
            if not reply or reply["state"] != "needs_attention":
                raise Conflict("This human reply does not need retry")
            source = service.store.require("research_runs", reply["run_id"])
            if source["status"] not in TERMINAL or not source["consumed"]:
                raise Conflict("The previous reply still has work")
            plan = {"kind": "spirit" if source["actor"] == "SessionSpirit" else "dialogue",
                    "actor": source["actor"], "source_run_id": source["id"]}
            saved = {"message_id": message_id, "generation": reply["generation"] + 1}
            service.db.execute("""UPDATE research_replies SET state='pending',generation=:generation,
                plan=:plan,run_id=NULL,input_id=NULL,result=NULL WHERE message_id=:message""",
                {"generation": saved["generation"], "plan": encode(plan), "message": message_id})
            service.store.remember(command_id, "retry_reply", request, saved)
            service.store.event(session_id, "reply_retry_requested",
                {**saved, "previous_run_id": source["id"]})

    # assign_reply already saves a generation-specific creation receipt before
    # binding the reply. Reuse it across lost responses and later retry clicks.
    intent = f"reply:{message_id}:{saved['generation']}"
    binding = decoded(service.store.one("SELECT result FROM research_commands WHERE id=:id", {"id": intent}), "result")
    if binding is None:
        assign_reply(service, message_id, prepare_paused=True)
        binding = decoded(service.store.require("research_commands", intent), "result")
    return {**saved, "run_id": binding["result"]["id"]}


def assign_reply(service, message_id, *, prepare_paused=False):
    """Persist the routing choice before any snapshot/shared-memory I/O."""
    session_id = reply_record(service, message_id)["session_id"]
    with service.store.transaction(session_id):
        reply = reply_record(service, message_id)
        if reply["result"]:
            return reply["result"]
        try:
            service.lifecycle.ensure_active("session", session_id)
        except Conflict:
            return {"message_id": message_id, "status": "pending", "waiting_reason": "deleted"}
        if (service.store.require("research_sessions", session_id)["paused"]
                and not (prepare_paused and (reply["plan"] or {}).get("kind") in {"spirit", "dialogue"})):
            return {"message_id": message_id, "status": "pending", "waiting_reason": "paused"}
        if not reply["plan"]:
            recipient = service.store.require("research_messages", message_id)["recipient"]
            _, plan = reply_route(service, session_id, recipient)
            service.db.execute("UPDATE research_replies SET plan=:plan WHERE message_id=:message", {"plan": encode(plan), "message": message_id})
            reply["plan"] = plan
    plan = reply["plan"]
    message = decoded(service.store.require("research_messages", message_id), "content")
    authored = {"source_message_id": message_id, "content": message["content"]}
    for key in ("human_user_id", "sources"):
        if message.get(key):
            authored[key] = message[key]
    prompt = "Respond to this human message in the ongoing Session:\n" + encode(authored)
    intent = f"reply:{message_id}:{reply['generation']}"
    input_id = intent
    created = decoded(service.store.one("SELECT operation,result FROM research_commands WHERE id=:id", {"id": intent}), "result")
    operation = "main_dialogue" if plan["kind"] == "dialogue" else "spirit" if plan["kind"] == "spirit" else None
    if created and operation and created["operation"] == operation:
        # Creation and reply binding have separate durable receipts. Preserve
        # accepted old requests instead of rebuilding them with a new context.
        result = association(service, created["result"]["id"])
    elif plan["kind"] == "reuse":
        result = association(service, plan["run_id"])
        if "branch_id" in plan:
            result["branch_id"] = plan["branch_id"]
        input_id = f"{message_id}:{result['id']}"
    elif plan["kind"] == "branch":
        try:
            created = branch(service, reply["session_id"], plan["source_run_id"], prompt,
                             command_id=intent, input_id=input_id, source_message_id=message_id)
        except NativeBranchUnavailable as error:
            with service.store.transaction(session_id):
                current = reply_record(service, message_id)
                if current["result"]:
                    return current["result"]
                source = service.store.require("research_runs", plan["source_run_id"])
                finished = error.reason == "terminal" and source["consumed"]
                if finished:
                    # Consumption need not commit a Step. Preserve the actual
                    # terminal Main context, including work without Meta-Trace.
                    next_plan = ({"kind": "spirit"} if source["actor"] == "SessionSpirit" else
                                 {"kind": "dialogue", "actor": source["actor"]})
                    next_plan["source_run_id"] = source["id"]
                    service.db.execute("UPDATE research_replies SET plan=:plan WHERE message_id=:message",
                                       {"plan": encode(next_plan), "message": message_id})
                else:
                    _assignment_wait(service, current, error)
            if finished:
                return assign_reply(service, message_id)
            # Preserve the reply obligation and its Main; context recovery may
            # proceed without a branch pause or another model Run.
            return {"message_id": message_id, "status": "pending",
                    "source_run_id": plan["source_run_id"], "waiting_reason": error.reason}
        result = association(service, created["run_id"])
        result["branch_id"] = created["id"]
    else:
        try:
            if plan["kind"] == "dialogue":
                result = main_dialogue(service, reply["session_id"], plan["actor"], "Respond to the latest human input above.",
                                      command_id=intent, input_id=input_id, source_run_id=plan.get("source_run_id"),
                                      source_message_id=message_id)
            else:
                result = spirit(service, reply["session_id"], "Respond to the latest human input above.", command_id=intent, input_id=input_id,
                                source_run_id=plan.get("source_run_id"), source_message_id=message_id)
        except DialoguePreparationChanged:
            # The saved reply remains pending for the normal worker tick.
            return {"message_id": message_id, "status": "pending"}
    with service.store.transaction(session_id):
        current = reply_record(service, message_id)
        if current["result"]:
            return current["result"]
        if plan["kind"] in {"spirit", "dialogue"}:
            delivered = decoded(service.store.one("SELECT payload FROM research_outbox WHERE command_id=:command",
                {"command": f"input:{result['id']}:{message_id}"}), "payload")
            if delivered:
                input_id = delivered["payload"]["message_id"]
        if plan["kind"] == "reuse":
            command = f"input:{result['id']}:{message_id}"
            existing = decoded(service.store.one("SELECT payload FROM research_outbox WHERE command_id=:id", {"id": command}), "payload")
            if existing:
                input_id = existing["payload"]["message_id"]
            else:
                service.store.enqueue(reply["session_id"], result["id"], "input",
                                      text_message(input_id, "user", prompt), command)
        assigned_plan = {key: value for key, value in current["plan"].items() if key not in {"waiting_reason", "error"}}
        service.db.execute("""UPDATE research_replies SET state='awaiting',run_id=:run,input_id=:input,result=:result,plan=:plan
            WHERE message_id=:message""", {"run": result["id"], "input": input_id, "result": encode(result),
                                          "plan": encode(assigned_plan), "message": message_id})
        service.store.event(reply["session_id"], "reply_assigned", {"message_id": message_id,
                            "run_id": result["id"], "generation": reply["generation"]})
    return result


def reconcile_replies(service, session_id):
    session = service.store.require("research_sessions", session_id)
    if session["cancelled"]:
        with service.store.transaction(session_id):
            service.db.execute("UPDATE research_replies SET state='cancelled' WHERE session_id=:session AND state IN ('pending','awaiting')", {"session": session_id})
        return
    candidates = service.store.all("""SELECT q.message_id FROM research_replies q
        LEFT JOIN research_runs r ON r.id=q.run_id
        LEFT JOIN research_steps t ON t.id=r.step_id AND t.session_id=q.session_id AND t.run_id=r.id
        WHERE q.session_id=:session AND
        (q.state='pending' OR (q.state='awaiting' AND r.consumed=1 AND r.status IN ('completed','failed','cancelled'))
         OR (q.state='awaiting' AND r.kind IN ('core','spirit','dialogue') AND r.status IN ('running','waiting','paused'))
         OR (q.state='awaiting' AND EXISTS(SELECT 1 FROM research_messages m
             WHERE m.session_id=q.session_id AND m.actor=r.actor AND m.kind='communication'
               AND m.source_run_id=r.id AND m.source_tool_call_id IS NOT NULL))
         OR (q.state='needs_attention' AND r.kind='core' AND r.consumed=1
             AND r.status='completed' AND t.status='committed'))""", {"session": session_id})
    for candidate in candidates:
        message_id = candidate["message_id"]
        with service.store.transaction(session_id):
            paused = service.store.require("research_sessions", session_id)["paused"]
            reply = reply_record(service, message_id)
            if reply["state"] in {"awaiting", "needs_attention"}:
                run = decoded(service.store.require("research_runs", reply["run_id"]), "snapshot")
                finished = run["status"] in TERMINAL and run["consumed"]
                messages = (run["snapshot"] or {}).get("messages", [])
                boundary = next((i for i, message in enumerate(messages)
                                 if message.get("message_id") == reply["input_id"] and message.get("role") == "user"), None)
                answered = (boundary is not None
                            and _has_answer(service, run, messages[boundary + 1:]))
                if paused and not answered:
                    continue
                # A worker can consume a branch before another worker merges
                # its answer. Only the merge publishes the final branch result.
                if (finished and not answered and run["kind"] == "branch"
                        and service.store.one("""SELECT id FROM research_branches
                            WHERE run_id=:run AND owns_pause=0 AND status!='merged'""", {"run": run["id"]})):
                    continue
                if reply["state"] == "needs_attention" and not answered:
                    continue
                if answered:
                    state = "answered"
                elif not finished:
                    if (run["kind"] not in {"core", "spirit", "dialogue"}
                            or boundary is not None or (reply["plan"] or {}).get("kind") != "reuse"):
                        continue
                    plan = branch_plan(service, run["id"], create=run["status"] in {"running", "waiting"})
                    if plan is None:
                        continue
                    service.db.execute("""UPDATE research_replies SET state='pending',plan=:plan,
                        run_id=NULL,input_id=NULL,result=NULL WHERE message_id=:message""",
                        {"plan": encode(plan), "message": message_id})
                    service.store.event(session_id, "reply_continuation_requested",
                        {"message_id": message_id, "previous_run_id": run["id"]})
                    state = "pending"
                elif run["status"] == "completed" and reply["generation"] == 0:
                    plan = {"kind": "spirit" if run["actor"] == "SessionSpirit" else "dialogue",
                            "actor": run["actor"], "source_run_id": run["id"]}
                    service.db.execute("""UPDATE research_replies SET generation=1,state='pending',plan=:plan,
                        run_id=NULL,input_id=NULL,result=NULL WHERE message_id=:message""",
                        {"plan": encode(plan), "message": message_id})
                    service.store.event(session_id, "reply_continuation_requested", {"message_id": message_id, "previous_run_id": run["id"]})
                    state = "pending"
                else:
                    state = "needs_attention"
                if state != "pending":
                    service.db.execute("UPDATE research_replies SET state=:state WHERE message_id=:message", {"state": state, "message": message_id})
                    service.store.event(session_id, f"reply_{state}", {"message_id": message_id, "run_id": run["id"]})
        if not paused and reply_record(service, message_id)["state"] == "pending":
            assign_reply(service, message_id)
