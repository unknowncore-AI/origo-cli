"""Bind imported Spirit work to ordinary research dialogue and delivery owners."""
from copy import deepcopy

from .core.store import encode
from .legacy_continuation_runs import ident


def commit_spirit(service, plan, receipts):
    """Called inside the import's domain transaction, after all native receipts."""
    bindings = plan["bindings"]
    if not bindings and not plan["messages"] and not plan["decisions"]:
        return
    session_id = plan["session_id"]
    native = {request["spec"]["run_id"]: snapshot for request, snapshot, _ in receipts}
    for binding in bindings:
        run_id = binding["run_id"]
        service.db.execute("""UPDATE research_runs SET actor=:actor,kind=:kind,step_id=:step,
            parent_run_id=:parent,consumed=:consumed WHERE id=:run AND session_id=:session""",
            {"actor": binding["actor"], "kind": binding["kind"], "step": binding["step_id"],
             "parent": binding["parent_run_id"], "consumed": binding["consumed"],
             "run": run_id, "session": session_id})
        service.store.save_run_context(run_id, binding["checkpoint"])
        branch = binding.get("branch")
        if branch:
            source = native[branch["source_run_id"]]
            snapshot_id = ident(branch["source_run_id"], "native-snapshot", source["revision"])
            service.db.execute("""INSERT INTO research_native_snapshots
                (id,session_id,run_id,revision,snapshot,created_at)
                VALUES(:id,:session,:run,:revision,:snapshot,:created) ON CONFLICT(run_id,revision) DO NOTHING""",
                {"id": snapshot_id, "session": session_id, "run": branch["source_run_id"],
                 "revision": source["revision"], "snapshot": encode(source), "created": source["created_at"]})
            # The original fork cut remains in the research checkpoint. This
            # snapshot is the actual imported Main, not a fabricated old Run.
            service.db.execute("""INSERT INTO research_branches
                (id,session_id,source_run_id,snapshot_id,run_id,status,prefix_length,owns_pause,control_epoch)
                VALUES(:id,:session,:source,:snapshot,:run,:status,:prefix,1,0)""",
                {"id": branch["id"], "session": session_id, "source": branch["source_run_id"],
                 "snapshot": snapshot_id, "run": run_id, "status": native[run_id]["status"]
                    if native[run_id]["status"] in {"completed", "failed", "cancelled"} else "running",
                 "prefix": branch["prefix_length"]})
    for message in plan["messages"]:
        service.db.execute("""INSERT INTO research_messages
            (id,session_id,actor,recipient,kind,content,step_id,created_at,source_run_id,source_message_id)
            VALUES(:id,:session,:actor,:recipient,:kind,:content,:step,:created,:source_run,:source_message)""",
            {"id": message["id"], "session": session_id, "actor": message["actor"],
             "recipient": message.get("recipient"), "kind": message["kind"], "content": encode(message["content"]),
             "step": message.get("step_id"), "created": message["created_at"],
             "source_run": message.get("source_run_id"), "source_message": message.get("source_message_id")})
        service.store.event(session_id, "message", {"message_id": message["id"], "actor": message["actor"],
            "kind": message["kind"], "source_key": message["source_key"], "source_record": message["source_record"]})
    for reply in plan["replies"]:
        from .spirit.dialogue import association
        binding = next((row for row in bindings if row["run_id"] == reply["run_id"]), None)
        result = association(service, reply["run_id"]) if binding else None
        if binding and binding.get("branch"):
            result["branch_id"] = binding["branch"]["id"]
        service.db.execute("""INSERT INTO research_replies
            (message_id,session_id,state,run_id,input_id,result,created_at)
            VALUES(:message,:session,:state,:run,:input,:result,:created)""",
            {"message": reply["message_id"], "session": session_id, "state": reply["state"],
             "run": reply["run_id"], "input": reply["input_id"], "result": encode(result) if result else None,
             "created": service.store.require("research_messages", reply["message_id"])["created_at"]})
    revision = service.store.require("research_sessions", session_id)["goal_revision"]
    for decision in plan["decisions"]:
        service.db.execute("""INSERT INTO research_decisions
            (id,session_id,actor,step_id,run_id,tool_call_id,question,options,goal_revision,status,created_at)
            VALUES(:id,:session,:actor,:step,:run,:call,:question,:options,:revision,:status,:created)""",
            {"id": decision["id"], "session": session_id, "actor": decision["actor"],
             "step": decision.get("step_id"), "run": decision.get("run_id"), "call": decision.get("tool_call_id"),
             "question": decision["question"], "options": encode(decision["options"]),
             "revision": revision, "status": decision["status"], "created": decision["created_at"]})
    for delivery in plan["deliveries"]:
        source_id = delivery.get("source_run_id")
        observations = {"legacy_delivery": deepcopy(delivery)}
        if source_id:
            snapshot = native[source_id]
            observations.update(run_id=source_id, result=snapshot.get("result"))
        service._deliver_message(delivery["message_id"], source_run_id=source_id, observations=observations)
