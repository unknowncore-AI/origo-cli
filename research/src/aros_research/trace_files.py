"""Asynchronous file projections of research revisions and native Run output.

Only source/target IDs and completion revisions enter the domain outbox. The
Harness retains original requests, responses and events. Readable Turn files
use the existing export index in the outbox, without public program sidecars.
Formal records and native output share one Step directory. Inherited Steps live
under their source Session, so a fork cannot overwrite its source Step 1. Trace uses the existing
Session support-area owner independently of a custom cwd. Completed dialogue and
support results use their owner/Run identity;
native output is projected incrementally from its existing event ledger. Guidance
projects exact owner revisions under its declared or canonical Session root.
Historical native work is admitted once, through the same export outbox.
"""
from __future__ import annotations

import json
from hashlib import sha256
from urllib.parse import quote

from .core.store import encode
from .storage.sql import json_int, json_text


def _identity(service, source_step):
    step_id = source_step if isinstance(source_step, str) else source_step["id"]
    row = service.store.one("""SELECT id,session_id,ordinal,status FROM research_steps
        WHERE id=:id""", {"id": step_id})
    if row is None:
        raise KeyError(step_id)
    if row["status"] != "committed":
        raise ValueError("Only committed Steps have trace files")
    return row


def trace_directory(service, session_id):
    """The existing Session support-area mapping; never infer a root from cwd."""
    from .workspace_layout import support_directory
    target = service.store.require("research_sessions", session_id)
    return support_directory(session_id, "trace", session_root=target["session_directory"])


def _stage_directory(service, source_session_id, target_session_id, ordinal):
    root = trace_directory(service, target_session_id)
    if source_session_id != target_session_id:
        root += "/Inherited/" + source_session_id
    return root + (f"/Step-{ordinal:06d}" if ordinal is not None else "/Session")


def _directory(service, step, target_session_id):
    if step.get("id"):
        saved = service.store.one("SELECT payload FROM research_outbox WHERE command_id=:id",
            {"id": f"trace-export:{target_session_id}:{step['id']}"})
        if saved:
            projection = json.loads(saved["payload"]).get("projection") or {}
            if projection.get("directory"):
                return projection["directory"]
            # Keep links to already admitted exports, including interrupted PUTs.
            return f"{trace_directory(service, target_session_id)}/{step['session_id']}-step-{step['ordinal']:06d}"
    return _stage_directory(service, step["session_id"], target_session_id, step["ordinal"])


def _enqueue(service, source_step, target_session_id, suffix=""):
    step = _identity(service, source_step)
    target_session_id = target_session_id or step["session_id"]
    command_id = f"trace-export:{target_session_id}:{step['id']}{suffix}"
    payload = {"step_id": step["id"], "target_session_id": target_session_id}
    return _queue(service, target_session_id, command_id, payload, directory=_directory(service, step, target_session_id))


def _queue(service, target_session_id, command_id, payload, *, directory=None):
    # Creation owns allocation until its new Session is committed. Join that
    # owner transaction; standalone admissions acquire the target Session lock.
    with service.store.transaction(None if service.db.in_transaction else target_session_id):
        from .purge import session_selected
        if session_selected(service, target_session_id):
            return None
        previous = service.store.one("SELECT payload FROM research_outbox WHERE command_id=:id", {"id": command_id})
        if previous is not None:
            saved = json.loads(previous["payload"])
            if "run_id" in payload:
                # Later ledger revisions reuse the first completed observation.
                payload = {**payload, "revision": saved.get("revision")}
            if {key: value for key, value in saved.items() if key != "projection"} != payload:
                raise ValueError("Trace command already identifies another source/target")
        else:
            if directory is not None:
                payload = {**payload, "projection": {"directory": directory}}
            service.store.enqueue(target_session_id, None, "trace_export", payload, command_id)
    return command_id


def enqueue_step(service, source_step, target_session_id=None):
    """Call inside commit/fork's transaction; ID or saved Step row is accepted."""
    return _enqueue(service, source_step, target_session_id)


def enqueue_explanation(service, job):
    # A separate immutable completion command cannot be acknowledged by an
    # earlier Step export already in flight. Both carry only source/target IDs.
    if job["step_id"] is not None:
        return _enqueue(service, job["step_id"], job["session_id"], ":explanation:" + job["id"])
    session_id = job["session_id"]
    return _queue(service, session_id, f"trace-export:{session_id}:explanation:{job['id']}",
                  {"explanation_id": job["id"], "target_session_id": session_id})


