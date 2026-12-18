"""One authored conversation and one human decision contract for all five Mains."""
from __future__ import annotations

import json

MAIN_ACTORS = ("Agent1", "Agent2", "Agent3", "Agent4", "SessionSpirit")


def tool_result(tool_call_id: str, value: dict) -> dict:
    return {"tool_call_id": tool_call_id,
            "content": [{"type": "text", "text": json.dumps(value, ensure_ascii=False, sort_keys=True)}],
            "is_error": False}


def validate_actor(actor: str, *, human=False):
    if actor not in MAIN_ACTORS and not (human and actor == "human"):
        raise ValueError("Actor must be human or one of the five Session Mains")


def final_decision_contract():
    """The existing decision result remains usable after tool admission closes."""
    return (
        'If a consequential human choice is still necessary, return one Research-Decision JSON '
        'instead of the normal closing record: {"Method":"Research-Decision",'
        '"question":"The specific choice and necessary context",'
        '"questions":[{"id":"choice","question":"The answerable question",'
        '"options":["A concrete option","Another concrete option"]}]}. '
        'Use the same grouped questions and option structure as active decision_request; '
        'flat options are also supported. Do not bury an unanswered choice in ordinary prose, '
        'message, understanding or a research handoff. The decision is saved for the human; '
        'their answer continues this same Step or Spirit responsibility without claiming completion '
        'or starting another Agent Loop. Return the normal closing record when no human choice '
        'is needed. Do not invent a question for routine work or merely because the Run is closing.'
    )


# Core imports the helpers above while loading these owner-defined schemas.
from aros_research.core.models import ACTORS as MODEL_ACTORS
from .awaiting import TOOL_DESCRIPTION, TOOL_PROPERTIES

MODEL_SCHEMA = {"type": "object", "required": ["base_url", "model"], "additionalProperties": False,
    "properties": {
        "provider": {"type": "string"}, "base_url": {"type": "string", "minLength": 1},
        "model": {"type": "string", "minLength": 1},
        "api_key_env": {"type": "string"}, "credential_ref": {"type": "string"},
        "temperature": {"type": "number"}, "max_output_tokens": {"type": "integer", "minimum": 1},
        "request_timeout_ms": {"type": "integer", "minimum": 1},
        "context_window": {"type": "integer", "minimum": 1},
        "capabilities": {"type": "object", "description": "Optional declared ModelCapabilities: tool_use, input_modalities, max_output_tokens (supported ceiling), reasoning, reasoning_disable and native reasoning_efforts. Omitted values mean unknown. Actual request controls stay in extra_body."},
        "extra_body": {"type": "object"}, "provider_options": {"type": "object"},
    }}

ACTIVE_TOOL = {
    "name": "active",
    "description": (
        "Communicate directly with the human in this Session. communication publishes immediately "
        "and returns published_message_id without waiting for a reply. Use it for answers, findings "
        "and optional feedback when agreed work can proceed under established assumptions. "
        "decision_request persistently waits for the human's "
        "reply in the same Run, including inside a Core Step, without ending the Step. "
        "Use it when the next work requires a human choice or missing input; explain what depends "
        "on the answer. Ask about an unknown that changes the work or requested result; use existing answers and resolve ordinary methods yourself. "
        "This action blocks even if the message says feedback is optional. "
        "A communication message does not record a human decision."
    ),
    "input_schema": {
        "type": "object",
        "properties": {
            "mode": {"type": "string", "enum": ["communication", "decision_request"]},
            "message": {"type": "string", "minLength": 1, "description": (
                "For communication, the complete human-facing content. For grouped decision questions, "
                "only the context needed to answer them; "
                "with flat options, the question itself.")},
            "options": {"type": "array", "items": {"type": "string"},
                        "description": "Suggested answers to a single question in message."},
            "questions": {"type": "array", "minItems": 1,
                "description": "Related questions submitted together; the human can select suggestions or write a free answer for each.",
                "items": {
                "type": "object", "required": ["id", "question", "options"], "additionalProperties": False,
                "properties": {
                    "id": {"type": "string", "minLength": 1, "description": "Distinct identifier for this question."},
                    "question": {"type": "string", "minLength": 1},
                    "multiple": {"type": "boolean", "default": False,
                                 "description": "Allow several suggested choices for this question."},
                    "options": {"type": "array", "items": {"anyOf": [
                        {"type": "string", "minLength": 1},
                        {"type": "object", "required": ["label"], "additionalProperties": False,
                         "properties": {
                             "label": {"type": "string", "minLength": 1},
                             "description": {"type": "string"},
                             "value": {"type": "string", "minLength": 1},
                             "recommended": {"type": "boolean",
                                             "description": "Marks a suggestion, never a default human answer."},
                         }},
                    ]}},
                },
            }},
        },
        "required": ["mode", "message"],
        "additionalProperties": False,
    },
}

