"""Let the same Main correct invalid response syntax from its retained work."""
from copy import deepcopy
import json

from aros_research.context.compiler import branch_prefix, digest, text_message
from aros_research.context.meta_trace import result_text
from aros_research.core.store import encode
from .boundary import MAX_PROTOCOL_CORRECTIONS
from .finalization import response_contract


def response_marker(text):
    """Read an explicit leading object's Method, without repairing any JSON.

    Natural prose, quoted examples and objects whose Method cannot be parsed
    remain ordinary output. The caller must first establish full parse failure.
    """
    text = text.strip()
    if text.startswith("```"):
        opening, separator, body = text.partition("\n")
        if not separator or opening.strip() not in {"```", "```json"}:
            return None
        text = body.lstrip()
    if not text.startswith("{"):
        return None
    decoder, index = json.JSONDecoder(), 1
    try:
        while index < len(text):
            index += len(text[index:]) - len(text[index:].lstrip())
            key, index = decoder.raw_decode(text, index)
            if not isinstance(key, str):
                return None
            index += len(text[index:]) - len(text[index:].lstrip())
            if text[index:index + 1] != ":":
                return None
            index += 1
            index += len(text[index:]) - len(text[index:].lstrip())
            value, index = decoder.raw_decode(text, index)
            if key == "Method":
                return value if isinstance(value, str) and value in {"Spirit-Response", "Main-Response"} else None
            index += len(text[index:]) - len(text[index:].lstrip())
            if text[index:index + 1] != ",":
                return None
            index += 1
    except ValueError:
        return None
    return None


def recovery_sources(service, run):
    """Resolve the recorded Spirit correction chain, not ordinary parent history."""
    if run["actor"] != "SessionSpirit" or run["kind"] not in {"spirit", "branch"}:
        return []
    if run["parent_run_id"] is None:
        return []
    saved = service.store.one("SELECT checkpoint FROM research_run_contexts WHERE run_id=:run", {"run": run["id"]})
    attempts = json.loads(saved["checkpoint"]).get("response_recovery", []) if saved else []
    if not attempts:
        return []
    ids = {"source_" + str(index): attempt["run_id"] for index, attempt in enumerate(attempts)}
    names = ",".join(":" + name for name in ids)
    sources = {row["id"]: row for row in service.store.all(f"""SELECT id,session_id,step_id,actor,kind,parent_run_id
        FROM research_runs WHERE id IN ({names}) AND session_id=:session AND actor=:actor AND kind=:kind""",
        {**ids, "session": run["session_id"], "actor": run["actor"], "kind": run["kind"]})}
    parent = run["parent_run_id"]
    for ident in reversed(list(ids.values())):
        if parent != ident or ident not in sources:
            return []
        parent = sources[ident]["parent_run_id"]
    return [sources[ident] for ident in ids.values()]


def publications(service, run, *, include_recovery=False):
    from .publication import _published
    sources = [*recovery_sources(service, run), run] if include_recovery else [run]
    published = []
    for source in sources:
        own = service.store.all("""SELECT id FROM research_messages WHERE source_run_id=:run
            AND actor=:actor AND kind='communication' AND source_tool_call_id IS NOT NULL ORDER BY seq""",
            {"run": source["id"], "actor": source["actor"]})
        if not own:
            prefix = "active:" + source["id"] + ":"
            for receipt in service.store.all("SELECT id,result FROM research_commands WHERE operation='message' AND id LIKE :prefix",
                                              {"prefix": prefix + "%"}):
                if receipt["id"].startswith(prefix):
                    message = _published(service, source, json.loads(receipt["result"]).get("id"))
                    if message:
                        own.append(message)
        published.extend(own)
    return published