def enqueue_memory(service, session_id, revision, *, command_id=None):
    """Queue one published version, or explicitly rebuild its disposable files."""
    if not service.store.one("""SELECT revision FROM research_spirit_memory
            WHERE session_id=:session AND revision=:revision AND job_id IS NOT NULL""",
            {"session": session_id, "revision": revision}):
        raise KeyError((session_id, revision))
    command = f"trace-spirit-memory:{session_id}:{revision}"
    if command_id is not None:
        command += ":rebuild:" + command_id
    return _queue(service, session_id, command, {"memory_revision": revision, "target_session_id": session_id},
                  directory=trace_directory(service, session_id) + "/memory")


def enqueue_progress(service, session_id, job_id):
    return _queue(service, session_id, "progress-export:" + job_id,
                  {"progress_job_id": job_id, "target_session_id": session_id})


def _owner(run):
    actor, kind = run["actor"], run["kind"]
    if actor == "SessionSpirit" and kind in {"spirit", "branch"}:
        return "spirit"
    if kind in {"dialogue", "branch"} and actor in {"Agent1", "Agent2", "Agent3", "Agent4"}:
        return "core"
    if kind == "auxiliary" and actor.split("/", 1)[0] in {"TTCS", "Knowledge"}:
        return actor.split("/", 1)[0].lower()
    if kind == "auxiliary" and actor in {"Memory/Navigator", "Memory/Spirit"}:
        return "memory"
    return None


def _result_body(service, run, result):
    from .context.meta_trace import output_object

    text = "\n\n".join(block["text"] for block in result.get("content", []) if block.get("type") == "text")
    if run["kind"] == "auxiliary":
        return text
    try:
        record = output_object(text)
    except ValueError:
        return text
    method = record.get("Method")
    if not isinstance(method, str) or method not in {"Spirit-Response", "Main-Response"}:
        return text
    parts = []
    reference = record.get("published_message_id")
    if reference:
        from .spirit.publication import _published
        published = _published(service, run, reference)
        if published:
            parts.extend(block["text"] for block in json.loads(published["content"]) if block.get("type") == "text")
    for field, heading in (("message", ""), ("understanding", "Understanding")):
        value = record.get(field)
        if isinstance(value, str) and value.strip():
            parts.append(("## " + heading + "\n\n" if heading else "") + value)
    questions = record.get("open_questions")
    if isinstance(questions, list) and questions:
        parts.append("## Open Questions\n\n" + "\n".join("- " + str(question) for question in questions))
    other = {key: value for key, value in record.items()
             if key not in {"Method", "message", "understanding", "open_questions", "published_message_id"} and value}
    if other:
        parts.append("## Research Records\n\n```json\n" + json.dumps(other, ensure_ascii=False, indent=2) + "\n```")
    return "\n\n".join(parts) or (text if reference is not None else "")


def enqueue_run(service, run):
    """Consume an actual final owner result, never an earlier assistant message."""
    if run["status"] != "completed" or _owner(run) is None:
        return None
    result = (run["snapshot"] or {}).get("result") or {}
    has_media = any(block.get("type") != "text" for block in result.get("content", []))
    if not (_result_body(service, run, result).strip() or has_media or result.get("assets")):
        return None
    payload = {"run_id": run["id"], "target_session_id": run["session_id"], "revision": run["revision"]}
    native = enqueue_native(service, run["snapshot"], run_id=run["id"])
    admitted = service.store.one("SELECT seq,payload FROM research_outbox WHERE command_id=:id", {"id": native}) if native else None
    directory = _native_directory(service, json.loads(admitted["payload"]), admitted["seq"]) if admitted else None
    return _queue(service, run["session_id"], f"trace-run:{run['id']}", payload, directory=directory)


