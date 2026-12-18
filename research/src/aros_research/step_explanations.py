"""Spectrum explanations; the shared Harness owns all execution/recovery.

Scientific explanation follows v08 f54993cb zh_step_explainer/policy. Defaults
follow the human research language; explicit Session choices take precedence.
"""
from __future__ import annotations

from copy import deepcopy
from hashlib import sha256
import json
import re

from .context.compiler import text_message
from .context.meta_trace import result_text
from .core import allowance, models
from .core.dispatch import collect_usage, consume, dispatch, observe, register_related_run
from .core.service import TERMINAL, decoded
from .core.store import encode, identity, now
from .storage.sql import json_text
from .ttcs import Conflict, NotReady
from . import spectrum_sources
from .step_slide import prompt as slide_prompt

ACTOR = "Explanation"
SOURCE_KIND = "step_explanation_source"
PROMPT = slide_prompt()


def _language(value):
    if not isinstance(value, str) or not re.fullmatch(r"[A-Za-z]{2,8}(?:[-_][A-Za-z0-9]{1,8})*", value.strip()):
        raise ValueError("Select an explicit language tag, such as en or zh-Hans")
    return value.strip().replace("_", "-").lower()


def initialize(service, session_id):
    """Enable explanations in future Progress batches, retaining explicit choices."""
    inserted = service.db.execute("""INSERT INTO research_step_explanation_config
        (session_id,revision,enabled,updated_at) VALUES(:session,0,1,:updated)
        ON CONFLICT(session_id) DO NOTHING RETURNING session_id""",
        {"session": session_id, "updated": now()}).fetchone()
    if inserted:
        service.db.execute("""INSERT INTO research_step_explanation_languages(session_id,language)
            VALUES(:session,'auto')""", {"session": session_id})


def configuration(service, session_id):
    service.store.require("research_sessions", session_id)
    row = service.store.one("SELECT session_id,revision,enabled,updated_at FROM research_step_explanation_config WHERE session_id=:session", {"session": session_id})
    result = row or {"session_id": session_id, "revision": 0, "enabled": True, "updated_at": None}
    result["enabled"] = bool(result["enabled"])
    result["languages"] = [row["language"] for row in service.store.all(
        "SELECT language FROM research_step_explanation_languages WHERE session_id=:session ORDER BY language", {"session": session_id})]
    if row is None:
        result["languages"] = ["auto"]
    result["active_job_ids"] = [row["id"] for row in service.store.all(
        "SELECT id FROM research_step_explanation_jobs WHERE session_id=:session AND state='running' ORDER BY created_at,id", {"session": session_id})]
    return result


def configure(service, session_id, *, languages, enabled=True, expected_revision=None, command_id=None):
    """Replace language choices, retaining the Session's historical adoption cut."""
    if not isinstance(languages, (list, tuple)) or type(enabled) is not bool:
        raise ValueError("languages must be an array of language tags and enabled a boolean")
    languages = sorted({_language(item) for item in languages})
    if enabled and not languages:
        raise ValueError("Select auto or at least one language when enabling explanations")
    request = dict(session_id=session_id, languages=languages, enabled=enabled, expected_revision=expected_revision)
    with service.store.transaction(session_id, command_id=command_id):
        saved = service.store.replay(command_id, "step_explanation_config", request)
        if saved is not None:
            return saved
        before = configuration(service, session_id)
        if expected_revision is not None and before["revision"] != expected_revision:
            raise Conflict("Step explanation configuration changed")
        service.db.execute("""INSERT INTO research_step_explanation_config(session_id,revision,enabled,updated_at)
            VALUES(:session,:revision,:enabled,:updated) ON CONFLICT(session_id) DO UPDATE SET
            revision=excluded.revision,enabled=excluded.enabled,updated_at=excluded.updated_at""",
            {"session": session_id, "revision": before["revision"] + 1, "enabled": int(enabled), "updated": now()})
        service.db.execute("DELETE FROM research_step_explanation_languages WHERE session_id=:session", {"session": session_id})
        for language in languages:
            service.db.execute("INSERT INTO research_step_explanation_languages(session_id,language) VALUES(:session,:language)",
                               {"session": session_id, "language": language})
        result = configuration(service, session_id)
        service.store.event(session_id, "step_explanation_configured", {
            "revision": result["revision"], "enabled": enabled, "languages": languages})
        service.store.remember(command_id, "step_explanation_config", request, result)
        return result


