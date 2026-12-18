"""Same-Run context recovery for observers; their owner schedules the work."""
from __future__ import annotations

from copy import deepcopy
from contextlib import closing

from ..auxiliary_recovery import at_capacity, continuation_for, follow_parent, memory_target, route
from ..continuation import CONTEXT_REASONS, planning_fingerprint
from ..database import connect, migrate
from ..external_tools import ExternalTools
from ..ttcs._runs import TERMINAL, Conflict, NotReady, digest
from ..storage.heads import HEADS
from .tools import research_read


PREFIX = "observer-context:"


def _latest(application, run_id, checkpoint):
    if not application.has_domain("continuation"):
        return checkpoint.get("context_job_id")
    # Recover a job accepted before the observer checkpoint was saved. Its
    # original owner journal also retains stop/resume commands and revisions.
    # File creation can precede the Continuation owner's first schema commit.
    # Use its existing serialized initialization before reading its journal.
    with closing(connect(application.db_target("continuation"))) as db:
        migrate(db, HEADS["continuation"])
        row = db.execute("""SELECT job_id FROM continuation_jobs
            WHERE run_id=:run AND job_id LIKE 'observer-context:%' ORDER BY rowid DESC LIMIT 1""",
            {"run": run_id}).fetchone()
    return row[0] if row else checkpoint.get("context_job_id")


def _submission(snapshot, checkpoint):
    model, fallbacks = route(snapshot)
    user_ids = {message["message_id"] for message in snapshot["messages"] if message["role"] == "user"}
    return {"run_id": snapshot["spec"]["run_id"], "model": model, "fallback_models": fallbacks,
            "budget": snapshot["spec"].get("budget", {}), "memory_target_tokens": memory_target(model),
            # The caller identifies only its own injected history. Human input
            # is otherwise protected verbatim by ContinuationService.
            "derived_message_ids": sorted(set(checkpoint.get("derived_message_ids", ())) & user_ids)}


def _result(continuation, job, snapshot, checkpoint, *, status=None, error=None):
    native = continuation.organizer_snapshot(job["job_id"])
    checkpoint["context_job_id"] = job["job_id"]
    checkpoint["context_recovery"] = {
        "job_id": job["job_id"], "status": status or job["status"],
        "organizer": job.get("organizer"),
        "error": error if error is not None else job.get("error") or (native or {}).get("error"),
    }
    return snapshot, checkpoint


def _resume(continuation, job, snapshot, checkpoint):
    job_id, run_id = job["job_id"], job["run_id"]
    owner = continuation.owner_state(job_id)
    if owner.get("state") == "resumed":
        return _result(continuation, job, snapshot, checkpoint, status="resumed")
    if snapshot.get("context_source_ref") != job["source_ref"]:
        return _result(continuation, job, snapshot, checkpoint, status="stale")
    if snapshot["status"] in {"ready", "running"}:
        continuation.owner_state(job_id, changes={"state": "resumed"})
        return _result(continuation, job, snapshot, checkpoint, status="resumed")
    if not at_capacity(snapshot) or owner.get("resume_error"):
        return _result(continuation, job, snapshot, checkpoint, status="held", error=owner.get("resume_error"))
    command = owner.get("resume_command")
    if command is None:
        # Adoption authorizes exactly this revision. A later human pause,
        # input or model update cannot acquire a newly generated resume command.
        command = {"command_id": PREFIX + "resume:" + digest(job_id),
                   "expected_revision": job["receipt"]["revision"]}
        continuation.owner_state(job_id, changes={"resume_command": command}, expected={"resume_command": None})
    try:
        continuation.gateway.control(run_id, "resume", **command)
    except Exception as error:
        if getattr(error, "status", None) != 409:
            raise
        detail = getattr(error, "error", None) or str(error)
        continuation.owner_state(job_id, changes={"resume_error": detail})
        return _result(continuation, job, continuation.gateway.get(run_id), checkpoint, status="held", error=detail)
    continuation.owner_state(job_id, changes={"state": "resumed"})
    # A replayed receipt can precede a later human stop; return current state.
    return _result(continuation, job, continuation.gateway.get(run_id), checkpoint, status="resumed")


