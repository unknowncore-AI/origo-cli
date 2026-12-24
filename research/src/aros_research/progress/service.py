"""Durable, coalesced interpretation of substantive research changes."""
from __future__ import annotations

from datetime import datetime, timedelta, timezone
import json

from aros_research.context.meta_trace import result_text
from aros_research.client import HarnessError
from aros_research.core.service import TERMINAL
from aros_research.core.store import encode, identity, now
from aros_research.observers import runs
from aros_research import spectrum_sources, step_explanations
from aros_research.step_slide import issue as slide_issue
from aros_research.storage.sql import json_bool, json_text
from aros_research.ttcs import NotReady
from aros_research.loop_compat import EVENTS
from . import context, document, evidence, explanations, finalization, models, references, sources, summaries
from .references import source_refs as _source_refs
from .tools import RESEARCH_READ, research_read

QUIET = timedelta(seconds=30)
MAX_DELAY = timedelta(seconds=120)
SOURCE_BATCH = 64


def _stamp(value):
    return datetime.fromisoformat(value)


def _due(state, at):
    if not state["pending_since"]:
        return False
    return (not state["revision"] or
            at - _stamp(state["latest_at"]) >= QUIET or
            at - _stamp(state["pending_since"]) >= MAX_DELAY)


def pending(service, *, limit=100, positions=None):
    """Discover only changed source cursors, due batches, or in-flight Runs."""
    from aros_research.observers.discovery import page
    overview = json_bool(service.db.dialect, "j.request", "overview_only")
    explanation = json_bool(service.db.dialect, "j.request", "explanations_only")
    jobs = page(service, "progress_job", f"""SELECT j.id,j.created_at FROM research_progress_jobs j
        WHERE j.state='running' AND NOT EXISTS (
            SELECT 1 FROM research_sessions s JOIN research_observer_runs r ON r.session_id=s.id
            WHERE s.id=j.session_id AND r.run_id=j.run_id AND r.status='pending_create'
              AND s.paused=1 AND NOT COALESCE({overview},FALSE) AND NOT COALESCE({explanation},FALSE)
        )""", {"limit": limit}, positions)
    values = {"limit": limit, "quiet": (datetime.now(timezone.utc) - QUIET).isoformat(),
              "oldest": (datetime.now(timezone.utc) - MAX_DELAY).isoformat()}
    sessions = page(service, "progress_admit", """SELECT s.id,s.created_at FROM research_sessions s
        LEFT JOIN research_progress_state p ON p.session_id=s.id
        WHERE s.paused=0 AND s.cancelled=0 AND p.active_job_id IS NULL
          AND NOT EXISTS(SELECT 1 FROM research_deleted_objects d
            WHERE d.kind='session' AND d.id=s.id AND d.deleted_at IS NOT NULL)
          AND (EXISTS(SELECT 1 FROM research_events e WHERE e.session_id=s.id
                AND e.seq>COALESCE(p.scanned_event,0))
            OR (p.pending_since IS NOT NULL AND (p.revision=0
                OR p.latest_at<=:quiet OR p.pending_since<=:oldest))
            OR (COALESCE((SELECT enabled FROM research_step_explanation_config c
                    WHERE c.session_id=s.id),1)=1 AND EXISTS(
                SELECT 1 FROM research_step_explanation_sources x
                WHERE x.session_id=s.id AND x.step_id IS NULL GROUP BY x.session_id
                HAVING MAX(x.source_event)<(SELECT MIN(e.seq) FROM research_events e
                    WHERE e.session_id=s.id AND e.kind IN ('loop_started','cycle_started')))))
        """, values, positions)
    return [("progress_job", row["id"]) for row in jobs] + [
        ("progress_admit", row["id"]) for row in sessions]


def _state(service, session_id):
    return service.store.one("SELECT * FROM research_progress_state WHERE session_id=:session",
                             {"session": session_id})


def adopt_history(service, session_id):
    service.db.execute("""INSERT INTO research_progress_state(session_id,scanned_event)
        VALUES(:session,:cursor) ON CONFLICT(session_id) DO NOTHING""",
        {"session": session_id, "cursor": service.store.event_cursor(session_id)})