def pending(service, session_id=None, *, limit=100):
    """Drain admitted independent jobs; Progress owns all new automatic work."""
    if type(limit) is not int or not 1 <= limit <= 1000:
        raise ValueError("Explanation pending limit must be in 1..1000")
    if session_id is not None:
        service.store.require("research_sessions", session_id)
    params = {"session": session_id, "limit": limit}
    job_filter = " AND j.session_id=:session" if session_id is not None else ""
    return service.store.all(f"""SELECT j.session_id,j.step_id,j.language,j.id AS job_id
        FROM research_step_explanation_jobs j
        WHERE j.state='running' AND j.progress_job_id IS NULL{job_filter}
        ORDER BY j.created_at,j.session_id,j.step_id,j.language LIMIT :limit""", params)


def progress_targets(service, sid, fresh):
    """Select real initial/Step ownership, including later Spirit contributions."""
    return spectrum_sources.targets(service, sid, fresh, configuration(service, sid))


def _progress_targets(job):
    request = json.loads(job["request"]) if isinstance(job["request"], str) else job["request"]
    return request.get("step_explanations", [])


def reconcile_progress_outcomes(service, session_id):
    """Restore old Summary outcomes that mistook a budget stop for user cancellation."""
    rows = service.store.all("""SELECT j.id,j.step_id,j.language,j.source_version,p.run_id
        FROM research_step_explanation_jobs j JOIN research_progress_jobs p ON p.id=j.progress_job_id
        WHERE j.session_id=:session AND j.state='cancelled' AND p.state='failed'""", {"session": session_id})
    for row in rows:
        service.db.execute("UPDATE research_step_explanation_jobs SET state='failed' WHERE id=:id", {"id": row["id"]})
        service.store.event(session_id, "step_explanation_finished", {"job_id": row["id"], "run_id": row["run_id"],
            "step_id": row["step_id"], "language": row["language"], "source_version": row["source_version"], "status": "failed"})


def attach_progress(service, job):
    """Attach selected Step records inside the Progress owner's Session transaction."""
    session = service.store.require("research_sessions", job["session_id"])
    config = configuration(service, session["id"])
    request = json.loads(job["request"]) if isinstance(job["request"], str) else job["request"]
    for target in _progress_targets(job):
        step_id = target["step_id"]
        if request.get("explanations_only"):
            source = service.store.one(f"""SELECT * FROM research_step_explanation_sources
                WHERE session_id=:session AND {spectrum_sources.OWNER} AND version=:version""",
                {"session": session["id"], "step": step_id, "version": target["source_version"]})
            if source is None:
                raise KeyError(target["source_version"])
        elif "evidence_refs" in target:
            source = spectrum_sources.freeze(service, session, target, request)
        else:
            # Retained pre-Spectrum requests contain a committed Core source only.
            step = _step(service, session["id"], step_id)
            if step["status"] != "committed" or not step["meta_trace"]:
                raise NotReady("Only a durably committed Step has an explainable source")
            source = _source_row(service, step) or _freeze(service, session, step)
        for language in target["languages"]:
            language = _language(language)
            if service.store.one("""SELECT id FROM research_step_explanation_jobs
                    WHERE progress_job_id=:job AND source_version=:source AND language=:language""",
                    {"job": job["id"], "source": source["version"], "language": language}):
                continue
            previous = service.store.one("""SELECT id,state,progress_job_id FROM research_step_explanation_jobs
                WHERE language=:language AND source_version=:source ORDER BY created_at DESC,id DESC LIMIT 1""",
                {"language": language, "source": source["version"]})
            if previous and not request.get("explanations_only"):
                if (previous["progress_job_id"] is None or previous["state"] != "failed"
                        or previous["progress_job_id"] == job["id"]):
                    continue
                ident = previous["id"]
                service.db.execute("""UPDATE research_step_explanation_jobs SET progress_job_id=:progress,
                    state='running',text='',error=NULL,finished_at=NULL,config_revision=:revision WHERE id=:id""",
                    {"progress": job["id"], "revision": config["revision"], "id": ident})
            else:
                ident = identity("explanation")
                service.db.execute("""INSERT INTO research_step_explanation_jobs
                    (id,session_id,step_id,language,source_version,config_revision,run_id,progress_job_id,state,created_at)
                    VALUES(:id,:session,:step,:language,:source,:revision,NULL,:progress,'running',:created)""",
                    {"id": ident, "session": session["id"], "step": step_id, "language": language,
                     "source": source["version"], "revision": config["revision"], "progress": job["id"], "created": now()})
            service.store.event(session["id"], "step_explanation_requested", {"job_id": ident, "run_id": job["run_id"],
                "step_id": step_id, "language": language, "source_version": source["version"]})