def recover(application, service, snapshot, checkpoint):
    """Return native state and an updated observer checkpoint, without scheduling.

    Session research pause/budget is not an observer control. The observer Run's
    own pause/cancel follows the shared parent-control journal. Error projections
    stay in checkpoint.context_recovery; native errors are never rewritten.
    Transport/publication failures propagate for the caller's ordinary retry.
    """
    if snapshot["spec"]["domain"]["kind"] != "observer":
        raise ValueError("Observer recovery requires an observer Run")
    checkpoint = deepcopy(checkpoint)
    run_id = snapshot["spec"]["run_id"]
    job_id = _latest(application, run_id, checkpoint)
    if job_id is None and not at_capacity(snapshot):
        return snapshot, checkpoint
    continuation = continuation_for(application)
    job = continuation.get(job_id) if job_id else None
    if job and job["run_id"] != run_id:
        raise Conflict("Observer checkpoint identifies another Run's context job")
    if job and not follow_parent(continuation, job_id, snapshot):
        if snapshot["status"] in TERMINAL:
            job = continuation.retire(job_id, "Observer Run is terminal; no further context adoption")
        return _result(continuation, job, service.gateway.get(run_id), checkpoint,
                       status="terminal" if snapshot["status"] in TERMINAL else "held")
    owner = continuation.owner_state(job_id) if job else {}
    if job and job["status"] == "applied" and owner.get("state") != "resumed":
        return _resume(continuation, job, snapshot, checkpoint)
    if not at_capacity(snapshot):
        return _result(continuation, job, snapshot, checkpoint,
                       status="resumed" if owner.get("state") == "resumed" else "held")
    request = _submission(snapshot, checkpoint)
    fingerprint = planning_fingerprint(snapshot, request)
    if owner.get("blocked_plan") == fingerprint:
        return _result(continuation, job, snapshot, checkpoint, status="needs_capacity", error=owner["blocked_error"])
    if job is None or (job["status"] == "applied" and owner.get("state") == "resumed") or (
            job["status"] in {"needs_capacity", "stale", "failed", "cancelled", "invalid_result"}
            and continuation.planning_state(job_id)["fingerprint"] != fingerprint):
        next_id = PREFIX + digest([run_id, fingerprint])
        try:
            prepared = continuation.submit(next_id, **request, start=False)
        except NotReady as error:
            snapshot = service.gateway.get(run_id)
            if not at_capacity(snapshot):
                if job:
                    follow_parent(continuation, job_id, snapshot)
                    return _result(continuation, job, snapshot, checkpoint, status="held")
                return snapshot, checkpoint
            if job is None:
                raise
            # A previously adopted boundary can have no remaining source cut.
            # Remember this actual refusal until its planning inputs change.
            continuation.owner_state(job_id, changes={"blocked_plan": fingerprint, "blocked_error": str(error)})
            return _result(continuation, job, snapshot, checkpoint, status="needs_capacity", error=str(error))
        job, job_id = prepared, prepared["job_id"]
    snapshot = service.gateway.get(run_id)
    if not follow_parent(continuation, job_id, snapshot):
        if snapshot["status"] in TERMINAL:
            job = continuation.retire(job_id, "Observer Run is terminal; no further context adoption")
        return _result(continuation, job, snapshot, checkpoint,
                       status="terminal" if snapshot["status"] in TERMINAL else "held")
    # Bootstrap observers can offer the existing read-only research adapter.
    # Main research handlers are never registered for this organizer.
    reader = ExternalTools(service.gateway, {"research_read": research_read(service)}, state_path=service.db.target)
    try:
        job = continuation.sync(job_id, on_run_observed=reader.advance)
    finally:
        follow_parent(continuation, job_id, service.gateway.get(run_id))
    snapshot = service.gateway.get(run_id)
    if job["ready_for_apply"] and at_capacity(snapshot):
        job = continuation.apply(job_id)
        snapshot = service.gateway.get(run_id)
    if job["status"] == "applied":
        return _resume(continuation, job, snapshot, checkpoint)
    status = "needs_capacity" if (job.get("organizer") or {}).get("waiting_reason") in CONTEXT_REASONS else None
    return _result(continuation, job, snapshot, checkpoint, status=status)