def enqueue_native(service, snapshot=None, *, run_id=None, through_event=None, actor=None,
                   step_id=None, target_session_id=None, rebuild_id=None):
    """Coalesce native output in one existing export command per source/target Run.

    Source owners call this with the event cursor they already observed, inside
    their publication transaction. No model context or tool body enters outbox.
    Independent observer owners can provide their snapshot and explicit actor.
    """
    spec = (snapshot or {}).get("spec") or {}
    run_id = run_id or spec.get("run_id")
    if not run_id:
        raise ValueError("Native trace admission requires its actual Run")
    if snapshot and spec.get("run_id") != run_id:
        raise ValueError("Native trace snapshot belongs to another Run")
    row = service.store.one("SELECT session_id,step_id,actor,status FROM research_runs WHERE id=:id", {"id": run_id})
    domain = spec.get("domain") or {}
    session_id = target_session_id or (row["session_id"] if row else domain.get("session_id"))
    if not session_id:
        return None  # Global work uses its existing owner's declared file root.
    source_session_id = row["session_id"] if row else domain.get("session_id") or session_id
    if domain.get("session_id") not in (None, source_session_id):
        raise ValueError("Native trace snapshot belongs to another Session")
    service.store.require("research_sessions", session_id)
    if through_event is None and snapshot is not None:
        through_event = snapshot.get("last_event_seq")
    if through_event is not None and (type(through_event) is not int or through_event < 0):
        raise ValueError("Native trace event cursor must be nonnegative")
    if step_id is None:
        step_id = (row["step_id"] if row else None) or domain.get("step_id")
    context = service.store.one(f"""SELECT
        {json_text(service.db.dialect, 'checkpoint', 'after_step_id')} AS after_step_id,
        {json_text(service.db.dialect, 'checkpoint', 'purpose')} AS purpose
        FROM research_run_contexts WHERE run_id=:run""", {"run": run_id}) if row else None
    if step_id is None and context:
        step_id = context["after_step_id"]
    if step_id is not None:
        step = service.store.require("research_steps", step_id)
        if step["session_id"] != source_session_id:
            raise ValueError("Native trace Step belongs to another Session")
    if source_session_id != session_id:
        # A fork's existing immutable Step export establishes this exact
        # source/target relationship. A caller cannot retarget arbitrary Runs.
        inherited = step_id and service.store.one("""SELECT command_id FROM research_outbox
            WHERE command_id=:command AND operation='trace_export'""",
            {"command": f"trace-export:{session_id}:{step_id}"})
        if not inherited:
            raise ValueError("Native trace belongs to another Session")
    payload = {"native_run_id": run_id, "target_session_id": session_id,
               "source_session_id": source_session_id,
               "actor": actor or (row["actor"] if row else None) or domain.get("kind") or "Agent",
               "step_id": step_id, "through_event": through_event,
               "initial": bool(context and context["purpose"] == "initial_dialogue")}
    command_id = f"trace-native:{session_id}:{run_id}"
    with service.store.transaction(None if service.db.in_transaction else session_id):
        from .purge import session_selected
        if session_selected(service, session_id):
            return None
        previous = service.store.one("SELECT payload FROM research_outbox WHERE command_id=:id", {"id": command_id})
        if previous:
            saved = json.loads(previous["payload"])
            # First observation fixes the directory's ownership and small Run
            # ordinal. A late completion cannot silently move existing files.
            payload = dict(saved)
            old = saved.get("through_event")
            if through_event is None or old is None:
                payload["through_event"] = through_event
            else:
                payload["through_event"] = max(old, through_event)
            if rebuild_id is not None:
                payload["rebuild_id"] = rebuild_id
            if payload != saved:
                service.db.execute("""UPDATE research_outbox SET payload=:payload,state='pending',error=NULL
                    WHERE command_id=:id""", {"payload": encode(payload), "id": command_id})
        else:
            # Number runs within this stage, not across the service's
            # unrelated outbox traffic. The Session transaction owns allocation.
            dialect = service.db.dialect
            ordinal = json_int(dialect, "payload", "run_ordinal")
            step_ref = json_text(dialect, "payload", "step_id")
            source_ref = json_text(dialect, "payload", "source_session_id")
            previous_ordinal = service.store.one(f"""SELECT MAX({ordinal}) AS ordinal
                FROM research_outbox WHERE session_id=:session AND operation='trace_export'
                AND {source_ref}=:source
                AND ({step_ref}=:step OR ({step_ref} IS NULL AND :step IS NULL))""",
                {"session": session_id, "source": source_session_id, "step": step_id})
            payload["run_ordinal"] = (previous_ordinal["ordinal"] or 0) + 1
            if rebuild_id is not None:
                payload["rebuild_id"] = rebuild_id
            service.store.enqueue(session_id, None, "trace_export", payload, command_id)
    return command_id