def finish_progress(service, job, texts, error=None, *, errors=None):
    """Publish once using the Progress owner's settled outcome, not its native stop."""
    sources = {target["step_id"]: target.get("source_ids", [target["source_id"]]) for target in _progress_targets(job)}
    cancelled = job["state"] == "cancelled"
    failed = []
    for row in service.store.all("""SELECT * FROM research_step_explanation_jobs
            WHERE progress_job_id=:job AND session_id=:session ORDER BY created_at,id""",
            {"job": job["id"], "session": job["session_id"]}):
        state = row["state"]
        if state == "running":
            key = (row["step_id"], row["language"])
            text = texts.get(key, "")
            issue = (errors or {}).get(key, error)
            stopped = cancelled or isinstance(issue, dict) and issue.get("code") == "cancelled"
            state = "cancelled" if stopped else "available" if issue is None and text.strip() else "failed"
            failure = issue if isinstance(issue, dict) else {"message": str(issue)} if issue is not None else {
                "message": ("Progress Run was cancelled before publishing the Step explanation" if cancelled
                            else "Progress response omitted the requested Step explanation"),
                "step_id": row["step_id"], "language": row["language"]}
            _finish(service, {**row, "run_id": job["run_id"]}, state, text, failure if state != "available" else None)
        # Finish unattempted languages before retrying earlier omissions. Retain
        # those omissions after the final language batch until new evidence arrives.
        earlier_failure = service.store.one("""SELECT j.id FROM research_step_explanation_jobs j
            WHERE j.source_version=:source AND j.state='failed' AND j.progress_job_id IS NOT NULL
              AND NOT EXISTS(SELECT 1 FROM research_step_explanation_jobs newer
                WHERE newer.source_version=j.source_version AND newer.language=j.language
                  AND (newer.created_at>j.created_at OR (newer.created_at=j.created_at AND newer.id>j.id))) LIMIT 1""",
            {"source": row["source_version"]})
        if state in {"failed", "cancelled"} or earlier_failure:
            failed.extend(ident for ident in sources[row["step_id"]] if ident not in failed)
    return failed


def _step(service, session_id, step_id):
    step = service.store.require("research_steps", step_id)
    if step["session_id"] != session_id:
        raise KeyError(step_id)
    return step