def _published(service, state):
    if not state or not state["published_job_id"]:
        return None
    return service.store.require("research_progress_jobs", state["published_job_id"])


def _name_session(service, session_id, queued):
    if service.metadata.get(session_id)["metadata_revision"]:
        return False
    first = service.store.one("""SELECT request FROM research_progress_jobs
        WHERE session_id=:session ORDER BY created_at,id LIMIT 1""", {"session": session_id})
    if first:
        return json.loads(first["request"]).get("name_session", False)
    original = service.store.one("""SELECT id FROM research_messages
        WHERE session_id=:session AND kind='original_goal' AND actor='human' ORDER BY seq LIMIT 1""",
        {"session": session_id})
    # Old Sessions start past their original goal at the migration's adoption
    # boundary. Only the first intake of a new goal requests an initial name.
    return bool(original and any(item.get("ref", {}).get("message_id") == original["id"] for item in queued))


def _split_pending(service, session_id, queued):
    """Keep unattempted sources ahead of exact inputs retained after failure."""
    if not queued:
        return [], []
    legacy = [item["id"] for item in queued if "attempted" not in item]
    if not legacy:
        return ([item for item in queued if not item["attempted"]],
                [item for item in queued if item["attempted"]])
    dialect = service.db.dialect
    fresh = ("jsonb_array_elements(CAST(j.request AS jsonb)->'fresh')" if dialect == "postgresql"
             else "json_each(j.request,'$.fresh')")
    pending = ("jsonb_array_elements_text(CAST(:ids AS jsonb))" if dialect == "postgresql"
               else "json_each(:ids)")
    ident = json_text(dialect, "f.value", "id")
    # One-time adoption of old pending entries; subsequent reads use their
    # persisted attempt annotation instead of scanning failed-job history.
    failed_ids = {row["id"] for row in service.store.all(f"""SELECT DISTINCT {ident} AS id
        FROM research_progress_jobs j CROSS JOIN {fresh} f JOIN {pending} p ON p.value={ident}
        WHERE j.session_id=:session AND j.state='failed'""",
        {"session": session_id, "ids": encode(legacy)})}
    classified = [{**item, "attempted": item.get("attempted", item["id"] in failed_ids)} for item in queued]
    return ([item for item in classified if not item["attempted"]],
            [item for item in classified if item["attempted"]])


