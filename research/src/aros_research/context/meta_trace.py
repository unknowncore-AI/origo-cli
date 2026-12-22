"""Structured research output, retaining the complete authored Meta-Trace.

Adapted from v08 f54993cb core/meta_trace_parser.py. This parser neither makes
model calls nor infers authorization or scientific completion from prose.
"""
from __future__ import annotations

from copy import deepcopy
import json

ROLES = ("Agent1", "Agent2", "Agent3", "Agent4")
PHASES = ("Explore", "Execute", "Express")
MODES = ("discovery", "coding", "writing")
STATES = ("Continue", "Wait", "End")
LEGACY_STATES = ("Plan", "Process", "Verify", "Repair", "Reflect", "Evaluate", "Review", "End")
STATE_ALIASES = {"Verif": "Verify", "Before-the-End": "End", "Make-Sure-End": "End"}


class MetaTraceFieldsError(ValueError):
    def __init__(self, errors, record, fields):
        super().__init__("\n".join(errors))
        self.record, self.fields = record, fields


def _unique_object(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise ValueError(f"Duplicate research JSON field: {key}")
        result[key] = value
    return result


def is_meta_trace(record) -> bool:
    """Recognize current and saved historical research records without rewriting them."""
    return isinstance(record, dict) and (
        ("Deep-Reasoning" in record and isinstance(record.get("Research-Relay"), dict))
        or record.get("Method") == "Meta-Trace")


def research_relay(record) -> dict:
    """Read the authored relay from either contract; execution identity lives on the Step."""
    if not isinstance(record, dict):
        return {}
    relay = record.get("Research-Relay", record.get("Cell-Relay"))
    return relay if isinstance(relay, dict) else {}


def relay_state(record) -> str | None:
    state = research_relay(record).get("state")
    if isinstance(state, str):
        state = STATE_ALIASES.get(state.strip(), state.strip())
    if state in STATES:
        return state
    return "Continue" if state in LEGACY_STATES else None


def handoff_instructions() -> str:
    """The accepted output contract, also supplied to frozen-context continuations."""
    return (
        'Return one JSON object with a nonempty "Deep-Reasoning" string and a '
        '"Research-Relay" object. This is the Meta-Trace of the current Step. '
        "Write research fields in English by default; preserve original quotations and "
        "language-dependent material and follow explicit language requirements. "
        "Deep-Reasoning develops the research argument, conditions, methods, results and "
        "corrections. Research-Relay requires nonempty tx_task (a brief contribution and "
        "result references) and rx_task (the next unresolved responsibility and information "
        "needed to begin). State each finding once, without retelling the argument in the relay "
        "or copying the supplied history. Preserve substantive reasoning, not an activity log.\n"
        f"Research-Relay.state must be one of: {', '.join(STATES)}.\n"
        "Continue means useful work remains within the current research goal. Wait means a specific "
        "necessary input or result is missing and no related work can proceed independently; "
        "name that input and the continuation condition in rx_task. End proposes that this Loop's "
        "research responsibility is fulfilled; hand over the result without inventing more work. "
        "Any Core role can propose End. SessionSpirit reads the completed Step, decides the next "
        "role and phase, and applies continuation, waiting or completion. Do not include Method, "
        "Agent_Step, tx_agent, rx_agent or rx_stage: the system already knows this Step's identity. "
        "Technical context organization, pause, cancellation and exhausted resources do not "
        "mean research completion. If supplied, artifacts is a list of "
        'reference objects, such as {"path": "relative/path"} for a file. '
        "Preserve other substantive fields and references. Put any still-unpublished answer "
        "to the human in message, including an answer from a failed active call. "
        "A published_message_id confirms an earlier publication; then leave message empty "
        "or omitted unless there is new content. Write message in the person's requested language, for someone who "
        "set the goal and has not watched the work: the answer first, things called by what they "
        "are, with unfamiliar names explained when needed."
    )


def output_object(text: str, *, require_unique_keys=False) -> dict:
    """Accept a JSON object or an object embedded in a final Markdown response."""
    return _output_object(text, normalize_meta_trace=False, require_unique_keys=require_unique_keys)


def _field_after(text, index):
    tail = text[index + 1:].lstrip()
    if not tail.startswith(","):
        return False
    tail = tail[1:].lstrip()
    if not tail.startswith('"'):
        return False
    try:
        key, end = json.JSONDecoder().raw_decode(tail)
    except ValueError:
        return False
    return isinstance(key, str) and tail[end:].lstrip().startswith(":")


def _object_spans(text: str, *, joined_fields=False):
    """Keep nested objects, quoted JSON and Markdown inside strings as data."""
    start = None
    depth = 0
    in_string = escaped = False
    index = 0
    while index < len(text):
        char = text[index]
        if in_string:
            if escaped:
                escaped = False
            elif char == "\\":
                escaped = True
            elif char == '"':
                in_string = False
        elif text.startswith("```", index):
            if start is not None:
                end = index
                while end > start and text[end - 1].isspace():
                    end -= 1
                yield start, end
            start, depth = None, 0
            index += 3
            continue
        elif char == '"':
            in_string = True
        elif char == "{":
            if depth == 0:
                start = index
            depth += 1
        elif char == "}" and depth:
            if joined_fields and depth == 1 and _field_after(text, index):
                index += 1
                continue
            depth -= 1
            if depth == 0:
                yield start, index + 1
                start = None
        index += 1
    if start is not None:
        yield start, len(text.rstrip())


def _normalize_meta_trace(candidate: str):
    output, stack = [], []
    in_string = False
    quoted = index = 0
    removed = []
    while index < len(candidate):
        char = candidate[index]
        if in_string:
            if char == "\\":
                following = candidate[index + 1:index + 2]
                unicode_escape = (following == "u" and index + 5 < len(candidate)
                    and all(c in "0123456789abcdefABCDEF" for c in candidate[index + 2:index + 6]))
                if following and (following in '"\\/bfnrt' or unicode_escape):
                    output.append(candidate[index:index + 2])
                    index += 2
                    continue
                output.append("\\\\")
                quoted += 1
                index += 1
                continue
            if char == '"':
                in_string = False
        elif char == '"':
            in_string = True
        elif char in "{[":
            stack.append(char)
        elif char in "}]":
            if char == "}" and stack == ["{"] and _field_after(candidate, index):
                if removed:
                    return None
                removed.append(index)
                index += 1
                continue
            if not stack or stack.pop() != {"}": "{", "]": "["}[char]:
                return None
        output.append(char)
        index += 1
    if in_string or len(stack) > 2 or any(char != "{" for char in stack) or (removed and stack):
        return None
    appended = len(stack)
    if not appended and not quoted and not removed:
        return None
    try:
        record = json.loads("".join(output) + "}" * appended, object_pairs_hook=_unique_object)
    except json.JSONDecodeError:
        return None
    if not is_meta_trace(record):
        return None
    kind = ("json_surface_syntax_normalization" if sum(map(bool, (appended, quoted, removed))) > 1 else
            "premature_object_closure" if removed else
            "trailing_object_closure" if appended else "invalid_string_escape_quoting")
    info = {"kind": kind, "appended_closing_braces": appended, "quoted_invalid_backslashes": quoted}
    if removed:
        info["removed_closing_braces"] = removed
    return record, info


def _output_object(text: str, *, normalize_meta_trace: bool, require_unique_keys=False) -> dict:
    candidates = []
    syntax_error = None
    for start, end in _object_spans(text, joined_fields=normalize_meta_trace):
        source = text[start:end]
        normalization = None
        try:
            value = json.loads(source, object_pairs_hook=_unique_object if normalize_meta_trace or require_unique_keys else None)
        except json.JSONDecodeError as error:
            repaired = _normalize_meta_trace(source) if normalize_meta_trace else None
            if repaired is None:
                if syntax_error is None:
                    syntax_error = error
                continue
            value, normalization = repaired
            normalization.update(source_start=start, source_end=end)
            if "removed_closing_braces" in normalization:
                normalization["removed_closing_braces"] = [start + offset for offset in normalization["removed_closing_braces"]]
        if isinstance(value, dict):
            # This metadata describes our parser, never a model-authored claim.
            value.pop("_meta_trace_syntax_normalization", None)
            value.pop("_meta_trace_field_normalization", None)
            if normalization:
                value["_meta_trace_syntax_normalization"] = normalization
            candidates.append(value)
    recognized = [item for item in candidates if is_meta_trace(item) or item.get("Method") in
                  ("Research-Decision", "Spirit-Response", "Main-Response")]
    if len(recognized) > 1 or (require_unique_keys and len(candidates) > 1):
        raise ValueError("Multiple research output objects; retain the output for explicit repair")
    if recognized:
        return recognized[0]
    if len(candidates) == 1:
        return candidates[0]
    if syntax_error is not None:
        raise ValueError(f"Invalid research JSON: {syntax_error}") from syntax_error
    raise ValueError("A structured research result is required")


def parse_meta_trace(text: str, *, step_id: int, actor: str) -> dict:
    """Validate a complete authored record, optionally normalizing its syntax.

    A parser-owned ``_meta_trace_syntax_normalization`` appears only on repaired
    records. Its source_start/end are Python string offsets into the unchanged
    input text. The consumer can retain this with the native Run reference in
    its checkpoint, separately from scientific memory. Legacy state aliases and
    surrounding state whitespace use ``_meta_trace_field_normalization``.
    """
    record = deepcopy(_output_object(text, normalize_meta_trace=True))
    errors = []
    fields = []
    if not is_meta_trace(record):
        errors.append("Run output is not a final Meta-Trace")
        if "Cell-Relay" in record:
            fields.append(["Method"])
    reasoning = record.get("Deep-Reasoning")
    if not isinstance(reasoning, str) or not reasoning.strip():
        errors.append("Meta-Trace requires the complete authored Deep-Reasoning")
        fields.append(["Deep-Reasoning"])
    relay_name = "Cell-Relay" if "Cell-Relay" in record and "Research-Relay" not in record else "Research-Relay"
    relay = record.get(relay_name)
    if not isinstance(relay, dict):
        errors.append("Meta-Trace requires Research-Relay")
        fields.append([relay_name])
    else:
        original_state = relay.get("state")
        if isinstance(original_state, str):
            state = STATE_ALIASES.get(original_state.strip(), original_state.strip())
            if state != original_state:
                relay["state"] = state
                record["_meta_trace_field_normalization"] = {
                    "field": f"{relay_name}.state", "original": original_state, "value": state}
        for name in ("tx_task", "rx_task"):
            if not isinstance(relay.get(name), str) or not relay[name].strip():
                errors.append(f"{relay_name} requires {name}")
                fields.append([relay_name, name])
        choices = (("state", STATES),) if relay_name == "Research-Relay" else (
            ("state", LEGACY_STATES), ("rx_agent", ROLES), ("rx_stage", PHASES))
        for name, values in choices:
            if relay.get(name) not in values:
                value = relay.get(name)
                received = json.dumps(value) if not isinstance(value, (dict, list)) else type(value).__name__
                errors.append(f"{relay_name}.{name} must be one of: {', '.join(values)}; received {received}")
                fields.append([relay_name, name])
    if actor not in ROLES:
        raise ValueError("Only a Core Main can commit its research Step")
    artifacts = record.get("artifacts", [])
    if not isinstance(artifacts, list) or any(not isinstance(item, dict) for item in artifacts):
        errors.append('artifacts must be a list of reference objects, such as {"path": "relative/path"} for a file')
        fields.append(["artifacts"])
    if errors:
        raise MetaTraceFieldsError(errors, record, fields)
    # The actual Step and actor are execution facts, never model-authored IDs.
    if relay_name == "Cell-Relay":
        record["Agent_Step"] = step_id
        relay["Agent_Step"] = step_id
        relay["tx_agent"] = actor
    return record


def result_text(snapshot: dict) -> str:
    blocks = (snapshot.get("result") or {}).get("content", [])
    if not blocks:
        messages = snapshot.get("messages", [])
        blocks = next((m.get("content", []) for m in reversed(messages)
                       if m.get("role") == "assistant" and not m.get("tool_calls")), [])
    return "\n".join(block["text"] for block in blocks if block.get("type") == "text")


def result_source(run_id: str, snapshot: dict) -> dict:
    """Link a published answer to its native Run message when available."""
    content = (snapshot.get("result") or {}).get("content", [])
    message = next((m for m in reversed(snapshot.get("messages", []))
                    if m.get("role") == "assistant" and not m.get("tool_calls")), None)
    native_id = (message.get("message_id") if message and
                 (not content or message.get("content") == content) else None)
    return {"source_run_id": run_id, "source_message_id": native_id}