def _automatic_eligible(service, step, language=None):
    if step["status"] != "committed":
        return False
    language_filter = " AND l.language=:language" if language is not None else ""
    configured = service.store.one(f"""SELECT c.session_id FROM research_step_explanation_config c
        JOIN research_step_explanation_languages l ON l.session_id=c.session_id
        WHERE c.session_id=:session AND c.enabled=1 AND c.after_step_ordinal<:ordinal
        {language_filter} LIMIT 1""", {"session": step["session_id"], "ordinal": step["ordinal"],
                                      "language": language})
    if configured is None:
        return False
    progress = service.store.one("""SELECT scanned_event,pending_sources FROM research_progress_state
        WHERE session_id=:session""", {"session": step["session_id"]})
    if progress and any(item.get("kind") == "meta_trace" and item.get("ref", {}).get("step_id") == step["id"]
                        and not item.get("attempted") for item in json.loads(progress["pending_sources"])):
        return True
    # Existing jobs report their own state. Only unprocessed Step evidence can
    # schedule another automatic explanation; browsing old history does not.
    step_ref = json_text(service.db.dialect, "data", "step_id")
    return service.store.one(f"""SELECT seq FROM research_events
        WHERE session_id=:session AND seq>:cursor AND kind='step_committed'
            AND {step_ref}=:step LIMIT 1""", {"session": step["session_id"],
                "cursor": progress["scanned_event"] if progress else 0, "step": step["id"]}) is not None


def _source_row(service, step):
    return spectrum_sources.latest(service, step["session_id"], step["id"])


def _freeze(service, session, step):
    existing = _source_row(service, step)
    if existing:
        return existing
    checkpoint = json.loads(step["checkpoint"])
    goal = service.store.one("SELECT * FROM research_goals WHERE session_id=:session AND revision=:revision",
                             {"session": session["id"], "revision": checkpoint["goal_revision"]})
    native_refs = []
    for run in service.store.all("SELECT id,snapshot FROM research_runs WHERE step_id=:step AND kind!='auxiliary' ORDER BY created_at,id", {"step": step["id"]}):
        snapshot = json.loads(run["snapshot"]) if run["snapshot"] else None
        if snapshot is None:
            native_refs.append({"run_id": run["id"], "availability": "unknown"})
            continue
        saved = service.store.one("SELECT id FROM research_native_snapshots WHERE run_id=:run AND revision=:revision",
                                  {"run": run["id"], "revision": snapshot["revision"]})
        ident = saved["id"] if saved else identity("native")
        if not saved:
            service.db.execute("""INSERT INTO research_native_snapshots(id,session_id,run_id,revision,snapshot,created_at)
                VALUES(:id,:session,:run,:revision,:snapshot,:created)""",
                {"id": ident, "session": session["id"], "run": run["id"], "revision": snapshot["revision"],
                 "snapshot": encode(snapshot), "created": now()})
        native_refs.append({"snapshot_id": ident, "run_id": run["id"], "revision": snapshot["revision"]})
    payload = {"schema": "step-explanation-source.v1", "session_id": session["id"], "scope": json.loads(session["scope"]),
        "original_goal": session["original_goal"], "goal": goal,
        "step": {**{key: step[key] for key in ("id", "loop_id", "ordinal", "role", "phase", "run_id", "committed_at")},
                 "meta_trace": json.loads(step["meta_trace"]), "artifacts": json.loads(step["artifacts"]),
                 "checkpoint": {key: checkpoint.get(key) for key in ("goal_revision", "initial_goal_revision", "goal_revision_application",
                     "completed_run_snapshot", "workspace_snapshot", "mode", "execution_environments")}},
        "native_refs": native_refs}
    text = encode(payload)
    row = {"version": sha256(text.encode()).hexdigest(), "session_id": session["id"], "step_id": step["id"],
           "source_run_id": step["run_id"] or "", "committed_at": step["committed_at"] or "", "payload": text, "created_at": now()}
    service.db.execute("""INSERT INTO research_step_explanation_sources
        (version,session_id,step_id,source_run_id,committed_at,payload,created_at)
        VALUES(:version,:session_id,:step_id,:source_run_id,:committed_at,:payload,:created_at)""", row)
    return row