def recover(service, run, error):
    """Return a disposition; False preserves paused/budget-waiting ownership.

    Terminal reviews use boundary's existing correction chain instead. This
    path continues ordinary Main work and never judges Loop completion.
    """
    from aros_research.core.dispatch import prepare_run
    from .publication import _deliver_spirit

    event = "spirit_response_" if run["kind"] == "spirit" else "dialogue_response_"
    formal_spirit = (run["actor"] == "SessionSpirit"
                     and response_marker(result_text(run["snapshot"])) == "Spirit-Response")
    published = publications(service, run, include_recovery=formal_spirit)
    if published and not formal_spirit:
        for message in published:
            _deliver_spirit(service, run, message["id"], reuse=True)
        service.store.event(run["session_id"], event + "publication_retained",
            {"run_id": run["id"], "message_ids": [row["id"] for row in published], "error": str(error)})
        return "published"
    state = service.store.require("research_sessions", run["session_id"])
    if state["cancelled"]:
        return "cancelled"
    if state["paused"] or service._pending_decisions(run["session_id"]):
        return False
    saved = service.store.one("SELECT checkpoint FROM research_run_contexts WHERE run_id=:run", {"run": run["id"]})
    checkpoint = json.loads(saved["checkpoint"]) if saved else {}
    attempts = checkpoint.get("response_recovery", [])
    failure = {"run_id": run["id"], "revision": run["revision"], "error": str(error)}
    if len(attempts) >= MAX_PROTOCOL_CORRECTIONS:
        service.db.execute("UPDATE research_replies SET state='needs_attention' WHERE run_id=:run AND state='awaiting'",
                           {"run": run["id"]})
        service.store.event(run["session_id"], event + "needs_attention", failure)
        return "failed"

    session = service.context_state(run["session_id"])
    if session["max_total_tokens"] is not None and session["usage"]["known_total_tokens"] >= session["max_total_tokens"]:
        return False

    snapshot = run["snapshot"]
    messages, boundary = branch_prefix(snapshot)
    from .continuity import append_human_inputs, organized_inputs
    organized = organized_inputs(service, run["id"], messages)
    _pending_inputs(service, run, messages, attempts, organized=organized)
    append_human_inputs(service, session, run["id"], messages, actor=run["actor"], organized=organized)
    retained = ("\nAlready published messages from this same Spirit correction chain: "
        + encode([message["id"] for message in published])
        + ". Only these retained IDs may be reused across this correction's parent Runs; "
        "use published_message_id with an empty message when no new human-facing communication is needed. "
        "Still return the complete authored Spirit-Response fields.") if published else ""
    messages.append(text_message("response-correction:" + run["id"], "user",
        "Your saved response could not be parsed as the structured answer it declares. "
        "Correct its JSON syntax using the original response and actual observations above; "
        "preserve the substantive answer, understanding, conditions and artifact references. "
        f"This is a protocol correction of the SAME {run['actor']} work, not a new research task. "
        "Do not repeat completed tools to reconstruct their saved results. "
        "The invalid response remains in the original Run trace and has not been published to the human. "
        + response_contract(run["actor"]) + retained + "\nResponse format error: " + str(error)))
    session = {**session, "tools": deepcopy(snapshot["spec"].get("tools", []))}
    if run["kind"] == "branch":
        session["model"] = deepcopy(snapshot["spec"]["model"])
    step = service.store.require("research_steps", run["step_id"]) if run["step_id"] else None
    child = prepare_run(service, session, actor=run["actor"], kind=run["kind"], messages=messages,
                        step=step, parent=run["id"], parent_spec=snapshot["spec"])
    checkpoint.update(response_recovery=[*attempts, failure], messages=deepcopy(messages),
                      content_sha256=digest(messages), response_source_prefix_length=boundary)
    checkpoint.setdefault("response_recovery_inherited_ids", [message["message_id"] for message in snapshot["spec"]["messages"]])
    service.store.save_run_context(child["id"], checkpoint)
    if run["kind"] == "branch":
        service.db.execute("UPDATE research_branches SET run_id=:child,status='running' WHERE run_id=:source",
                           {"child": child["id"], "source": run["id"]})
    # Preserve the original human input identity in the retained native prefix;
    # a formatting continuation is not a new reply generation or actor routing.
    visible = {message["message_id"] for message in messages}
    for reply in service.store.all("SELECT message_id,input_id,result FROM research_replies WHERE run_id=:run AND state='awaiting'",
                                   {"run": run["id"]}):
        result = json.loads(reply["result"] or "{}")
        result.update({name: child[name] for name in ("id", "session_id", "step_id", "actor", "kind", "parent_run_id", "status")})
        input_id = reply["input_id"] if reply["input_id"] in visible else (
            reply["message_id"] if reply["message_id"] in visible else reply["input_id"])
        service.db.execute("UPDATE research_replies SET run_id=:run,input_id=:input,result=:result WHERE message_id=:message",
                           {"run": child["id"], "input": input_id, "result": encode(result), "message": reply["message_id"]})
    service.store.event(run["session_id"], event + "continuation_requested",
        {"source_run_id": run["id"], "run_id": child["id"], "attempt": len(attempts) + 1, "error": str(error)})
    return "continued"


def _pending_inputs(service, run, messages, attempts, *, organized):
    present = {message["message_id"] for message in messages} | organized
    # Only this correction chain; ended earlier dialogues may already have
    # organized their history and must not replay old inputs into a fresh tail.
    ids = {"source_" + str(index): ident for index, ident in enumerate(
        [run["id"], *[attempt["run_id"] for attempt in attempts]])}
    names = ",".join(":" + name for name in ids)
    rows = service.store.all(f"""SELECT o.payload FROM research_outbox o JOIN research_runs r ON r.id=o.run_id
      WHERE r.id IN ({names}) AND r.session_id=:session AND r.kind=:kind AND r.actor=:actor
        AND o.operation='input' AND o.state!='superseded' ORDER BY o.seq""",
        {**ids, "session": run["session_id"], "kind": run["kind"], "actor": run["actor"]})
    for row in rows:
        message = json.loads(row["payload"])
        if message["message_id"] not in present:
            messages.append(message)
            present.add(message["message_id"])


def failure_record(run):
    return {"Method": "Spirit-Response" if run["actor"] == "SessionSpirit" else "Main-Response",
            "message": "The dialogue could not produce a valid structured response after protocol correction. "
            "Its unanswered request, original response and completed tool observations remain retained. "
            "This is not a completed answer. Source Run: " + run["id"]}


def observation_prefix(service, run_id):
    """Earlier correction attempts have not yet delivered their tool evidence."""
    from aros_research.storage.sql import json_text
    expression = json_text(service.db.dialect, "checkpoint", "response_recovery_inherited_ids")
    row = service.store.one(f"SELECT {expression} AS ids FROM research_run_contexts WHERE run_id=:run", {"run": run_id})
    return [{"message_id": ident} for ident in json.loads(row["ids"])] if row and row["ids"] else None
