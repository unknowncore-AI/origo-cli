"""Capacity continuation for owned auxiliary Runs, without a second executor."""
from __future__ import annotations

from .continuation import CONTEXT_REASONS, ContinuationService, _model, planning_fingerprint
from .database import transaction
from .ttcs._runs import TERMINAL, Conflict, digest, encode


ACTORS = frozenset({"Knowledge", "Knowledge/Vision", "TTCS/Generator", "TTCS/Verifier",
                    "TTCS/Reviewer", "TTCS/Integrator"})


def at_capacity(snapshot):
    return snapshot["status"] == "waiting" and snapshot.get("waiting_reason") in CONTEXT_REASONS


def route(snapshot):
    spec = snapshot["spec"]
    return _model(snapshot), [spec["model"], *spec.get("fallback_models", [])][snapshot.get("model_index", 0) + 1:]


def memory_target(model):
    from .context.capacity import output_limit
    capacity, output = model.get("context_window"), output_limit(model)
    target = min(32000, max(1, capacity // 4)) if type(capacity) is int and capacity > 0 else 32000
    return min(target, output) if type(output) is int and output > 0 else target


def continuation_for(application):
    from .knowledge import UniverseClient
    from .context.measurement import measure
    from .universe_adapter import DreamingPublisher
    universe = UniverseClient(application.data_dir / "universe", executable=application.universe_executable,
                              storage=application.storage)
    return ContinuationService(application.db_target("continuation"), application.gateway,
                               DreamingPublisher(universe), token_counter=measure)


def _owner(continuation, job_id, **changes):
    return continuation.owner_state(job_id, changes=changes or None)


def _control_receipt(continuation, job_id, run_id, field, action, command):
    try:
        receipt = continuation.gateway.control(run_id, action, **command)
    except Exception as error:
        if getattr(error, "status", None) != 409:
            raise
        continuation.owner_state(job_id, changes={field: None}, expected={field: command})
        return False
    changes = {field: None}
    if action == "pause":
        changes["pause_revision"] = receipt["revision"]
        changes["pause_event"] = receipt["last_event_seq"]
    elif action == "resume":
        changes["pause_revision"] = None
        changes["pause_event"] = None
    continuation.owner_state(job_id, changes=changes, expected={field: command})
    return True


def _same_pause(continuation, job_id, organizer, owner):
    if organizer["status"] != "paused":
        return False
    revision = owner["pause_revision"]
    if organizer["revision"] == revision:
        return True
    gateway, run_id = continuation.gateway, organizer["run_id"]
    cursor = owner.get("pause_event")
    if cursor is None:
        try:
            receipt = gateway.control(run_id, "pause",
                f"auxiliary-context-control:{job_id}:{revision - 1}:pause", expected_revision=revision - 1)
        except Exception as error:
            if getattr(error, "status", None) != 409:
                raise
            return False
        if receipt["revision"] != revision:
            return False
        cursor = receipt["last_event_seq"]
        continuation.owner_state(job_id, changes={"pause_event": cursor}, expected={"pause_revision": revision})
    events = getattr(gateway, "iter_events", gateway.events)(run_id, after=cursor)
    through = organizer["last_event_seq"]
    try:
        for event in events:
            if event["seq"] > through:
                break
            if event["kind"] == "status_changed":
                return False
            cursor = event["seq"]
    finally:
        close = getattr(events, "close", None)
        if close is not None:
            close()
    return cursor == through


def follow_parent(continuation, job_id, snapshot, *, held=False):
    """Mirror a source's explicit stop, never release an independent pause."""
    spec = continuation.organizer_spec(job_id)
    stopped = held or snapshot["status"] == "paused" or snapshot["status"] in TERMINAL
    if spec is None:
        return not stopped
    gateway = continuation.gateway
    try:
        organizer = gateway.state(spec["run_id"])
    except Exception as error:
        if not isinstance(error, KeyError) and getattr(error, "status", None) != 404:
            raise
        return not stopped
    owner = _owner(continuation, job_id)
    # Recover accepted commands before interpreting a later source control.
    # Otherwise a lost pause reply followed by source resume strands the organizer.
    for field, action in (("pause_command", "pause"), ("organizer_resume", "resume"), ("organizer_cancel", "cancel")):
        if owner.get(field):
            _control_receipt(continuation, job_id, spec["run_id"], field, action, owner[field])
            owner = _owner(continuation, job_id)
            organizer = gateway.state(spec["run_id"])
    action = "cancel" if snapshot["status"] in TERMINAL else "pause" if stopped else None
    if action is None and owner.get("pause_revision") is not None and at_capacity(snapshot):
        action = "resume"
    if action and organizer["status"] not in TERMINAL:
        if action == "pause" and organizer["status"] == "paused" and not owner.get("pause_command"):
            return False
        if action == "resume" and not owner.get("organizer_resume") and not _same_pause(continuation, job_id, organizer, owner):
            return False
        field = "pause_command" if action == "pause" else "organizer_resume" if action == "resume" else "organizer_cancel"
        command = owner.get(field)
        if command is None:
            command = {"command_id": f"auxiliary-context-control:{job_id}:{organizer['revision']}:{action}",
                       "expected_revision": organizer["revision"]}
            continuation.owner_state(job_id, changes={field: command}, expected={field: None})
        if not _control_receipt(continuation, job_id, spec["run_id"], field, action, command):
            if action == "cancel":
                raise Conflict("Organizer changed before cancellation; retry the terminal owner observation")
            return False
    return not stopped


class AuxiliaryRecovery:
    """Non-Session owner. Its receipts share the existing continuation journal.

    Call advance from the domain's observation path, including explicit controls.
    The source Run and the native budget ledger remain authoritative. Original
    messages are archived by update_context; memory and coverage live in Universe.
    """

    def __init__(self, continuation):
        self.continuation, self.gateway = continuation, continuation.gateway

    def _allowance(self, snapshot):
        spec = snapshot["spec"]
        if not spec.get("budget_group_id"):
            group = "auxiliary-budget-" + digest([spec["scope"], spec["run_id"]])
            try:
                self.gateway.budget_group(group)
            except Exception as error:
                if not isinstance(error, KeyError) and getattr(error, "status", None) != 404:
                    raise
                self.gateway.update_budget_group(group, spec["scope"], spec.get("budget", {}).get("max_total_tokens"),
                                                 group + ":create", expected_revision=0)
            self.gateway.bind_budget_group(group, [spec["run_id"]], group + ":bind")
            snapshot = self.gateway.get(spec["run_id"])
        return snapshot

    def _submission(self, snapshot, actor):
        model, fallbacks = route(snapshot)
        sources, retained = [], []
        if actor in {"Knowledge", "Knowledge/Vision"}:
            from .knowledge.context_sources import recovery_sources
            sources, retained = recovery_sources(snapshot)
        return {"run_id": snapshot["spec"]["run_id"], "model": model, "fallback_models": fallbacks,
                "budget": snapshot["spec"].get("budget", {}), "memory_target_tokens": memory_target(model),
                "derived_message_ids": sources, "retained_messages": retained}

    def advance(self, snapshot, actor):
        if actor not in ACTORS or snapshot["spec"]["domain"].get("session_id"):
            raise ValueError("Standalone recovery requires an owned Knowledge or TTCS Run without a Session")
        continuation, run_id = self.continuation, snapshot["spec"]["run_id"]
        with transaction(continuation.path) as db:
            row = db.execute("SELECT job_id FROM continuation_jobs WHERE run_id=:run AND job_id LIKE 'auxiliary-context:%' ORDER BY rowid DESC LIMIT 1",
                             {"run": run_id}).fetchone()
        job = continuation.get(row[0]) if row else None
        retry_from, reuse_draft = None, False
        if job:
            owner = _owner(continuation, job["job_id"])
            if owner.get("state") == "resumed" and at_capacity(snapshot):
                job = None
            elif job["status"] == "needs_capacity" and at_capacity(snapshot):
                state = continuation.planning_state(job["job_id"])
                current = planning_fingerprint(snapshot, self._submission(snapshot, actor))
                if state["status"] == "needs_capacity" and current != state["fingerprint"]:
                    retry_from, reuse_draft = job["job_id"], state["has_draft"]
                    job = None
        if job is None:
            if not at_capacity(snapshot):
                return None
            snapshot = self._allowance(snapshot)
            if not at_capacity(snapshot):
                return None
            submission = self._submission(snapshot, actor)
            job_id = "auxiliary-context:" + digest([run_id, snapshot.get("context_version", 0),
                snapshot.get("turn_count", 0), submission["model"], submission["fallback_models"]])
            if retry_from:
                job_id += ":plan:" + planning_fingerprint(snapshot, submission)
            if reuse_draft:
                submission["reuse_draft_from"] = retry_from
            job = continuation.submit(job_id, **submission, start=False)
            _owner(continuation, job_id, actor=actor)
        job_id = job["job_id"]
        state = self.gateway.state(run_id)
        if not follow_parent(continuation, job_id, state):
            if state["status"] in TERMINAL:
                job = continuation.retire(job_id, "Auxiliary source Run is terminal; no further context adoption")
            return {**job, "recovery_status": "terminal" if state["status"] in TERMINAL else "held"}
        if job["status"] == "applied":
            return self._resume(job, self.gateway.get(run_id))
        if not at_capacity(state):
            return {**job, "recovery_status": "held"}
        try:
            job = continuation.sync(job_id)
        finally:
            follow_parent(continuation, job_id, self.gateway.state(run_id))
        state = self.gateway.state(run_id)
        if job["ready_for_apply"] and at_capacity(state):
            job = continuation.apply(job_id)
        if job["status"] == "applied":
            return self._resume(job, self.gateway.get(run_id))
        organizer = job.get("organizer") or {}
        status = "needs_capacity" if organizer.get("waiting_reason") in CONTEXT_REASONS else job["status"]
        return {**job, "recovery_status": status}

    def _resume(self, job, snapshot):
        continuation, job_id = self.continuation, job["job_id"]
        owner = _owner(continuation, job_id)
        if owner.get("state") == "resumed":
            return {**job, "recovery_status": "resumed"}
        if snapshot.get("context_source_ref") != job["source_ref"]:
            return {**job, "recovery_status": "stale"}
        if snapshot["status"] in {"ready", "running"} or snapshot["status"] in TERMINAL:
            _owner(continuation, job_id, state="resumed")
            return {**job, "recovery_status": "resumed"}
        if not at_capacity(snapshot):
            return {**job, "recovery_status": "held"}
        command = owner.get("resume_command")
        if command is None:
            command = {"command_id": "auxiliary-context-resume:" + digest([job_id, snapshot["revision"]]),
                       "expected_revision": snapshot["revision"]}
            _owner(continuation, job_id, resume_command=command)
        try:
            self.gateway.control(job["run_id"], "resume", **command)
        except Exception as error:
            if getattr(error, "status", None) != 409:
                raise
            _owner(continuation, job_id, resume_command=None)
            return {**job, "recovery_status": "held"}
        _owner(continuation, job_id, state="resumed")
        return {**job, "recovery_status": "resumed"}