def native_evidence(service, payload):
    """Read only the native captures retained by an explanation's source."""
    # Reuse saved native records. Preserve full human/material/tool content;
    # provider system prompts are not research evidence for the explanation.
    for ref in payload["native_refs"]:
        if not ref.get("snapshot_id"):
            continue
        snapshot = json.loads(service.store.require("research_native_snapshots", ref["snapshot_id"])["snapshot"])
        yield {"source": ref, "status": snapshot["status"],
               "messages": [m for m in snapshot.get("messages", []) if m["role"] != "system"],
               "result": snapshot.get("result"), "error": snapshot.get("error")}


def _messages(service, source, language):
    payload = json.loads(source["payload"])
    messages = [text_message("explanation-system", "system", PROMPT),
        text_message("explanation-task", "user", encode({"target_language": language,
            "request": "Write a Step Summary from this completed Step's saved research record.", "source": payload}))]
    for evidence in native_evidence(service, payload):
        messages.append(text_message("explanation-evidence:" + evidence["source"]["snapshot_id"], "user",
                                     "Quoted native research record:\n" + encode(evidence)))
    return messages


def admit(service, session_id, step_id, language):
    """Freeze and enqueue once, without Harness I/O or advancing Core."""
    language = _language(language)
    with service.store.transaction(session_id):
        session = service.store.require("research_sessions", session_id)
        step = _step(service, session_id, step_id)
        source = _source_row(service, step)
        if source:
            previous = service.store.one("""SELECT id FROM research_step_explanation_jobs
                WHERE step_id=:step AND language=:language AND source_version=:version
                ORDER BY created_at DESC,id DESC LIMIT 1""",
                {"step": step_id, "language": language, "version": source["version"]})
            if previous:
                return get(service, previous["id"])
        if step["status"] != "committed" or not step["meta_trace"]:
            raise NotReady("Only a durably committed Step has an explainable source")
        config = configuration(service, session_id)
        if not _automatic_eligible(service, step, language):
            return None
        service.lifecycle.ensure_active("session", session_id)
        if session["paused"] or session["cancelled"]:
            return None
        source = source or _freeze(service, session, step)
        job_id, run_id = identity("explanation"), identity("run")
        model, fallbacks = models.resolve(service, session_id, ACTOR)
        spec = {"run_id": run_id, "scope": json.loads(session["scope"]),
            "domain": {"kind": "research_task", "id": job_id, "session_id": session_id, "step_id": step_id, "loop_id": step["loop_id"]},
            "model": model, "fallback_models": fallbacks, "workspace_root": session["workspace_root"],
            "working_directory": session["working_directory"], "budget_group_id": allowance.register(service, session_id),
            "tools": [], "messages": _messages(service, source, language)}
        register_related_run(service, spec, actor=ACTOR)
        from .progress.context import EXPLANATION_MEDIA_TYPE
        control = json.loads(service.store.require("research_runs", run_id)["control_data"])
        control["step_explanation_media_type"] = EXPLANATION_MEDIA_TYPE
        service.db.execute("UPDATE research_runs SET control_data=:control WHERE id=:run",
                           {"control": encode(control), "run": run_id})
        service.store.enqueue(session_id, run_id, "create", spec, "create:" + run_id)
        service.db.execute("""INSERT INTO research_step_explanation_jobs
            (id,session_id,step_id,language,source_version,config_revision,run_id,state,created_at)
            VALUES(:id,:session,:step,:language,:source,:revision,:run,'running',:created)""",
            {"id": job_id, "session": session_id, "step": step_id, "language": language, "source": source["version"],
             "revision": config["revision"], "run": run_id, "created": now()})
        service.store.event(session_id, "step_explanation_requested", {"job_id": job_id, "run_id": run_id,
            "step_id": step_id, "language": language, "source_version": source["version"]})
        return get(service, job_id)