def enqueue_session_history(service, session_id, command_id):
    """Explicit, restartable backfill/rebuild; never poll old Runs for discovery."""
    if not command_id or not command_id.strip():
        raise ValueError("Trace history rebuild requires a command identity")
    service.store.require("research_sessions", session_id)
    return _queue(service, session_id, f"trace-history:{session_id}:{command_id}",
                  {"native_history": command_id, "target_session_id": session_id})


def _native_history(service, target_session_id, native_history):
    dialect = service.db.dialect
    rows = service.store.all(f"""SELECT id AS run_id,actor,step_id,created_at,0 AS observer,
        {json_int(dialect, 'control_data', 'snapshot', 'last_event_seq')} AS through_event
        FROM research_runs WHERE session_id=:session AND snapshot IS NOT NULL
        UNION ALL SELECT run_id,CASE role WHEN 'progress' THEN 'Memory/Progress'
        WHEN 'copilot' THEN 'Copilot' ELSE role END AS actor,NULL AS step_id,created_at,1 AS observer,
        NULL AS through_event
        FROM research_observer_runs WHERE session_id=:session AND snapshot IS NOT NULL AND status!='pending_create'
        ORDER BY created_at,run_id""", {"session": target_session_id})
    # Forks already admitted source Step projections. Expand exactly those
    # recorded relationships once; do not copy an inherited context snapshot or
    # inspect unrelated history to infer ownership.
    step_ref = json_text(dialect, 'o.payload', 'step_id')
    rows.extend(service.store.all(f"""SELECT DISTINCT r.id AS run_id,r.actor,r.step_id,r.created_at,0 AS observer,
        {json_int(dialect, 'r.control_data', 'snapshot', 'last_event_seq')} AS through_event
        FROM research_outbox o JOIN research_steps s ON s.id={step_ref}
        JOIN research_runs r ON r.step_id=s.id
        WHERE o.session_id=:session AND o.operation='trace_export' AND s.session_id!=:session
        AND r.snapshot IS NOT NULL ORDER BY r.created_at,r.id""", {"session": target_session_id}))
    seen = set()
    for row in rows:
        if row["run_id"] in seen:
            continue
        seen.add(row["run_id"])
        if row["observer"]:
            original = service.store.one("SELECT snapshot FROM research_observer_runs WHERE run_id=:run",
                                         {"run": row["run_id"]})
            row["through_event"] = json.loads(original["snapshot"]).get("last_event_seq")
        enqueue_native(service, run_id=row["run_id"], actor=row["actor"], step_id=row["step_id"],
                       through_event=row["through_event"], target_session_id=target_session_id,
                       rebuild_id=native_history)
    # Existing completed transports are migrated once by this same explicit
    # history request. New exports already keep their source metadata in owner.
    fields = [json_text(dialect, 'payload', key) for key in ("step_id", "run_id", "memory_revision", "explanation_id")]
    with service.store.transaction(target_session_id):
        service.db.execute(f"""UPDATE research_outbox SET state='pending',error=NULL
            WHERE session_id=:session AND operation='trace_export' AND state='done'
            AND {json_text(dialect, 'payload', 'projection')} IS NULL
            AND {json_text(dialect, 'payload', 'native_run_id')} IS NULL
            AND ({' OR '.join(field + ' IS NOT NULL' for field in fields)})""", {"session": target_session_id})
    return {"source_ref": None, "runs": len(seen)}


def _native_directory(service, payload, seq):
    from . import trace_native
    previous = payload.get("projection") or {}
    if previous.get("directory"):
        return previous["directory"]
    session_id = payload["target_session_id"]
    step_id = payload.get("step_id")
    step = service.store.require("research_steps", step_id) if step_id else None
    if "run_ordinal" in payload:
        stage = (_directory(service, step, session_id) if step else
                 _stage_directory(service, payload["source_session_id"], session_id,
                                  0 if payload.get("initial") else None))
        return stage + "/" + trace_native.name(payload["actor"]) + f"-{payload['run_ordinal']:02d}"
    root = trace_directory(service, session_id)
    inherited = "Inherited/" if payload["source_session_id"] != session_id else ""
    stage = f"Step-{step['ordinal']:06d}" if step else "Step-000000" if payload.get("initial") else "Session"
    return root.rstrip("/") + f"/{inherited}{stage}/" + trace_native.name(payload["actor"]) + f"/Run-{seq:06d}"