def _prepare(service, session_id):
    """Advance source cursors in a short transaction, without Harness I/O."""
    with service.store.transaction(session_id):
        session = service.store.require("research_sessions", session_id)
        if session["paused"] or session["cancelled"]:
            return None
        from aros_research.purge import session_selected
        if session_selected(service, session_id):
            return None
        service.db.execute("""INSERT INTO research_progress_state(session_id)
            VALUES(:session) ON CONFLICT(session_id) DO NOTHING""", {"session": session_id})
        state = _state(service, session_id)
        if state["active_job_id"]:
            return state["active_job_id"]
        step_explanations.reconcile_progress_outcomes(service, session_id)
        queued = [{**item, "ref": sources.event_reference(service, session_id, item.get("ref", {}))}
                  for item in json.loads(state["pending_sources"])]
        unattempted, failed = _split_pending(service, session_id, queued)
        batch = sources.collect(service, session_id, after_event=state["scanned_event"],
                                limit=max(1, SOURCE_BATCH - len(unattempted)),
                                native_cursor=json.loads(state["native_cursor"]), include_native=False)
        if step_explanations.configuration(service, session_id)["enabled"]:
            selected = {item["id"] for item in [*unattempted, *failed, *batch["items"]]}
            batch["items"].extend(item for item in sources.initial_completion(
                service, session_id, batch["through_event"], limit=max(1, SOURCE_BATCH - len(selected)))
                if item["id"] not in selected)
            batch["items"].sort(key=lambda item: item["event_seq"])
        evidence.preserve(service, session_id, batch["items"])
        unattempted.extend({**item, "attempted": False} for item in batch["items"])
        state["scanned_event"] = batch["through_event"]
        if batch["items"]:
            state["latest_at"] = batch.get("latest_at") or now()
        state["native_cursor"] = encode(batch["native_cursor"])
        queued = [*unattempted, *failed]
        ownership = spectrum_sources.Ownership(service, session_id)
        ready, deferred = [], []
        for item in queued:
            location = ownership.locate(item)
            (deferred if location and location[0] is not None and not ownership.complete(location[0]) else ready).append(item)
        complete_step = any(not item.get("attempted") and ownership.locate(item) is not None
                            and ownership.locate(item)[0] is not None
                            and item["kind"] in {"meta_trace", "spirit_record"} for item in ready)
        important = any(not item.get("attempted") and EVENTS.get(item["kind"], item["kind"]) in {
            "human_message", "goal_revision", "spirit_record", "spirit_message",
            "spirit_completion_reviewed", "loop_started"} for item in ready)
        retry = False
        if any(item.get("attempted") for item in ready):
            latest = service.store.one("""SELECT j.state,j.request,r.checkpoint FROM research_progress_jobs j
                JOIN research_observer_runs r ON r.run_id=j.run_id WHERE j.session_id=:session
                ORDER BY j.created_at DESC,j.id DESC LIMIT 1""", {"session": session_id})
            retry = bool(latest and latest["state"] == "failed" and models.changed(
                service, session_id, models.applied_selection(json.loads(latest["request"]), json.loads(latest["checkpoint"]))))
        state["pending_since"] = (state["pending_since"] or now()) if complete_step or important or retry else None
        service.db.execute("""UPDATE research_progress_state SET scanned_event=:cursor,
            native_cursor=:native,pending_sources=:sources,pending_since=:since,latest_at=:latest
            WHERE session_id=:session""",
            {"cursor": state["scanned_event"], "sources": encode(queued), "since": state["pending_since"],
             "native": state["native_cursor"], "latest": state["latest_at"], "session": session_id})
        if not ready or not state["pending_since"] or not (complete_step or important or retry) or (
                not complete_step and not retry and not _due(state, datetime.now(timezone.utc))):
            return None
        published = _published(service, state)
        previous = json.loads(published["landscape"]) if published else None
        if previous:
            previous["sources"] = [sources.event_reference(service, session_id, ref) for ref in previous["sources"]]
        goal = service.store.one("""SELECT goal,revision FROM research_goals
            WHERE session_id=:session AND revision=:revision""",
            {"session": session_id, "revision": session["goal_revision"]})
        return {"state": state, "session": session, "goal": goal, "previous": previous,
                "queue": ready, "pending": queued, "deferred": deferred,
                "from_event": published["through_event"] if published else 0,
                "name_session": _name_session(service, session_id, queued)}