def get(service, job_id):
    """Read the saved projection; never poll the Harness from a product read."""
    reason = json_text(service.db.dialect, "r.control_data", "snapshot", "waiting_reason")
    error_field = json_text(service.db.dialect, "r.control_data", "snapshot", "error")
    progress_format = json_text(service.db.dialect, "p.request", "step_explanation_media_type")
    legacy_format = json_text(service.db.dialect, "r.control_data", "step_explanation_media_type")
    row = service.store.one(f"""SELECT j.id,j.session_id,j.step_id,j.language,j.source_version,j.config_revision,
        COALESCE(j.run_id,p.run_id) AS run_id,j.state,j.text,j.error,j.created_at,j.finished_at,COALESCE(t.ordinal,0) AS ordinal,
        COALESCE(r.status,o.status) AS run_status,r.revision AS run_revision,
        {reason} AS waiting_reason,{error_field} AS run_error,o.snapshot AS observer_snapshot,
        p.error AS progress_error,COALESCE({progress_format},{legacy_format},'text/markdown') AS media_type
        FROM research_step_explanation_jobs j
        LEFT JOIN research_steps t ON t.id=j.step_id LEFT JOIN research_runs r ON r.id=j.run_id
        LEFT JOIN research_progress_jobs p ON p.id=j.progress_job_id
        LEFT JOIN research_observer_runs o ON o.run_id=p.run_id WHERE j.id=:id""", {"id": job_id})
    if row is None:
        raise KeyError(job_id)
    run_error = row.pop("run_error")
    observer_snapshot = row.pop("observer_snapshot")
    observer = json.loads(observer_snapshot) if observer_snapshot else {}
    if row["run_revision"] is None:
        revision = observer.get("revision")
        row["run_revision"] = revision if revision is not None else -1
    if row["waiting_reason"] is None:
        row["waiting_reason"] = observer.get("waiting_reason")
    run_error = json.loads(run_error) if run_error is not None else None
    if run_error is None:
        run_error = observer.get("error")
    state = row.pop("state")
    row["status"] = state if state != "running" else {"pending_create": "pending", "completed": "publishing"}.get(row["run_status"], row["run_status"])
    row["job_id"] = row["id"]
    row["partial"] = state != "available"
    row["source_ref"] = {"kind": SOURCE_KIND, "session_id": row["session_id"], "step_id": row["step_id"], "source_version": row["source_version"]}
    progress_error = row.pop("progress_error")
    error = row["error"] or (progress_error if state == "running" else None)
    row["error"] = json.loads(error) if error else run_error if state == "running" else None
    return row


def advance(service, job_id):
    """Deliver/reconcile the existing auxiliary Run and publish its result once."""
    job = service.store.require("research_step_explanation_jobs", job_id)
    if job["state"] != "running" or job["progress_job_id"] is not None:
        return get(service, job_id)
    if not allowance.sync(service, job["session_id"]):
        return get(service, job_id)
    dispatch(service, job["session_id"])
    run = decoded(service.store.require("research_runs", job["run_id"]), "snapshot")
    if run["status"] == "pending_create":
        session = service.store.require("research_sessions", job["session_id"])
        if session["cancelled"]:
            _finish(service, job, "cancelled", "", {"message": "Session cancelled before Run creation"})
        return get(service, job_id)
    if run["status"] not in TERMINAL:
        observe(service, service.gateway.get(run["id"]))
        run = decoded(service.store.require("research_runs", run["id"]), "snapshot")
    if not run["consumed"]:
        if not collect_usage(service, run["id"]):
            return get(service, job_id)
        consume(service, run["id"])
    snapshot = run["snapshot"] or {}
    if run["status"] in TERMINAL:
        text = result_text(snapshot)
        state = "available" if run["status"] == "completed" and text.strip() else "cancelled" if run["status"] == "cancelled" else "failed"
        error = snapshot.get("error")
        if state == "failed" and not error:
            error = {"message": "Explanation Run did not return a complete narrative"}
        _finish(service, job, state, text, error)
    return get(service, job_id)


