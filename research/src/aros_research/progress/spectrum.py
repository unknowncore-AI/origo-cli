"""Explicit Spectrum regeneration through the existing Progress observer."""
import json

from aros_research import spectrum_sources, step_explanations
from aros_research.core.store import encode
from aros_research.ttcs import NotReady
from . import context, models, sources
from .tools import RESEARCH_READ


def _target(service, session_id, step_id, language, command_id):
    request = {"session_id": session_id, "step_id": step_id, "language": language}
    replay = service.store.replay(command_id, "spectrum.refresh", request)
    if replay is not None:
        return replay
    service.store.require("research_sessions", session_id)
    from aros_research.purge import ensure_not_purging
    ensure_not_purging(service, "session", session_id)
    if step_id is not None:
        step_explanations._step(service, session_id, step_id)
    source = spectrum_sources.latest(service, session_id, step_id)
    if source is None:
        raise NotReady("This Step has no saved explanation source yet")
    active = service.store.one("""SELECT id FROM research_step_explanation_jobs
        WHERE session_id=:session AND source_version=:source AND language=:language AND state='running'
        ORDER BY created_at DESC,id DESC LIMIT 1""",
        {"session": session_id, "source": source["version"], "language": language})
    if active:
        service.store.remember(command_id, "spectrum.refresh", request, active["id"])
        return active["id"]
    service.db.execute("""INSERT INTO research_progress_state(session_id)
        VALUES(:session) ON CONFLICT(session_id) DO NOTHING""", {"session": session_id})
    state = service.store.one("SELECT * FROM research_progress_state WHERE session_id=:session", {"session": session_id})
    if state["active_job_id"]:
        raise NotReady("Tracer is processing another update; retry when it finishes")
    return source, state


def _source_input(service, source):
    sid, step_id = source["session_id"], source["step_id"]
    payload = json.loads(source["payload"])
    refs = payload.get("source_refs", [])
    if refs:
        fresh = sources.read_frozen(service, sid, refs, step=payload.get("step"))
    else:
        ref = {"step_id": step_id, "explanation_source": {"step_id": step_id, "source_version": source["version"]}}
        item = {"id": source["version"], "event_seq": source["source_event"],
                "kind": "step_explanation_source", "ref": ref, **context._excerpt(encode(payload), context.SOURCE_TOKENS)}
        fresh = [item]
    target = {"source_id": fresh[0]["id"], "source_ids": [item["id"] for item in fresh], "step_id": step_id,
              "ordinal": payload["step"]["ordinal"] if payload["step"] else 0, "evidence_refs": refs}
    goal = payload["goal"]
    request = {"session_id": sid, "goal": {"original": context._excerpt(payload["original_goal"], 3_000),
                "current": context._excerpt(goal["goal"], 3_000), "revision": goal["revision"]},
               "previous": None, "fresh": fresh}
    return request, target, payload.get("previous_source_version")


def _input(service, source, language, *, tools=()):
    """Reuse the original observation cuts, not previous rewrites or the current Run."""
    request, target, previous = _source_input(service, source)
    observations = [(request, target)]
    while previous:
        ancestor = service.store.one(f"""SELECT * FROM research_step_explanation_sources
            WHERE session_id=:session AND {spectrum_sources.OWNER} AND version=:version""",
            {"session": source["session_id"], "step": source["step_id"], "version": previous})
        if ancestor is None:
            raise KeyError(previous)
        prior_request, prior_target, previous = _source_input(service, ancestor)
        observations.append((prior_request, prior_target))
    fresh, refs = {}, {}
    for observation, observed_target in reversed(observations):
        fresh.update((item["id"], item) for item in observation["fresh"])
        refs.update((ref["id"], ref) for ref in observed_target.get("evidence_refs", []))
    request["fresh"] = [sources.queue_item(item) for item in fresh.values()]
    request["previous"] = None
    target["source_ids"] = list(fresh)
    if refs:
        target["evidence_refs"] = list(refs.values())
    target.pop("previous_texts", None)
    target.update(languages=[language], source_version=source["version"])
    request["step_explanations"] = [target]
    request["explanations_only"] = True
    request.pop("overview_only", None)
    request.pop("name_session", None)
    messages = context.expand_traces(request, context.messages_for(request), tools,
                                     lambda item: fresh[item["id"]]["text"])
    return request, messages


def refresh(service, session_id, step_id, *, language="auto", command_id):
    """Keep each attempt and coalesce explicit requests for an in-flight result."""
    if not isinstance(command_id, str) or not command_id.strip():
        raise ValueError("A Step Summary refresh needs a command_id")
    language = step_explanations._language(language)
    step_id = None if step_id == "initial" else step_id
    with service.store.transaction(session_id, command_id=command_id):
        target = _target(service, session_id, step_id, language, command_id)
        if isinstance(target, str):
            return step_explanations.get(service, target)
        source, state = target
    from aros_research.observers import runs
    native_tools = runs.read_tools(service)
    request, messages = _input(service, source, language, tools=[*native_tools, RESEARCH_READ])
    model, fallbacks, selection = models.select(service, session_id)
    with service.store.transaction(session_id, command_id=command_id):
        current = _target(service, session_id, step_id, language, command_id)
        if isinstance(current, str):
            return step_explanations.get(service, current)
        current_source, current_state = current
        if (current_source["version"] != source["version"] or current_state["revision"] != state["revision"]
                or models.configuration_key(service, session_id) != selection["configuration"]):
            raise NotReady("The saved source or Tracer model changed; retry the refresh")
        from .service import _start_job
        progress_id = _start_job(service, session_id, current_state, request, messages, model, fallbacks, selection,
                                 native_tools=native_tools,
                                 from_event=source["source_event"], through_event=source["source_event"])
        job = service.store.one("""SELECT id FROM research_step_explanation_jobs
            WHERE progress_job_id=:progress AND source_version=:source AND language=:language""",
            {"progress": progress_id, "source": source["version"], "language": language})
        service.store.remember(command_id, "spectrum.refresh",
            {"session_id": session_id, "step_id": step_id, "language": language}, job["id"])
        return step_explanations.get(service, job["id"])