def admit(service, session_id):
    """Freeze one update; discover model metadata outside the writer lock."""
    prepared = _prepare(service, session_id)
    if prepared is None or isinstance(prepared, str):
        return prepared
    config = step_explanations.configuration(service, session_id)
    queued = prepared["queue"]
    targets = step_explanations.progress_targets(service, session_id, queued)
    native_tools = runs.read_tools(service)
    tools = [*native_tools, RESEARCH_READ]
    model, fallbacks, selection = models.select(service, session_id)
    output_tokens = models.explanation_output_tokens(model, *fallbacks)
    while True:
        request, messages, count = context.prepare(prepared["session"], prepared["goal"],
            prepared["previous"], queued, tools=tools,
            name_session=prepared["name_session"], step_explanations=targets, output_tokens=output_tokens)
        if count == len(queued):
            break
        selected_targets = step_explanations.progress_targets(service, session_id, queued[:count])
        languages = {target["step_id"]: target["languages"] for target in targets}
        selected_languages = {target["step_id"]: target["languages"] for target in selected_targets}
        if selected_languages == {target["step_id"]: languages[target["step_id"]]
                                  for target in request["step_explanations"]}:
            break
        queued, targets = queued[:count], selected_targets
    messages = context.expand_traces(request, messages, tools,
                                     lambda item: sources.record_text(service, session_id, item))
    request["explanation_config"] = {key: config[key] for key in ("revision", "enabled", "languages")}
    with service.store.transaction(session_id):
        state = _state(service, session_id)
        if state["active_job_id"]:
            return state["active_job_id"]
        session = service.store.require("research_sessions", session_id)
        config = step_explanations.configuration(service, session_id)
        if (session["paused"] or session["cancelled"] or session["goal_revision"] != request["goal"]["revision"]
                or state["revision"] != prepared["state"]["revision"]
                or state["scanned_event"] != prepared["state"]["scanned_event"]
                or state["pending_sources"] != encode(prepared["pending"])
                or models.configuration_key(service, session_id) != selection["configuration"]
                or any(config[key] != value for key, value in request["explanation_config"].items())):
            return None
        queued = prepared["queue"]
        remaining = queued[count:]
        selected = {ident: item for item in request["step_explanations"] for ident in item["queue_source_ids"]}
        deferred = {ident for item in targets for ident in item.get("source_ids", [item["source_id"]])
                    if ident in selected and selected[ident]["languages"] != item["languages"]}
        remaining = [*(item for item in queued[:count] if item["id"] in deferred), *remaining, *prepared["deferred"]]
        remaining.sort(key=lambda item: item["event_seq"])
        waiting = {item["id"] for item in prepared["deferred"]}
        through = (min(item["event_seq"] for item in remaining) - 1
                   if remaining else state["scanned_event"])
        service.db.execute("""UPDATE research_progress_state SET
            pending_sources=:sources,pending_since=:since WHERE session_id=:session""",
            {"sources": encode(remaining), "since": state["pending_since"]
             if any(not item.get("attempted") and item["id"] not in waiting for item in remaining) else None,
             "session": session_id})
        return _start_job(service, session_id, state, request, messages, model, fallbacks, selection,
                          native_tools=native_tools, from_event=prepared["from_event"], through_event=through)


def _start_job(service, session_id, state, request, messages, model, fallbacks, selection, *,
               native_tools, from_event, through_event):
    """Reserve the existing observer and publication owner in one transaction."""
    job_id = identity("progress")
    model = models.for_run(model)
    fallbacks = [models.for_run(item) for item in fallbacks]
    run_id = runs.create(service, session_id, role="progress", owner_id=job_id,
                         follow_session_control=context.automatic(request),
                         messages=messages, tools=[RESEARCH_READ], native_tools=native_tools,
                         model=model, fallback_models=fallbacks, budget={"max_total_tokens": 80_000},
                         checkpoint={"derived_message_ids": context.derived_message_ids(messages)},
                         finalization=finalization.policy(explanations_only=request.get("explanations_only", False),
                                                         output_tokens=models.explanation_output_tokens(model, *fallbacks)))
    request["model_selection"] = selection
    service.db.execute("""INSERT INTO research_progress_jobs
        (id,session_id,base_revision,run_id,from_event,through_event,request,state,created_at)
        VALUES(:id,:session,:revision,:run,:start,:end,:request,'running',:created)""",
        {"id": job_id, "session": session_id, "revision": state["revision"], "run": run_id,
         "start": from_event, "end": through_event, "request": encode(request), "created": now()})
    step_explanations.attach_progress(service, service.store.require("research_progress_jobs", job_id))
    service.db.execute("UPDATE research_progress_state SET active_job_id=:job WHERE session_id=:session",
                       {"job": job_id, "session": session_id})
    service.store.event(session_id, "progress_requested", {"job_id": job_id, "run_id": run_id,
        "through_event": through_event, "revision": state["revision"]})
    return job_id