def _finish(service, job, state, text, error):
    with service.store.transaction(job["session_id"]):
        changed = service.db.execute("""UPDATE research_step_explanation_jobs
            SET state=:state,text=:text,error=:error,finished_at=:finished WHERE id=:id AND state='running'""",
            {"state": state, "text": text, "error": encode(error) if error else None, "finished": now(), "id": job["id"]}).rowcount
        if changed:
            service.store.event(job["session_id"], "step_explanation_finished", {"job_id": job["id"], "run_id": job["run_id"],
                "step_id": job["step_id"], "language": job["language"], "source_version": job["source_version"], "status": state})
            if state == "available":
                from .trace_files import enqueue_explanation
                enqueue_explanation(service, job)


def read(service, session_id, step_id, *, language=None, source_version=None):
    """Latest attempt and last available text per language; exact history on request."""
    service.store.require("research_sessions", session_id)
    step = None if step_id == "initial" else _step(service, session_id, step_id)
    step_id = step["id"] if step else None
    source = spectrum_sources.latest(service, session_id, step_id)
    current_version = source["version"] if source else None
    historical = source_version is not None
    language = _language(language) if language is not None else None
    language_filter = " AND j.language=:language" if language is not None else ""
    version_filter = " AND j.source_version=:version" if historical else ""
    latest_filter = "" if historical else "WHERE position=1 OR (state='available' AND state_position=1)"
    order = "s.source_event DESC,s.created_at DESC,j.created_at DESC,j.id DESC"
    rows = service.store.all(f"""SELECT id FROM (
        SELECT j.id,j.language,j.state,
            ROW_NUMBER() OVER(PARTITION BY j.language ORDER BY {order}) AS position,
            ROW_NUMBER() OVER(PARTITION BY j.language,j.state ORDER BY {order}) AS state_position
        FROM research_step_explanation_jobs j
        JOIN research_step_explanation_sources s ON s.version=j.source_version
        WHERE j.session_id=:session AND {spectrum_sources.OWNER.replace('step_id', 'j.step_id')}
        {version_filter}{language_filter}) AS narratives
        {latest_filter} ORDER BY language,position""",
        {"session": session_id, "step": step_id, "version": source_version,
         "language": language})
    if not historical:
        source_version = current_version
    return {"session_id": session_id, "step_id": step_id, "source_version": source_version,
            "automatic_eligible": source_version == current_version and _spectrum_eligible(service, session_id, step, language),
            "items": [get(service, row["id"]) for row in rows]}


def read_source(service, session_id, step_id, source_version):
    """Exact frozen source, with references to retained full native snapshots."""
    service.store.require("research_sessions", session_id)
    step_id = None if step_id == "initial" else _step(service, session_id, step_id)["id"]
    row = service.store.one("""SELECT payload FROM research_step_explanation_sources
        WHERE session_id=:session AND (step_id=:step OR (step_id IS NULL AND :step IS NULL)) AND version=:version""",
        {"session": session_id, "step": step_id, "version": source_version})
    if row is None:
        raise KeyError(source_version)
    return deepcopy(json.loads(row["payload"]))


def _spectrum_eligible(service, sid, step, language):
    """Only unattempted captured evidence or a new recorded contribution is pending."""
    config = configuration(service, sid)
    if not config["enabled"] or (language is not None and language not in config["languages"]):
        return False
    step_id = step["id"] if step else None
    state = service.store.one("""SELECT scanned_event,pending_sources,native_cursor FROM research_progress_state
        WHERE session_id=:session""", {"session": sid})
    if state is None:
        return False
    pending = [item for item in json.loads(state["pending_sources"]) if not item.get("attempted")]
    from .progress import sources
    batch = sources.collect(service, sid, after_event=state["scanned_event"], limit=64,
                            native_cursor=json.loads(state["native_cursor"]))
    targets = progress_targets(service, sid, [*pending, *batch["items"]])
    return any(item["step_id"] == step_id and (language is None or language in item["languages"])
               for item in targets)
