"""Instruction versions consumed by Main contexts, products and Spirit."""
from copy import deepcopy

from .context.compiler import text_message
from .core import instructions
from .core.store import encode
from .spirit.communication import SESSION_TOOL, tool_result


HUMAN_FIELDS = {"source_message_id", "decision_id"}
LOOP_FIELDS = {"mode", "stage", "task", "delivery_task", "loop_max_steps", *HUMAN_FIELDS}
SESSION_OPERATIONS = {
    "read": {"fields": {"view", "before", "limit"},
        "description": "Read the goal, budget and latest human messages; before/limit page earlier messages. view=models includes saved model choices and accounts."},
    "start_loop": {"fields": LOOP_FIELDS,
        "description": "Schedule the agreed research or delivery from an independent dialogue. Use the applied human instruction, or cite source_message_id or decision_id. Supply task for this Loop's specific objective and proposed approach; delivery_task records a subsequent deliverable already requested by the human. Clear requests need no repeated confirmation.",
        "properties": {"loop_max_steps": {"description": "For a new Loop: an explicitly requested Step limit; null uses the remaining Session allowance."}}},
    "continue_research": {"fields": LOOP_FIELDS,
        "description": "Continue existing work using the human instruction or answered decision. With no active Loop, use the same new-work arguments as start_loop; otherwise retain its task and stage.",
        "properties": {"loop_max_steps": {"description": "For a new Loop: an explicitly requested Step limit; null uses the remaining Session allowance."}}},
    "revise_goal": {"fields": {"goal", "reason", "expected_revision", *HUMAN_FIELDS},
        "required": {"goal", "reason", "expected_revision"},
        "description": "Apply a human correction using the complete goal, reason, expected_revision from read.goal_revision and the original source_message_id or answered decision_id. Preserve requirements the human has not changed."},
    "revise_mode": {"fields": {"mode", "reason", "expected_revision", *HUMAN_FIELDS},
        "required": {"mode", "reason", "expected_revision"},
        "description": "Apply a human-selected discovery/coding/writing mode to future Steps. Use expected_revision from read.mode_selection and the original source_message_id or answered decision_id."},
    "configure_models": {"fields": {"target", "model", "fallback_models", "mode", "expected_revision", "apply_to_waiting", *HUMAN_FIELDS},
        "required": {"target", "model", "expected_revision"},
        "description": "Apply the human's model choice to target using its revision from read(view=models). Optional mode selects an Agent1–Agent4 mode override; model=null restores inheritance. Use credential references and preserve provider options. apply_to_waiting=false selects future Runs only; otherwise current work switches at the next model request. Cite source_message_id or answered decision_id.",
        "properties": {"target": {"enum": SESSION_TOOL["input_schema"]["properties"]["target"]["enum"],
                                  "description": "Model role to configure."}}},
    "update_budget": {"fields": {"max_steps", "max_total_tokens", "loop_max_steps", "run_max_turns", *HUMAN_FIELDS},
        "description": "Apply explicitly requested absolute limits using source_message_id or answered decision_id. Omitted limits stay unchanged; null removes the selected cap. This does not start work or resume a pause.",
        "properties": {"loop_max_steps": {"description": "Absolute current Loop Step limit; null removes this limit."}}},
    "wait_for": {"fields": {"condition"}, "required": {"condition"},
        "description": "Wait until all selected Step, Run, task, Loop status or time conditions hold. New human input returns control; no model calls are made to poll."},
    "align_goal": {"fields": {"goal", "reason", "expected_revision"},
        "required": {"goal", "reason", "expected_revision"},
        "description": "Save the complete aligned working goal using reason and expected_revision from read.goal_revision. Preserve the human's scope, constraints and unresolved obligations; use revise_goal for human-directed scope changes."},
    "read_instructions": {"fields": {"target"},
        "description": "Read Session-specific research guidance for core or spirit; omit target to read both.",
        "properties": {"target": {"enum": list(instructions.TARGETS), "description": "Guidance for core or spirit."}}},
    "revise_instructions": {"fields": {"target", "content", "expected_revision", "reason"},
        "required": {"target", "content", "expected_revision", "reason"},
        "description": "Replace the selected guidance with complete content after reading its current revision. Preserve useful methods and conditions. Updates reach matching Mains and trace/Session.md or trace/Spirit.md.",
        "properties": {"target": {"enum": list(instructions.TARGETS), "description": "Guidance for core or spirit."}}},
}