def _refresh_target(service, session_id, command_id):
    replay = service.store.replay(command_id, "progress.refresh", {"session_id": session_id})
    if replay is not None:
        return replay
    session = service.store.require("research_sessions", session_id)
    from aros_research.purge import ensure_not_purging
    ensure_not_purging(service, "session", session_id)
    state = _state(service, session_id)
    published = _published(service, state)
    if state and state["active_job_id"]:
        active = service.store.require("research_progress_jobs", state["active_job_id"])
        request = json.loads(active["request"])
        if not request.get("overview_only") and not request.get("retry_of"):
            raise NotReady("Progress is incorporating new research; retry the refresh after it finishes")
        service.store.remember(command_id, "progress.refresh", {"session_id": session_id}, active["id"])
        return active["id"]
    failed = service.store.one("""SELECT * FROM research_progress_jobs WHERE session_id=:session
        ORDER BY created_at DESC,id DESC LIMIT 1""", {"session": session_id})
    if failed and failed["state"] == "failed":
        if session["paused"] or session["cancelled"]:
            raise NotReady("Resume the Session before retrying its failed Progress update")
        return session, state, failed
    if published is None:
        raise NotReady("There is no published Progress overview to refresh")
    return session, state, published


def _take_retry_sources(service, session_id, state, request):
    retained = {item["id"] for item in request["fresh"]}
    remaining = [item for item in json.loads(state["pending_sources"]) if item["id"] not in retained]
    service.db.execute("""UPDATE research_progress_state SET pending_sources=:sources,
        pending_since=:since WHERE session_id=:session""",
        {"sources": encode(remaining), "since": state["pending_since"]
         if any(not item.get("attempted") for item in remaining) else None, "session": session_id})


def _retry_completed_result(service, session_id, state, job, request, command_id):
    row = service.store.one("SELECT status,snapshot,spec,checkpoint,usage FROM research_observer_runs WHERE run_id=:run",
                            {"run": job["run_id"]})
    if (row["status"] != "completed" or json.loads(row["checkpoint"]).get("summary_rewrite")
            or state["revision"] != job["base_revision"]):
        return False
    text = result_text(json.loads(row["snapshot"]))
    if request.get("explanations_only"):
        try:
            narratives = explanations.parse(text, request)
        except ValueError:
            return False
        targets = {(target["step_id"], language) for target in request.get("step_explanations", [])
                   for language in target["languages"]}
        if not targets or any(key not in narratives or slide_issue(narratives[key]) for key in targets):
            return False
        service.db.execute("""UPDATE research_step_explanation_jobs SET state='running',finished_at=NULL
            WHERE progress_job_id=:job AND state='failed'""", {"job": job["id"]})
    else:
        budget = json.loads(row["spec"]).get("budget", {})
        usage = json.loads(row["usage"] or "{}")
        if summaries.correction_token_error(budget, usage):
            return False
        try:
            references.parse(text, request)
        except ValueError:
            pass
        else:
            return False
        _take_retry_sources(service, session_id, state, request)
    service.db.execute("UPDATE research_progress_jobs SET state='running',finished_at=NULL WHERE id=:job",
                       {"job": job["id"]})
    service.db.execute("UPDATE research_progress_state SET active_job_id=:job WHERE session_id=:session",
                       {"job": job["id"], "session": session_id})
    service.store.remember(command_id, "progress.refresh", {"session_id": session_id}, job["id"])
    service.store.event(session_id, "progress_updated", {"job_id": job["id"], "run_id": job["run_id"]})
    return True