def _native_files(service, payload, seq, check):
    from . import trace_native
    session_id = payload["target_session_id"]
    step_id = payload.get("step_id")
    step = service.store.require("research_steps", step_id) if step_id else None
    directory = _native_directory(service, payload, seq)
    previous = payload.get("projection")
    legacy = trace_native.legacy_index(service.gateway, directory, payload["native_run_id"]) if previous is None else None
    result = trace_native.project(service.gateway, directory, payload["native_run_id"],
        payload.get("through_event"), actor=payload["actor"], check=check,
        previous=previous or (legacy["index"] if legacy else None), refresh_readme=bool(legacy),
        rebuild_id=payload.get("rebuild_id"), source={"source_session": payload["source_session_id"],
            "target_session": session_id,
            "step_id": step_id, "step_ordinal": step["ordinal"] if step else None})
    result["legacy_source"] = payload.get("legacy_source") or (legacy["legacy_source"] if legacy else None)
    return result


def _ack_native(service, command, result, check, *, cleaned=False):
    """Commit file progress while preserving a newer coalesced delivery target."""
    admitted = json.loads(command["payload"])
    with service.store.transaction(command["session_id"]):
        check()
        current = service.store.one("SELECT payload FROM research_outbox WHERE command_id=:id", {"id": command["command_id"]})
        payload = json.loads(current["payload"])
        payload["projection"] = result["index"]
        if result.get("legacy_source"):
            if cleaned:
                payload.pop("legacy_source", None)
            else:
                payload["legacy_source"] = result["legacy_source"]
        through = payload.get("through_event")
        done = (not payload.get("legacy_source") and payload.get("rebuild_id") == admitted.get("rebuild_id")
                and ((through is None and admitted.get("through_event") is None)
                     or through is not None and result["through_event"] >= through))
        state = "done" if done else "pending"
        service.db.execute("""UPDATE research_outbox SET payload=:payload,state=:state,error=NULL
            WHERE command_id=:id""", {"payload": encode(payload), "state": state, "id": command["command_id"]})
    return state


def _awaiting_capture(dialect):
    run = json_text(dialect, "o.payload", "native_run_id")
    return f"""EXISTS (SELECT 1 FROM research_runs r WHERE r.id={run} AND r.session_id=o.session_id
        AND r.kind='core' AND r.status='completed' AND r.consumed=0)"""


def pending(service, *, limit=100, ready_only=False):
    if type(limit) is not int or not 1 <= limit <= 1000:
        raise ValueError("Trace export limit must be in 1..1000")
    ready = f" AND NOT {_awaiting_capture(service.db.dialect)}" if ready_only else ""
    return [row["command_id"] for row in service.store.all(f"""SELECT command_id FROM research_outbox o
        WHERE operation='trace_export' AND state='pending'{ready} ORDER BY seq LIMIT :limit""", {"limit": limit})]


def _files(service, step_id, target_session_id):
    step = _identity(service, step_id)
    directory = _directory(service, step, target_session_id)
    dialect = service.db.dialect
    step = service.store.one(f"""SELECT id,session_id,ordinal,loop_id,role,phase,run_id,committed_at,meta_trace,
        {json_text(dialect, 'checkpoint', 'completed_run_snapshot')} AS native_ref,
        {json_text(dialect, 'checkpoint', 'workspace_snapshot')} AS workspace_ref,
        {json_int(dialect, 'checkpoint', 'goal_revision')} AS goal_revision
        FROM research_steps WHERE id=:id""", {"id": step_id})
    record = json.loads(step["meta_trace"])
    step_ref = f"/v1/research/sessions/{quote(step['session_id'], safe='')}/steps/{quote(step_id, safe='')}"
    source = {"schema": "research-trace-files.v1", "source_session": step["session_id"],
        "target_session": target_session_id, "step_id": step_id, "ordinal": step["ordinal"],
        "loop_id": step["loop_id"], "role": step["role"], "phase": step["phase"],
        "committed_at": step["committed_at"], "goal_revision": step["goal_revision"],
        "run_id": step["run_id"], "step_ref": step_ref,
        "run_ref": "/v1/runs/" + quote(step["run_id"], safe="") if step["run_id"] else None,
        "completed_run_snapshot": json.loads(step["native_ref"]) if step["native_ref"] else None,
        "workspace_snapshot": json.loads(step["workspace_ref"]) if step["workspace_ref"] else None}
    yield directory + "/MetaTrace.json", step["meta_trace"]
    yield directory + "/Deep-Reasoning.md", record["Deep-Reasoning"]
    yield from _explanation_files(service, step["session_id"], step_id, target_session_id, directory)
    yield directory + "/source.json", encode(source)


