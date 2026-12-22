"""Continue a Core Step's native history with its undelivered inputs."""
from copy import deepcopy
import json

from aros_research.context.compiler import conversation_message


def has_new_inputs(session, prior, checkpoint, messages):
    prior_ids = {message["message_id"] for message in (
        (prior["snapshot"] or {}).get("messages") or prior["spec"]["messages"])}
    return checkpoint["goal_revision"] != session["goal_revision"] or any(
        message["message_id"] not in prior_ids and message["role"] in {"user", "tool"}
        for message in messages)


def received_conversation_id(service, step, native, source_id):
    """Find the applied message, including a preserved ancestor's live delivery."""
    present = {message["message_id"] for message in native if message["role"] == "user"}
    if source_id in present:
        return source_id
    for run in service.store.all("""SELECT id FROM research_runs
        WHERE session_id=:session AND step_id=:step AND kind='core' ORDER BY created_at,id""",
        {"session": step["session_id"], "step": step["id"]}):
        candidate = f"{source_id}:{run['id']}"
        if candidate in present:
            return candidate
    return None


def messages(service, session, step, prior, checkpoint):
    native = deepcopy((prior["snapshot"] or {}).get("messages") or prior["spec"]["messages"])
    seen = {message["message_id"] for message in native}
    from aros_research.spirit.continuity import organized_inputs
    seen.update(organized_inputs(service, prior["id"], native))
    from aros_research.context.conversation import authored_goal_revision
    from aros_research.human_identity import attributed
    conversation = {row["id"]: attributed(row) for row in session["conversation"]}
    covered = seen.intersection(conversation)
    authored_goal = authored_goal_revision(checkpoint, conversation.values())
    if authored_goal:
        frozen_goal = next((row for row in checkpoint.get("messages", [])
                            if row["message_id"] == "context-goal"), None)
        retained_goal = next((row for row in native if row["message_id"] == "context-goal"), None)
        if frozen_goal is not None and retained_goal == frozen_goal:
            covered.add(authored_goal["id"])
    inputs = service.store.all("""SELECT o.run_id,o.command_id,o.payload,o.created_at,o.seq
        FROM research_outbox o JOIN research_runs r ON r.id=o.run_id
        WHERE r.session_id=:session AND r.step_id=:step AND r.kind='core'
        AND o.operation='input' AND o.state!='superseded' ORDER BY o.seq""",
        {"session": session["id"], "step": step["id"]})
    additions = []
    for item in inputs:
        message = json.loads(item["payload"])
        # Live deliveries have Run-scoped IDs. The outbox command binds them to
        # the original conversation without matching or rewriting their text.
        source_id = item["command_id"].removeprefix(f"input:{item['run_id']}:")
        source = conversation.get(source_id) or conversation.get(message["message_id"])
        if source and source.get("recipient") not in (None, step["role"]):
            continue
        if source:
            covered.add(source["id"])
        if message["message_id"] not in seen:
            additions.append((item["created_at"], item["seq"], message))
            seen.add(message["message_id"])

    # Only the memory frozen into this Step establishes coverage. A newer
    # publication that this Run has not read cannot suppress human inputs.
    memory = checkpoint.get("spirit_memory") or {}
    through = ((memory.get("source_cut") or {}).get("through_message", 0)
               if memory.get("through_event") is not None and memory.get("session_id") == session["id"] else 0)
    ancestors = {row["id"] for row in service.store.all("""SELECT id FROM research_runs
        WHERE session_id=:session AND step_id=:step AND kind='core'""",
        {"session": session["id"], "step": step["id"]})}
    for row in conversation.values():
        if row.get("recipient") not in (None, step["role"]) or row["seq"] <= through or row["id"] in covered:
            continue
        if row.get("source_run_id") in ancestors and row.get("source_message_id") in seen:
            continue
        additions.append((row["created_at"], row["seq"], conversation_message(row, tools=prior["spec"].get("tools"))))
        seen.add(row["id"])
    native.extend(message for _, _, message in sorted(additions, key=lambda item: item[:2]))
    from .decisions import withdrawn_inputs
    native.extend(message for message in withdrawn_inputs(service, ancestors) if message["message_id"] not in seen)
    return native