def refresh(service, session_id, *, command_id):
    """Refresh a publication or explicitly retry this owner's failed/model wait."""
    if not isinstance(command_id, str) or not command_id.strip():
        raise ValueError("A Progress refresh needs a command_id")
    replay = service.store.replay(command_id, "progress.refresh", {"session_id": session_id})
    if replay is not None:
        return replay
    service.store.require("research_sessions", session_id)
    from aros_research.purge import ensure_not_purging
    ensure_not_purging(service, "session", session_id)
    owner = _state(service, session_id)
    if owner and owner["active_job_id"]:
        job = service.store.require("research_progress_jobs", owner["active_job_id"])
        row = service.store.one("SELECT status FROM research_observer_runs WHERE run_id=:run", {"run": job["run_id"]})
        if row["status"] != "pending_create":
            outcome = runs.outcome(service.gateway.get(job["run_id"]))
            if outcome["status"] == "waiting" and outcome.get("waiting_reason") in models.MODEL_WAITS:
                models.recover(service, job, outcome, command_id=command_id, start=False)
                retry = service.store.replay(command_id, "progress.refresh", {"session_id": session_id})
                if retry is None:
                    raise NotReady("Progress or its model selection changed; retry the refresh")
                return retry
    with service.store.transaction(session_id, command_id=command_id):
        target = _refresh_target(service, session_id, command_id)
        if isinstance(target, str):
            return target
        session, state, published = target
        retry = published["state"] == "failed"
        if retry:
            request = json.loads(published["request"])
            if _retry_completed_result(service, session_id, state, published, request, command_id):
                return published["id"]
            request["retry_of"] = published["id"]
        else:
            previous = json.loads(published["landscape"])
            goal = service.store.one("""SELECT goal,revision FROM research_goals
                WHERE session_id=:session AND revision=:revision""",
                {"session": session_id, "revision": json.loads(published["request"])["goal"]["revision"]})
    native_tools = runs.read_tools(service)
    if retry:
        messages = context.messages_for(request)
    else:
        request, messages, _ = context.prepare(session, goal, previous, [], overview_only=True,
                                               tools=[*native_tools, RESEARCH_READ])
    model, fallbacks, selection = models.select(service, session_id)
    with service.store.transaction(session_id, command_id=command_id):
        current = _refresh_target(service, session_id, command_id)
        if isinstance(current, str):
            return current
        _, current_state, current_publication = current
        if (current_state["revision"] != state["revision"] or current_publication["id"] != published["id"]
                or models.configuration_key(service, session_id) != selection["configuration"]):
            raise NotReady("Progress or its model selection changed; retry the refresh")
        if retry:
            _take_retry_sources(service, session_id, current_state, request)
        job_id = _start_job(service, session_id, state, request, messages, model, fallbacks, selection,
                             native_tools=native_tools,
                             from_event=published["from_event"] if retry else published["through_event"],
                             through_event=published["through_event"])
        service.store.remember(command_id, "progress.refresh", {"session_id": session_id}, job_id)
        return job_id


