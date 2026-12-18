"""Complete an authored Step record through its existing continuation path."""
from copy import deepcopy
import json

from aros_research.context.compiler import text_message
from aros_research.context.meta_trace import MetaTraceFieldsError, handoff_instructions, is_meta_trace, output_object, parse_meta_trace, result_text
from .store import encode

# Preserve v08's bounded closure allowance; the Session budget still applies.
MAX_CLOSURE_ATTEMPTS = 2


def _repair(error, run, checkpoint):
    if not isinstance(error, MetaTraceFieldsError) or not error.fields:
        return None
    record = error.record
    if (not is_meta_trace(record) and not isinstance(record.get("Research-Relay"), dict)
            and not (isinstance(record.get("Deep-Reasoning"), str) and record["Deep-Reasoning"].strip())):
        return None
    return {"source_run_id": run["id"], "source_revision": run["revision"],
            "record": deepcopy(record), "fields": deepcopy(error.fields),
            "goal_revision": checkpoint["goal_revision"], "active": True}


def _replacement(record, correction, fields):
    allowed = {tuple(path) for path in fields}
    supplied = set()
    result = deepcopy(record)

    def apply(target, incoming, path=()):
        for key, value in incoming.items():
            field = (*path, key)
            if field in allowed:
                target[key] = deepcopy(value)
                supplied.add(field)
            elif any(candidate[:len(field)] == field for candidate in allowed):
                if not isinstance(value, dict) or not isinstance(target.get(key), dict):
                    raise ValueError("Format correction requires the named nested fields: " + ".".join(field))
                apply(target[key], value, field)
            elif key not in target or encode(target[key]) != encode(value):
                raise ValueError("Format correction cannot change retained field: " + ".".join(field))

    apply(result, correction)
    missing = allowed - supplied
    if missing:
        raise ValueError("Format correction requires fields: " + ", ".join(".".join(path) for path in sorted(missing)))
    return result


def read_record(service, step, run, text):
    checkpoint = json.loads(step["checkpoint"])
    repair = checkpoint.get("meta_trace_repair")
    if repair and repair.get("active") and repair.get("continuation_run_id") == run["id"]:
        known = set(repair["message_ids"])
        newer = [message for message in (run["snapshot"] or {}).get("messages", [])
                 if message["message_id"] not in known and message["role"] in {"user", "tool"}
                 and message.get("provider_extensions", {}).get("aros", {}).get("observation")
                 not in {"run_finalization", "output_continuation"}]
        current_goal = service.store.require("research_sessions", run["session_id"])["goal_revision"]
        new_direction = current_goal != repair["goal_revision"] or any(message["role"] == "user" for message in newer)
        if not new_direction:
            correction = output_object(text, require_unique_keys=True)
            try:
                candidate = _replacement(repair["record"], correction, repair["fields"])
            except ValueError:
                if not newer or not is_meta_trace(correction):
                    raise
            else:
                candidate.pop("_meta_trace_syntax_normalization", None)
                candidate.pop("_meta_trace_field_normalization", None)
                return parse_meta_trace(json.dumps(candidate), step_id=step["ordinal"], actor=step["role"])
        repair.update(active=False, new_input_ids=[message["message_id"] for message in newer],
                      updated_goal_revision=current_goal)
        service.db.execute("UPDATE research_steps SET checkpoint=:checkpoint WHERE id=:step",
            {"checkpoint": encode(checkpoint), "step": step["id"]})
    return parse_meta_trace(text, step_id=step["ordinal"], actor=step["role"])


def schedule(service, step, run, error):
    checkpoint = json.loads(service.store.require("research_steps", step["id"])["checkpoint"])
    repair = checkpoint.get("meta_trace_repair")
    if not repair or not repair.get("active"):
        selected = _repair(error, run, checkpoint)
        if selected:
            checkpoint["meta_trace_repair"] = selected
    attempts = checkpoint.setdefault("meta_trace_recovery", [])
    attempt = {"source_run_id": run["id"], "source_revision": run["revision"],
               "error": str(error), "result_assets": deepcopy((run["snapshot"].get("result") or {}).get("assets", []))}
    checkpoint["meta_trace_failure"] = attempt
    if len(attempts) >= MAX_CLOSURE_ATTEMPTS:
        service.db.execute("UPDATE research_steps SET checkpoint=:checkpoint WHERE id=:step",
            {"checkpoint": encode(checkpoint), "step": step["id"]})
        return False
    attempts.append(attempt)
    service.db.execute("""UPDATE research_steps SET status='continuation_ready',
        checkpoint=:checkpoint,error=:error WHERE id=:step""",
        {"checkpoint": encode(checkpoint), "error": str(error), "step": step["id"]})
    service.store.event(run["session_id"], "meta_trace_continuation_requested",
        {"step_id": step["id"], "attempt": len(attempts), **attempt})
    return True


def guidance(checkpoint, run, step, *, new_inputs=False):
    source_run_id = run["id"]
    attempts = checkpoint.get("meta_trace_recovery", [])
    failure = checkpoint.get("meta_trace_failure") or (attempts[-1] if attempts else None)
    if not failure or failure["source_run_id"] != source_run_id:
        if run["status"] != "completed":
            return None
        # Older checkpoints may lack the last failure. Re-read the exact saved
        # response, without confusing a new human goal with a format error.
        try:
            parse_meta_trace(result_text(run["snapshot"] or {}), step_id=step["ordinal"], actor=step["role"])
        except ValueError as error:
            failure = {"source_run_id": source_run_id, "source_revision": run["revision"], "error": str(error)}
        else:
            return None
    repair = checkpoint.get("meta_trace_repair")
    if repair and repair.get("active"):
        if new_inputs:
            repair.update(active=False, new_inputs_before_continuation=True)
        else:
            return text_message(f"meta-trace-continuation:{source_run_id}", "user",
                "Correct only the named invalid or missing fields of the saved Meta-Trace. "
                "Its other authored fields are retained from the original Run and must not be rewritten. "
                "Return one JSON object containing the replacement fields, using their existing nesting. "
                "The application will apply these replacements to the saved record before validation. "
                "Do not repeat completed tools for a format correction. If new human input or new research "
                "observations change the substance, return a complete Meta-Trace reflecting them instead; "
                "the new inputs and original source remain retained.\n"
                + json.dumps({"source_run_id": repair["source_run_id"], "source_revision": repair["source_revision"],
                              "fields": repair["fields"]})
                + "\nOutput correction needed:\n" + failure["error"])
    return text_message(f"meta-trace-continuation:{source_run_id}", "user",
        "The saved response did not form a complete Meta-Trace. Continue this SAME research Step "
        "from its original messages, tool results and files. Correct all reported format errors "
        "in the complete authored record, preserving its substantive research content. "
        "Use tools only if missing research information is needed for this Step's handoff; "
        "format correction alone does not require repeating completed operations or starting "
        "new research. The original role, phase, goal and shared allowance remain in effect.\n"
        + handoff_instructions() + "\nOutput correction needed:\n" + failure["error"])


def recovered_assets(checkpoint):
    return [asset for attempt in checkpoint.get("meta_trace_recovery", [])
            for asset in attempt.get("result_assets", [])]