def _explanation_files(service, source_session_id, step_id, target_session_id, directory):
    step_ref = (f"/v1/research/sessions/{quote(source_session_id, safe='')}/steps/"
                + (quote(step_id, safe="") if step_id is not None else "initial"))
    step_filter = "j.step_id IS NULL" if step_id is None else "j.step_id=:step"
    # Completion order does not order evidence: an old source can finish last.
    # Keep the latest available result independently for each language.
    for job in service.store.all(f"""SELECT * FROM (
            SELECT j.id,j.language,j.source_version,COALESCE(j.run_id,p.run_id) AS run_id,
            j.text,j.finished_at,s.source_event,ROW_NUMBER() OVER(PARTITION BY j.language
                ORDER BY s.source_event DESC,s.created_at DESC,j.created_at DESC,j.id DESC) AS position
            FROM research_step_explanation_jobs j
            JOIN research_step_explanation_sources s ON s.version=j.source_version
            LEFT JOIN research_progress_jobs p ON p.id=j.progress_job_id
            WHERE j.session_id=:session AND {step_filter} AND j.state='available') AS narratives
            WHERE position=1 ORDER BY language""",
            {"session": source_session_id, "step": step_id}):
        stem = directory + "/explanation-" + job["language"]
        yield stem + ".md", job["text"]
        yield stem + ".source.json", encode({"schema": "research-explanation-file.v1",
            "source_session": source_session_id, "target_session": target_session_id,
            "step_id": step_id, "job_id": job["id"], "language": job["language"],
            "source_version": job["source_version"], "source_event": job["source_event"],
            "run_id": job["run_id"], "finished_at": job["finished_at"],
            "source_ref": step_ref + "/explanations/source?source_version=" + quote(job["source_version"], safe="")})


def _initial_explanation_files(service, explanation_id, target_session_id):
    job = service.store.require("research_step_explanation_jobs", explanation_id)
    if job["session_id"] != target_session_id or job["step_id"] is not None or job["state"] != "available":
        raise ValueError("Trace explanation no longer identifies a completed initial result")
    directory = _directory(service, {"session_id": job["session_id"], "ordinal": 0}, target_session_id)
    yield from _explanation_files(service, job["session_id"], None, target_session_id, directory)


def _run_files(service, run_id, target_session_id, revision, seq):
    # Harness writes result once at completion. Later budget/receipt revisions
    # do not change it; retain the first completed observation as provenance.
    dialect = service.db.dialect
    run = service.store.one(f"""SELECT id,session_id,step_id,actor,kind,parent_run_id,status,snapshot,
        {json_text(dialect, 'control_data', 'spec', 'domain')} AS domain
        FROM research_runs WHERE id=:id""", {"id": run_id})
    if run is None:
        raise KeyError(run_id)
    if run["session_id"] != target_session_id or run["status"] != "completed" or _owner(run) is None:
        raise ValueError("Trace Run no longer identifies the completed owner result")
    root = trace_directory(service, target_session_id)
    owner = _owner(run)
    command = service.store.one("SELECT payload FROM research_outbox WHERE command_id=:id",
                                {"id": f"trace-run:{run_id}"})
    projection = (json.loads(command["payload"]).get("projection") or {}) if command else {}
    directory = projection.get("directory") or f"{root}/{owner}/run-{seq:06d}"
    result = json.loads(run.pop("snapshot"))["result"]
    body = _result_body(service, run, result)
    if body.strip():
        yield directory + "/Response.md", body
    yield directory + "/Result.json", json.dumps(result, ensure_ascii=False, indent=2) + "\n"
    run_ref = "/v1/runs/" + quote(run_id, safe="")
    from .trace_views import runs
    context = runs(service, target_session_id, run_id=run_id)[0]
    yield directory + "/source.json", encode({"schema": "research-owner-trace.v1", "owner": owner,
        "source_session": run["session_id"], "target_session": target_session_id,
        "step_id": run["step_id"], "run_id": run_id, "actor": run["actor"], "kind": run["kind"],
        "parent_run_id": run["parent_run_id"], "domain": json.loads(run["domain"]),
        **{key: context[key] for key in ("purpose", "after_step_id", "terminal_review", "owner_ref")},
        "completed_revision": revision, "status": run["status"],
        "run_ref": run_ref, "events_ref": run_ref + "/events",
        "support_results_ref": "/v1/research/sessions/" + quote(target_session_id, safe="")
            + "/support-results?origin_run_id=" + quote(run_id, safe="")})