def advance(service, job_id):
    """Consume the actual result, retaining the last valid landscape on failure."""
    job = service.store.require("research_progress_jobs", job_id)
    if job["state"] != "running":
        return job
    row = service.store.one("""SELECT r.run_id,r.session_id,r.role,r.status,r.snapshot,s.paused
        FROM research_observer_runs r JOIN research_sessions s ON s.id=r.session_id
        WHERE r.run_id=:run""", {"run": job["run_id"]})
    held = row["paused"] and context.automatic(json.loads(job["request"]))
    if held and row["status"] == "pending_create":
        return job
    prior = json.loads(row["snapshot"]) if row["snapshot"] else {}
    handlers = {"research_read": research_read(service, job_id)}
    try:
        if held and row["status"] not in TERMINAL:
            # A late receipt belongs to this Run. Do not wake tools or recovery
            # just to collect it while the Session is paused.
            state = service.gateway.state(job["run_id"])
            if state["revision"] == prior.get("revision") and state["status"] == row["status"]:
                outcome = prior
            else:
                snapshot = service.gateway.get(job["run_id"])
                runs.observe(service, row, snapshot)
                outcome = runs.outcome(snapshot)
        else:
            outcome = runs.advance(service, job["run_id"], handlers)
        if not held and models.recover(service, job, outcome):
            job = service.store.require("research_progress_jobs", job_id)
            outcome = runs.advance(service, job["run_id"], handlers)
        budget_error = None
        if not held or outcome["status"] in TERMINAL:
            outcome, budget_error = finalization.close_budget_wait(service, job, outcome, handlers)
    except (HarnessError, OSError) as exc:
        _notify_state(service, job, {**prior, "error": getattr(exc, "error", None) or {"message": str(exc)}}, prior)
        raise
    if outcome["status"] not in TERMINAL:
        _notify_state(service, job, outcome, prior)
        return job
    request = json.loads(job["request"])
    explanations_only = request.get("explanations_only", False)
    rewrite, original = summaries.previous_attempt(service, job)
    source = original if rewrite else outcome
    landscape, error = None, source.get("error") or (budget_error if not rewrite else None)
    narratives, explanation_error = {}, error
    output_error = None
    if source["status"] == "completed":
        text = result_text(source)
        if not explanations_only:
            try:
                landscape = references.parse(text, request)
            except ValueError as exc:
                error = output_error = {"message": str(exc)}
        try:
            narratives = explanations.parse(text, request)
        except ValueError as exc:
            explanation_error = {"message": str(exc)}

    summary_errors = {}
    if rewrite:
        if rewrite.get("output_error"):
            landscape, error = None, budget_error or outcome.get("error")
            if outcome["status"] == "completed":
                try:
                    landscape = references.parse(result_text(outcome), request)
                except ValueError as exc:
                    error = {"message": str(exc)}
            elif error is None:
                error = {"message": "The Progress output correction ended without a usable result."}
        keys = {(target["step_id"], target["language"]) for target in rewrite["targets"]}
        for key in keys:
            narratives.pop(key, None)
        revised, failure = {}, budget_error or outcome.get("error")
        if outcome["status"] == "completed":
            try:
                revised = explanations.parse(result_text(outcome), request)
            except ValueError as exc:
                failure = {"message": str(exc)}
        elif outcome["status"] == "cancelled" and not budget_error:
            failure = {"code": "cancelled", "message": "The Step Summary rewrite was cancelled."}
        # Each requested page now has its own outcome, even if the original
        # response had no parseable array at all.
        if keys:
            explanation_error = None
        for key in keys:
            if key in revised:
                narratives[key] = revised[key]
            else:
                summary_errors[key] = failure or {"message": "The rewrite did not return the requested Step Summary."}

    invalid = {key: {"message": problem} for key, text in narratives.items()
               if (problem := slide_issue(text)) is not None}
    if not rewrite and not explanations_only and source["status"] == "completed":
        # A valid overview may be the last update. Include missing pages in
        # the same single correction as malformed pages, using the original budget.
        missing = explanation_error or output_error or {"message": "The requested Step Summary was omitted."}
        invalid.update({(target["step_id"], language): missing
                        for target in request.get("step_explanations", []) for language in target["languages"]
                        if (target["step_id"], language) not in narratives})
    if (invalid or output_error) and not rewrite:
        try:
            started, failure = summaries.start_rewrite(service, job, request, invalid, output_error=output_error)
        except (HarnessError, OSError) as exc:
            started, failure = False, str(exc)
        if started:
            return service.store.require("research_progress_jobs", job_id)
        if output_error and failure:
            error = {"message": output_error["message"] + ". " + failure}
        if failure:
            invalid = {key: {"message": problem["message"] + " " + failure}
                       for key, problem in invalid.items()}
    summary_errors.update(invalid)
    for key in summary_errors:
        narratives.pop(key, None)

    explained = explanations_only and explanation_error is None and all(
        (target["step_id"], language) in narratives
        for target in request["step_explanations"] for language in target["languages"])
    state = "published" if landscape is not None or explained else (
        "cancelled" if outcome["status"] == "cancelled" and not budget_error and not rewrite else "failed")
    if state == "failed" and not error:
        error = explanation_error or next(iter(summary_errors.values()), None) or {"message": "Progress ended without the requested Step Summary" if explanations_only
                                     else "Progress ended without a usable landscape"}
    title = landscape.pop("title", None) if landscape is not None else None
    with service.store.transaction(job["session_id"]):
        live = service.store.require("research_progress_jobs", job_id)
        if live["state"] != "running" or live["run_id"] != job["run_id"]:
            return live
        owner = _state(service, job["session_id"])
        if title and request.get("name_session"):
            service.metadata.name_initial(job["session_id"], title)
        if landscape is not None and "memory" in landscape:
            before = request["previous"] or {}
            landscape["display_revision"] = before.get("display_revision", job["base_revision"]) + int(
                document.public(landscape) != document.public(request["previous"]))
        changed = landscape is not None and landscape != request["previous"]
        revision = owner["revision"] + int(changed)
        service.db.execute("""UPDATE research_progress_jobs SET state=:state,landscape=:landscape,
            error=:error,finished_at=:finished WHERE id=:id""",
            {"state": state, "landscape": encode(landscape) if landscape is not None else None,
             "error": encode(error) if error else None, "finished": now(), "id": job_id})
        service.db.execute("""UPDATE research_progress_state SET active_job_id=NULL,
            revision=:revision,published_job_id=:published WHERE session_id=:session""",
            {"revision": revision, "published": job_id if changed else owner["published_job_id"],
             "session": job["session_id"]})
        failed_sources = step_explanations.finish_progress(service, {**job, "state": state}, narratives,
                                                          explanation_error, errors=summary_errors)
        if (state == "failed" or failed_sources) and not request.get("overview_only") and not explanations_only:
            # Keep the evidence for the next substantive update, without a
            # self-triggered retry loop or pretending that it was published.
            retained = [sources.queue_item(item) for item in request["fresh"]
                        if state == "failed" or item["id"] in failed_sources]
            remaining = json.loads(owner["pending_sources"])
            remaining_ids = {item["id"] for item in remaining}
            queued = [*({**item, "attempted": True} for item in retained if item["id"] not in remaining_ids),
                      *remaining]
            since = (owner["pending_since"] or now()) if any(not item.get("attempted") for item in remaining) else None
            service.db.execute("""UPDATE research_progress_state SET pending_sources=:sources,
                pending_since=:since WHERE session_id=:session""",
                {"sources": encode(queued), "since": since, "session": job["session_id"]})
        service.store.event(job["session_id"], "progress_published" if state == "published" else "progress_failed",
            {"job_id": job_id, "run_id": job["run_id"], "revision": revision, "state": state,
             "through_event": job["through_event"]})
        if changed:
            from aros_research.trace_files import enqueue_progress
            enqueue_progress(service, job["session_id"], job_id)
    return service.store.require("research_progress_jobs", job_id)