SESSION_TOOL = {
    "name": "session",
    "description": (
        "Read the current Session or carry out a human-directed start, continuation, goal or configuration change. "
        "From an independent Main dialogue, start_loop schedules the aligned Core Agent Loop and "
        "continue_research continues existing work. An active announcement or final response does not schedule it. "
        "read returns current limits, shared usage and the latest human messages; use before/limit for earlier messages. "
        "read(view=models) also returns model choices and saved accounts. "
        "Start and continuation use this Run's applied human input when available. "
        "Supply source_message_id when referring to another human instruction that requests the action, "
        "or decision_id for the relevant answered human decision. Discussion is not approval. "
        "The original human goal opens preparation and may itself request action. Discuss the current "
        "goal and plan when clarification is useful; a clear human request to carry out the work is sufficient. "
        "Cite that instruction or answered decision, without another confirmation for the same request. "
        "stage selects research or delivery for a NEW Loop only. "
        "An earlier Loop's instruction cannot start an unrequested new objective. "
        "task states that Loop's working objective and plan; it defaults to the current goal without replacing the Session goal. "
        "Preserve human requirements and distinguish your revisable planning estimates from them. "
        "When the human's request includes a subsequent deliverable, record that requested result in delivery_task "
        "while starting research. Research completion then schedules that delivery once; do not ask again merely "
        "to cross the internal stage boundary. Do not add unrequested deliverables or expanded research. "
        "When omitted, a completed research Loop under the same goal hands off to delivery; otherwise "
        "the next Loop is research. Without an agreed delivery_task, completion does not start another Loop. "
        "Four or five Steps per stage, roughly ten across research and delivery, are revisable planning estimates, "
        "not default hard limits or spending targets. Arrange meaningful work and finish earlier when possible. "
        "Do not ask the human to configure Step or Loop counts. loop_max_steps is only an explicitly requested hard limit. "
        "Without that basis a start/continuation asks the human persistently. "
        "All five Mains can use revise_goal for an explicit human correction: supply the complete "
        "updated goal, reason, and expected_revision from read.goal_revision. Preserve requirements the human "
        "has not changed. Research proposals and method choices do not themselves authorize a "
        "goal revision; discuss them through active. A revision keeps the original goal and budget. "
        "revise_mode applies a human-selected discovery/coding/writing mode to the next NEW Step. "
        "Use expected_revision from read.mode_selection; current Steps and their continuations "
        "keep their original mode. Mode selection does not revise the goal or start another Agent Loop. "
        "configure_models targets the same model roles as the human API, including default and support roles; "
        "read(view=models).model_selection.roles[target].revision supplies expected_revision. Set model=null to restore role "
        "inheritance; only default requires an explicit model. For Agent1–Agent4, optional mode selects a discovery/coding/writing "
        "override: use model_selection.modes[mode][target].revision, or 0 when absent. model=null restores that role's "
        "general choice. Mode overrides follow each Step's saved mode, including technical continuation; they do not "
        "change Spirit or support-role models. Omit mode to change the general role choice. "
        "Knowledge handles image reading with its selected model. Spirit working-memory tasks use SessionSpirit's model. "
        "Model/fallback configurations "
        "use credential references, never key values. apply_to_waiting defaults to true and also schedules "
        "active Runs to switch at their next model-request boundary without interrupting an admitted request; "
        "false changes future Runs only. Default changes preserve explicit role overrides. updated_runs lists "
        "queued commands; applications distinguishes queued, pending and observed applied configurations. "
        "read.available_models lists saved Host accounts and configured credential status; model_selected=false "
        "requires choosing an actual model before use. This is "
        "not online model availability; it never probes providers. Preserve extra_body and provider_options "
        "when changing other settings, including native reasoning parameters and cloud route options. "
        "update_budget sets only explicitly requested absolute max_steps, max_total_tokens, loop_max_steps "
        "or run_max_turns. Omitted limits stay unchanged; null removes only the selected cap "
        "when the human explicitly requests it. Unknown usage is not spare allowance and never authorizes "
        "an increase. Model/budget changes need the cited human instruction or answered decision, without "
        "another approval; they do not start an Agent Loop or resume a human pause."
        + TOOL_DESCRIPTION
    ),
    "input_schema": {"type": "object", "properties": {
        "action": {"type": "string", "enum": ["read", "start_loop", "continue_research", "revise_goal", "revise_mode", "configure_models", "update_budget", "wait_for"]},
        "source_message_id": {"type": "string"}, "decision_id": {"type": "string"},
        "task": {"type": "string", "minLength": 1,
                 "description": "This Loop's objective, useful starting approach and unresolved work within the human's requirements. Supply it when these differ from the saved goal; your methods and estimates remain revisable."},
        "delivery_task": {"type": "string", "minLength": 1,
                          "description": "Delivery already requested by the human, with estimates distinguished from requirements. Omit when no subsequent delivery is requested."},
        "view": {"type": "string", "enum": ["research", "models"], "default": "research"},
        "before": {"type": "integer", "minimum": 1, "description": "Read human messages before this sequence."},
        "limit": {"type": "integer", "minimum": 1, "maximum": 50, "default": 10},
        "stage": {"type": "string", "enum": ["research", "delivery"],
                  "description": "The aligned responsibility of a new Agent Loop; omit to continue the saved research-to-delivery handoff."},
        "mode": {"type": "string", "enum": ["discovery", "coding", "writing"]},
        "goal": {"type": "string", "minLength": 1,
                 "description": "Complete Session goal in the person's terms: their question or desired result and agreed requirements. Preserve explicitly requested methods, materials, scope and output; put your own proposed methods and estimates in task. Do not invent an application, deliverable or expected finding."},
        "reason": {"type": "string", "minLength": 1},
        "expected_revision": {"type": "integer", "minimum": 0},
        "target": {"type": "string", "enum": sorted(MODEL_ACTORS)},
        "model": {"anyOf": [MODEL_SCHEMA, {"type": "null"}]},
        "fallback_models": {"type": "array", "items": MODEL_SCHEMA},
        "apply_to_waiting": {"type": "boolean", "default": True},
        "max_steps": {"type": ["integer", "null"], "minimum": 1,
                      "description": "Absolute Session Step limit; null explicitly removes this limit."},
        "max_total_tokens": {"type": ["integer", "null"], "minimum": 1},
        "loop_max_steps": {"type": ["integer", "null"], "minimum": 1,
                            "description": "For start_loop, the agreed new Loop Step limit; otherwise the current Loop limit. Null uses the remaining Session allowance for a new Loop, or removes the current Loop cap."},
        "run_max_turns": {"type": ["integer", "null"], "minimum": 1,
                          "description": "Absolute active Run Turn limit; null explicitly removes this limit."},
        **TOOL_PROPERTIES,
    }, "required": ["action"], "additionalProperties": False},
}