def _memory_files(service, memory_revision, target_session_id, *, directory=None):
    from .spirit.memory_feedback import reference

    memory = service.store.one("""SELECT revision,run_id,job_id,through_event,content,source_cut,artifacts,created_at
        FROM research_spirit_memory WHERE session_id=:session AND revision=:revision AND job_id IS NOT NULL""",
        {"session": target_session_id, "revision": memory_revision})
    if memory is None:
        raise KeyError((target_session_id, memory_revision))
    root = trace_directory(service, target_session_id)
    stem = f"{directory}/Spirit-{memory_revision:06d}" if directory else None
    memory_path = stem + ".md" if stem else f"{root}/spirit/memory/revision-{memory_revision:06d}/Memory.md"
    source_path = stem + ".source.json" if stem else f"{root}/spirit/memory/revision-{memory_revision:06d}/source.json"
    yield memory_path, json.loads(memory["content"])["memory"]
    yield source_path, encode({"schema": "session-spirit-memory-trace.v1",
        "source_session": target_session_id, "target_session": target_session_id,
        "revision": memory_revision, "run_id": memory["run_id"], "job_id": memory["job_id"],
        "through_event": memory["through_event"], "created_at": memory["created_at"],
        "source_cut": json.loads(memory["source_cut"]), "artifacts": json.loads(memory["artifacts"]),
        "memory_ref": reference(target_session_id, memory["job_id"], memory_revision),
        "run_ref": "/v1/runs/" + quote(memory["run_id"], safe="") if memory["run_id"] else None})


def file_lock(service, session_id, *, blocking=True):
    from .storage.locks import operation_lock
    target = service.db.target
    path = target.local_path.with_suffix(".trace-files") / session_id
    return operation_lock(target, path, "research-trace-files", session_id, blocking=blocking)


def advance(service, command_id, *, blocking=True):
    """PUT deterministic files outside SQL; acknowledge only a complete export."""
    from .purge import session_selected
    from .storage.locks import OperationBusy
    row = service.store.one("SELECT session_id FROM research_outbox WHERE command_id=:id AND operation='trace_export'",
                            {"id": command_id})
    if row is None:
        return None
    acquired = False
    try:
        with file_lock(service, row["session_id"], blocking=blocking) as check:
            acquired = True
            if session_selected(service, row["session_id"]):
                return None
            return _advance(service, command_id, check)
    except OperationBusy:
        if acquired or blocking:
            raise
        return None


_SOURCE_SCHEMAS = {
    "research-trace-files.v1": ("source_session", "target_session", "step_id"),
    "research-owner-trace.v1": ("source_session", "target_session", "run_id"),
    "session-spirit-memory-trace.v1": ("source_session", "target_session", "revision"),
    "research-explanation-file.v1": ("source_session", "target_session", "job_id"),
}


def _transport_source(path, text, request):
    if not (path.endswith("/source.json") or path.endswith(".source.json")):
        return None
    try:
        source = json.loads(text)
    except ValueError:
        return None
    if not isinstance(source, dict) or source.get("schema") not in _SOURCE_SCHEMAS:
        return None
    if source.get("target_session") != request["target_session_id"]:
        raise ValueError("Trace source projection belongs to another target")
    return source


def _legacy_transport(gateway, path, expected):
    try:
        text = gateway.read_text(path)
    except (FileNotFoundError, KeyError):
        return None
    except Exception as error:
        if getattr(error, "status", None) == 404:
            return None
        raise
    try:
        source = json.loads(text)
    except ValueError:
        return None
    # Older generated versions may omit an optional source field. An added or
    # changed field is an authored edit, so the existing file is preserved.
    if (not isinstance(source, dict) or source.get("schema") != expected["schema"]
            or not all(key in source and source[key] == expected[key] for key in _SOURCE_SCHEMAS[expected["schema"]])
            or not all(key in expected and value == expected[key] for key, value in source.items())):
        return None
    return {"path": path, "sha256": sha256(text.encode()).hexdigest()}