def _notify_state(service, job, outcome, prior):
    """Status changes refresh the product, without becoming Progress sources."""
    error = outcome.get("error")
    value = encode(error) if error else None
    if value == job["error"] and all(outcome.get(key) == prior.get(key)
                                     for key in ("status", "waiting_reason")):
        return
    with service.store.transaction(job["session_id"]):
        live = service.store.require("research_progress_jobs", job["id"])
        if live["state"] != "running" or live["run_id"] != job["run_id"]:
            return
        service.db.execute("UPDATE research_progress_jobs SET error=:error WHERE id=:job AND state='running'",
                           {"error": value, "job": job["id"]})
        service.store.event(job["session_id"], "progress_updated", {"job_id": job["id"], "run_id": job["run_id"]})


def view(service, session_id):
    """A product read uses persisted state only; it never schedules a model."""
    service.store.require("research_sessions", session_id)
    owner = _state(service, session_id)
    published = _published(service, owner)
    landscape = json.loads(published["landscape"]) if published else None
    record = None if published is None else {"revision": landscape.get("display_revision", owner["revision"]),
        "through_event": published["through_event"], "updated_at": published["finished_at"],
        "landscape": document.public(landscape)}
    job = service.store.one("""SELECT j.*,r.status AS run_status,r.snapshot FROM research_progress_jobs j
        JOIN research_observer_runs r ON r.run_id=j.run_id WHERE j.session_id=:session
        ORDER BY j.created_at DESC,j.id DESC LIMIT 1""", {"session": session_id})
    update = None
    if job:
        snapshot = json.loads(job["snapshot"]) if job["snapshot"] else {}
        error = (json.loads(job["error"]) if job["error"] else None) or snapshot.get("error")
        update = {"run_id": job["run_id"], "state": job["run_status"] if job["state"] == "running" else job["state"],
                  "waiting_reason": snapshot.get("waiting_reason"), "error": runs.error_view(error)}
    return {"session_id": session_id, "cursor": str(service.store.event_cursor(session_id)),
            "record": record, "update": update}