def main_tools(tools, actor, *, kind=None):
    from .core.tool_catalog import main_tools as research_tools
    from .tool_projection import project
    catalog = research_tools(tools)
    session = deepcopy(SESSION_TOOL)
    properties = session["input_schema"]["properties"]
    if actor == "SessionSpirit":
        properties["action"]["enum"] += ["align_goal", "read_instructions", "revise_instructions"]
        properties["content"] = {"type": "string"}
    allowed = properties["action"]["enum"]
    if actor != "SessionSpirit" and kind in (None, "core"):
        allowed = [action for action in allowed if action not in {"start_loop", "continue_research"}]
    session = project(session, SESSION_OPERATIONS, allowed, description="Read or update the current research Session.")
    action_schema = session["input_schema"]["properties"]["action"]
    action_schema["description"] = "Required fields by action: " + "; ".join(
        action + ": " + ", ".join(sorted(SESSION_OPERATIONS[action]["required"]))
        for action in action_schema["enum"] if SESSION_OPERATIONS[action].get("required")
    ) + "."
    return [session if tool["name"] == "session" else tool for tool in catalog]


def read(service, session_id, *, target=None, revision=None):
    if target is not None:
        return instructions.read(service, session_id, target=target, revision=revision)
    if revision is not None:
        raise ValueError("Select core or spirit to read an exact instruction revision")
    return {"session_id": session_id, **{target: instructions.read(service, session_id, target=target)
                                      for target in instructions.TARGETS}}


def revise(service, session_id, *, target, content, expected_revision, reason, source,
           command_id, source_run_id=None, synchronize=True):
    saved = service.store.replay(command_id, "revise_instructions", {
        "session_id": session_id, "target": target, "content": content,
        "expected_revision": expected_revision, "reason": reason, "source": source})
    if saved is not None:
        return saved
    if synchronize:
        from .instruction_files import refresh
        refresh(service, session_id, target=target)

    def deliver(record):
        from .instruction_files import enqueue
        enqueue(service, record)
        for run in service.store.all("""SELECT id,actor FROM research_runs WHERE session_id=:session
                AND kind IN ('core','spirit','dialogue','branch')
                AND status NOT IN ('completed','failed','cancelled')""", {"session": session_id}):
            selected = "spirit" if run["actor"] == "SessionSpirit" else "core"
            if selected != target or run["id"] == source_run_id:
                continue
            identifier = f"instructions:{session_id}:{target}:{record['revision']}:{run['id']}"
            message = text_message(identifier, "user",
                "Updated Session-specific research instructions. This version supersedes the previous "
                f"{target} guidance; it does not revise the research goal, budget, or completed work.\n"
                + encode(record))
            service.store.enqueue(session_id, run["id"], "input", message, identifier)

    return instructions.revise(service, session_id, target=target, content=content,
        expected_revision=expected_revision, reason=reason, source=source,
        command_id=command_id, on_update=deliver)


def tool(service, session_id, arguments, *, actor, run_id, tool_call_id):
    if actor != "SessionSpirit":
        raise ValueError("SessionSpirit maintains Session research instructions")
    if arguments["action"] == "read_instructions":
        from .instruction_files import refresh
        files = refresh(service, session_id, target=arguments.get("target"))
        result = read(service, session_id, target=arguments.get("target"))
        result = {**result, "files": files}
    else:
        result = revise(service, session_id, target=arguments["target"], content=arguments["content"],
            expected_revision=arguments["expected_revision"], reason=arguments["reason"],
            source={"kind": "spirit", "run_id": run_id, "tool_call_id": tool_call_id},
            command_id=f"instruction-tool:{run_id}:{tool_call_id}", source_run_id=run_id)
    return {"status": "completed", "result": tool_result(tool_call_id, result)}


def import_guidance(service, session_id, documents, command_id):
    for target, document in documents.items():
        if instructions.read(service, session_id, target=target)["revision"]:
            continue
        revise(service, session_id, target=target, content=document["content"], expected_revision=0,
            reason="Import the saved v08 Session-specific guidance",
            source={"kind": "qiushi-v08", "path": document["path"]},
            command_id=f"{command_id}:instructions:{target}")