def _save_sources(service, command, sources, legacy, check, *, done=False, source_ref=None):
    with service.store.transaction(command["session_id"]):
        check()
        row = service.store.one("SELECT payload FROM research_outbox WHERE command_id=:id", {"id": command["command_id"]})
        payload = json.loads(row["payload"])
        projection = dict(payload.get("projection") or {})
        projection["sources"] = {**projection.get("sources", {}), **sources}
        pending = {**projection.get("legacy_sources", {}), **legacy}
        for ordinal, (path, old) in enumerate(pending.items(), 1):
            if "command_id" not in old:
                pending[path] = {**old, "command_id": f"trace-source-migration:{command['seq']}:{ordinal}"}
        projection["legacy_sources"] = {} if done else pending
        payload["projection"] = projection
        service.db.execute("""UPDATE research_outbox SET payload=:payload,state=:state,error=NULL
            WHERE command_id=:id""", {"id": command["command_id"], "payload": encode(payload),
            "state": "done" if done else "pending"})
        if done:
            request = {key: value for key, value in payload.items() if key != "projection"}
            service.store.event(command["session_id"], "trace_exported", {**request,
                "command_id": command["command_id"], "source_ref": source_ref})
    return projection


def _advance(service, command_id, check):
    command = service.store.one(f"""SELECT command_id,seq,session_id,state,payload,
        {_awaiting_capture(service.db.dialect)} AS awaiting_capture FROM research_outbox o
        WHERE command_id=:id AND operation='trace_export'""", {"id": command_id})
    if command is None:
        raise KeyError(command_id)
    if command["state"] != "pending":
        return {"command_id": command_id, "state": command["state"]}
    if command["awaiting_capture"]:
        return None
    payload = json.loads(command["payload"])
    request = {key: value for key, value in payload.items() if key != "projection"}
    sources = {}
    legacy = dict((payload.get("projection") or {}).get("legacy_sources") or {})
    path = None
    try:
        if "native_run_id" in payload:
            result = _native_files(service, payload, command["seq"], check)
            state = _ack_native(service, command, result, check)
            if result.get("legacy_source"):
                from .trace_native import remove_legacy
                remove_legacy(service.gateway, result["legacy_source"], f"trace-index-migration:{command['seq']}")
                state = _ack_native(service, command, result, check, cleaned=True)
            return {"command_id": command_id, "state": state}
        elif "native_history" in payload:
            result = _native_history(service, **request)
            files = ()
            path = result["source_ref"]
        elif "guidance" in payload:
            from .guidance_trace import files as guidance_files
            files = guidance_files(service, **request)
        elif "memory_revision" in payload:
            files = _memory_files(service, **request, directory=(payload.get("projection") or {}).get("directory"))
        elif "progress_job_id" in payload:
            from .progress.files import render
            files = render(service, **request)
        elif "run_id" in payload:
            files = _run_files(service, **request, seq=command["seq"])
        elif "explanation_id" in payload:
            files = _initial_explanation_files(service, **request)
        else:
            files = _files(service, payload["step_id"], payload["target_session_id"])
        for candidate, text in files:
            source = _transport_source(candidate, text, request)
            if source is not None:
                sources[candidate] = source
                if candidate not in (payload.get("projection") or {}).get("sources", {}):
                    old = _legacy_transport(service.gateway, candidate, source)
                    if old:
                        legacy[candidate] = old
                continue
            path = candidate
            service.gateway.write_text(path, text)
            check()
        if sources or legacy:
            from .trace_native import remove_legacy
            projection = _save_sources(service, command, sources, legacy, check)
            for old in projection["legacy_sources"].values():
                remove_legacy(service.gateway, old, old["command_id"])
            _save_sources(service, command, sources, legacy, check, done=True, source_ref=path)
            return {"command_id": command_id, "state": "done"}
    except Exception as error:
        with service.store.transaction(command["session_id"]):
            check()
            service.db.execute("""UPDATE research_outbox SET error=:error
                WHERE command_id=:id AND state='pending'""", {"error": str(error), "id": command_id})
        raise
    with service.store.transaction(command["session_id"]):
        check()
        changed = service.db.execute("""UPDATE research_outbox SET state='done',error=NULL
            WHERE command_id=:id AND state='pending' AND payload=:payload""",
            {"id": command_id, "payload": command["payload"]}).rowcount
        if changed and "native_run_id" not in payload:
            service.store.event(command["session_id"], "trace_exported", {**request, "command_id": command_id,
                "source_ref": path})
    return {"command_id": command_id, "state": "done" if changed else "pending"}
