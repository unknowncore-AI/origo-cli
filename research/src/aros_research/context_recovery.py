"""Session-owned context organization and same-Run resume delivery."""
from copy import deepcopy
import json

from .core.models import resolve, validate_model
from .core.service import TERMINAL
from .core.store import encode, identity, now
from .storage.sql import json_text
from .continuation import CONTEXT_REASONS, planning_fingerprint, same_message as _same_message
from .auxiliary_recovery import ACTORS, at_capacity, continuation_for, follow_parent, memory_target, route
from .spirit.dialogue import control_epoch
from .ttcs import Conflict, NotReady

DERIVED = {"context-history", "context-retrieved-history", "context-step-events",
           "context-spirit", "context-shared-memory", "context-runtime", "context-knowledge-map"}
PENDING = ("pending", "organizing", "resume_pending")
SESSION_AUXILIARY_ACTORS = ACTORS | {"Memory/Navigator"}


def _status(state, job):
    organizer = (job or {}).get("organizer") or {}
    return "held" if state in {"pending", "organizing"} and organizer.get("status") == "paused" else state


class ContextBoundaryUnavailable(NotReady):
    pass


class ContextRecovery:
    def __init__(self, application, service):
        self.app, self.service = application, service

    def require_configured(self):
        if not self.app.universe_executable:
            from .api import ApiError
            raise ApiError(503, "not_configured", "Context recovery requires Universe publication")

    def continuation(self):
        self.require_configured()
        return continuation_for(self.app)

    def _row(self, job_id):
        row = self.service.store.one("""SELECT q.*,r.actor,r.kind FROM research_context_requests q
            LEFT JOIN research_runs r ON r.id=q.run_id WHERE q.id=:id""", {"id": job_id})
        if row is None:
            raise KeyError(job_id)
        return row

    def _view(self, row, *, detail=True):
        job = json.loads(row["job"]) if row["job"] else None
        if job and not detail:
            job = {key: value for key, value in job.items() if key != "memory"}
        return {"job_id": row["id"], "session_id": row["session_id"], "run_id": row["run_id"],
                "actor": row["actor"],
                "status": _status(row["state"], job), "continuation": job, "error": row["error"],
                "control_epoch": row["control_epoch"], "created_at": row["created_at"],
                "updated_at": row["updated_at"]}

    def get(self, session_id, job_id):
        row = self._row(job_id)
        if row["session_id"] != session_id:
            raise KeyError(job_id)
        return self._view(row)

    def list(self, session_id, *, limit=100):
        self.service.store.require("research_sessions", session_id)
        if type(limit) is not int or not 1 <= limit <= 1000:
            raise ValueError("context job limit must be in 1..1000")
        rows = self.service.store.all("""SELECT q.*,r.actor FROM research_context_requests q
            LEFT JOIN research_runs r ON r.id=q.run_id WHERE q.session_id=:session ORDER BY q.seq DESC LIMIT :limit""",
                                      {"session": session_id, "limit": limit})
        return {"items": [self._view(row, detail=False) for row in rows]}

    def pending_ids(self):
        return [row["id"] for row in self.service.store.all(
            "SELECT id FROM research_context_requests WHERE state IN ('pending','organizing','resume_pending') ORDER BY seq")]

    def _memory_run(self, run):
        return run["kind"] == "auxiliary" and run["actor"] == "Memory/Spirit" and self.service.store.one(
            "SELECT id FROM research_spirit_memory_jobs WHERE run_id=:run AND session_id=:session",
            {"run": run["id"], "session": run["session_id"]}) is not None

    @staticmethod
    def _auxiliary_run(run):
        return run["kind"] == "auxiliary" and run["actor"] in SESSION_AUXILIARY_ACTORS

    def _branch_run(self, run):
        return run["kind"] == "branch" and self.service.store.one(
            """SELECT id FROM research_branches WHERE run_id=:run
                AND session_id=:session AND status='running'""",
            {"run": run["id"], "session": run["session_id"]}) is not None

    def automatic(self, session_id, *, run_id=None):
        """Organize an eligible owner at its recorded capacity boundary."""
        if not self.app.universe_executable:
            return []
        session = self.service.store.require("research_sessions", session_id)
        if session["paused"] or session["cancelled"]:
            return []
        from .context_controls import renew
        renew(self, session_id, run_id=run_id)
        target = None
        result = []
        reason = json_text(self.service.db.dialect, "control_data", "snapshot", "waiting_reason")
        actors = {f"actor{index}": actor for index, actor in enumerate(sorted(SESSION_AUXILIARY_ACTORS | {"Memory/Spirit"}))}
        actor_sql = ",".join(":" + key for key in actors)
        selected = " AND id=:run" if run_id else ""
        for run in self.service.store.all(f"""SELECT id,session_id,kind,actor FROM research_runs WHERE session_id=:session AND consumed=0
            AND (kind IN ('core','spirit','dialogue','branch') OR (kind='auxiliary' AND actor IN ({actor_sql}))) AND status='waiting'
            AND {reason} IN ('context_limit','context_refresh'){selected}""",
                {"session": session_id, **actors, **({"run": run_id} if run_id else {})}):
            if self._decision_holds(run["id"]):
                continue
            if run["kind"] == "branch" and not self._branch_run(run):
                continue
            if self.service.store.one("SELECT id FROM research_branches WHERE source_run_id=:run AND status!='merged'", {"run": run["id"]}):
                continue
            if self.service.store.one("SELECT id FROM research_context_requests WHERE run_id=:run AND state IN ('pending','organizing','resume_pending')", {"run": run["id"]}):
                continue
            run = self.service.store.require("research_runs", run["id"])
            snapshot = json.loads(run["snapshot"])
            if run["actor"] == "Memory/Navigator":
                from .long_memory.agent import has_work
                # Untouched raw inputs are still repartitioned by Navigator.
                # Once tools have run, continue that Run and retain its work.
                if not has_work(snapshot):
                    continue
            from .ttcs._runs import digest
            command_id = "auto-context:" + digest([run["id"], snapshot.get("context_source_ref")])
            if self._auxiliary_run(run):
                run_target = memory_target(route(snapshot)[0])
            elif self._memory_run(run):
                context = self.service.store.one("SELECT checkpoint FROM research_run_contexts WHERE run_id=:run", {"run": run["id"]})
                run_target = json.loads(context["checkpoint"])["memory_target_tokens"]
            else:
                if target is None:
                    target = memory_target(resolve(self.service, session_id, "SessionSpirit")[0])
                run_target = target
            retry_from = None
            if self.service.store.one("SELECT id FROM research_commands WHERE id=:command", {"command": command_id}):
                job_id = json_text(self.service.db.dialect, "c.result", "job_id")
                failed = self.service.store.one(f"""SELECT r.id,r.state,r.submission,r.job FROM research_context_requests r
                    JOIN research_commands c ON r.id={job_id}
                    WHERE r.session_id=:session AND r.run_id=:run
                    AND (c.id=:command OR c.id LIKE :attempt) ORDER BY r.seq DESC LIMIT 1""",
                    {"session": session_id, "run": run["id"], "command": command_id,
                     "attempt": command_id + ":plan:%"})
                if failed is None or failed["state"] not in {"needs_capacity", "rejected"}:
                    continue
                submission = self._submission(run, snapshot, memory_target_tokens=run_target)
                current = planning_fingerprint(snapshot, submission)
                retain = (failed["state"] == "rejected" and not failed["job"]
                          and self.continuation().can_retain_initial_context(snapshot))
                planned_command = command_id + ":plan:" + current + (":retain" if retain else "")
                if self.service.store.one("SELECT id FROM research_commands WHERE id=:command", {"command": planned_command}):
                    continue
                if failed["state"] == "rejected":
                    if failed["job"]:
                        continue
                    if (not retain and current == planning_fingerprint(snapshot, json.loads(failed["submission"]))
                            and not self.continuation().remaining_source_ids(snapshot, submission)):
                        continue
                else:
                    state = self.continuation().planning_state(failed["id"])
                    if state["status"] != "needs_capacity" or current == state["fingerprint"]:
                        continue
                    retry_from = failed["id"]
                command_id = planned_command
            try:
                result.append(self.request(session_id, run_id=run["id"], memory_target_tokens=run_target,
                                           command_id=command_id, _retry_from=retry_from))
            except ContextBoundaryUnavailable:
                continue
        return result

    def _derived(self, run, snapshot):
        return self._source_context(run, snapshot)[0]

    def _source_context(self, run, snapshot):
        if self._auxiliary_run(run):
            if run["actor"] in {"Knowledge", "Knowledge/Vision"}:
                from .knowledge.context_sources import recovery_sources
                return recovery_sources(snapshot)
            if run["actor"] == "Memory/Navigator":
                from .long_memory import LongMemoryService
                from .long_memory.agent import source_message_ids
                declared = []
                if self.app.has_domain("long_memory"):
                    navigator = LongMemoryService(self.app.db_target("long_memory"), self.service.gateway, None)
                    try:
                        declared = navigator.source_messages(snapshot["spec"]["run_id"])
                    except KeyError:
                        pass
                return source_message_ids(snapshot, declared, matches=_same_message), []
            # Other delegated goals are not Main checkpoint views.
            return [], []
        saved = self.service.store.one("SELECT checkpoint FROM research_run_contexts WHERE run_id=:run", {"run": run["id"]})
        if saved is None and self._branch_run(run):
            saved = self.service.store.one("SELECT checkpoint FROM research_run_contexts WHERE run_id=:run",
                                           {"run": run["parent_run_id"]})
        if saved is None and run["step_id"]:
            saved = self.service.store.one("SELECT checkpoint FROM research_steps WHERE id=:step", {"step": run["step_id"]})
        checkpoint = json.loads(saved["checkpoint"]) if saved else {}
        messages = checkpoint.get("messages", [])
        derived = set(checkpoint.get("derived_message_ids", []))
        from .spirit.boundary import recovery_source_ids
        if (checkpoint.get("purpose") == "step_boundary"
                and checkpoint.get("previous_review_run_id") == run["parent_run_id"]):
            derived.update(recovery_source_ids(self.service, run))
        if not self._memory_run(run):
            derived |= DERIVED
        trusted = {item["message_id"]: item for item in messages
                   if item["message_id"] in derived and item["role"] == "user"}
        conversation = self._conversation_sources(run, snapshot, checkpoint)
        delivered, pending_inputs = self._delivered_sources(run, snapshot)
        conversation.update(delivered)
        # Native order includes live input after the frozen checkpoint. Retain
        # every representation of the latest human request, not a later notice.
        observed = [conversation[item["message_id"]] for item in snapshot["messages"]
                    if item["message_id"] in conversation]
        humans = [row for row in observed if row["actor"] == "human"]
        protected = {humans[-1]["id"]} if humans else set()
        goals = [row for row in observed if row["kind"] == "goal_revision"]
        if goals:
            protected.add(goals[-1]["id"])
        # A fresh Run can hold the conversation copy without the reply input.
        protected.update(row["message_id"] for row in self.service.store.all(
            """SELECT message_id FROM research_replies WHERE session_id=:session
                AND state IN ('pending','awaiting','needs_attention')""", {"session": run["session_id"]}))
        sources = [item["message_id"] for item in snapshot["messages"]
                if item["message_id"] not in pending_inputs and (
                    (item["message_id"] in trusted and _same_message(item, trusted[item["message_id"]]))
                    or (item["message_id"] in conversation
                        and conversation[item["message_id"]]["id"] not in protected))]
        retained = []
        if self._memory_run(run):
            from .spirit.memory import recovery_sources
            additional, retained = recovery_sources(snapshot, checkpoint, matches=_same_message)
            sources = list(dict.fromkeys([*sources, *additional]))
        return sources, retained

    def _conversation_sources(self, run, snapshot, checkpoint):
        from .context.compiler import conversation_message
        from .core.service import decoded

        saved = {item["message_id"]: item for item in checkpoint.get("messages", []) if item["role"] == "user"}
        declared = checkpoint.get("conversation_message_ids")
        selected = set(declared) if declared is not None else saved.keys()
        candidates = [item for item in snapshot["messages"] if item["message_id"] in selected
                      and item["message_id"] in saved and _same_message(item, saved[item["message_id"]])]
        result = {}
        for offset in range(0, len(candidates), 200):
            batch = candidates[offset:offset + 200]
            params = {f"message{i}": item["message_id"] for i, item in enumerate(batch)}
            rows = self.service.store.all("SELECT * FROM research_messages WHERE session_id=:session AND id IN ("
                + ",".join(":" + key for key in params) + ")", {"session": run["session_id"], **params})
            for row in rows:
                # Old checkpoints predate conversation classification. Their
                # stored message must match the original conversation view.
                if declared is not None or _same_message(saved[row["id"]], conversation_message(decoded(row, "content", "sources"))):
                    result[row["id"]] = row
        return result

    def _delivered_sources(self, run, snapshot):
        """Resolve actual conversation delivery, never role=user alone."""
        store = self.service.store
        ancestors = {row["id"] for row in store.all("""WITH RECURSIVE ancestors(id,parent_run_id) AS (
            SELECT id,parent_run_id FROM research_runs WHERE id=:run AND session_id=:session
            UNION
            SELECT r.id,r.parent_run_id FROM research_runs r JOIN ancestors a ON r.id=a.parent_run_id
            WHERE r.session_id=:session
        ) SELECT id FROM ancestors""", {"run": run["id"], "session": run["session_id"]})}
        candidates = []
        for native in snapshot["messages"]:
            delivery, _, source = native["message_id"].rpartition(":")
            if native["role"] == "user" and source in ancestors:
                candidates.append((native, f"input:{source}:{delivery}", delivery))
        result = {}
        # Bound SQL parameter batches, not research history or source content.
        for offset in range(0, len(candidates), 200):
            batch = candidates[offset:offset + 200]
            commands = {f"command{i}": item[1] for i, item in enumerate(batch)}
            rows = store.all("SELECT command_id,payload FROM research_outbox WHERE session_id=:session "
                "AND operation='input' AND command_id IN (" + ",".join(":" + key for key in commands) + ")",
                {"session": run["session_id"], **commands})
            receipts = {row["command_id"]: json.loads(row["payload"]) for row in rows}
            identifiers = {value for _, _, delivery in batch for value in (delivery, delivery.partition(":result:")[0])}
            params = {f"message{i}": value for i, value in enumerate(sorted(identifiers))}
            rows = store.all("SELECT id,actor,kind,source_run_id FROM research_messages WHERE session_id=:session "
                "AND id IN (" + ",".join(":" + key for key in params) + ")", {"session": run["session_id"], **params})
            messages = {row["id"]: row for row in rows}
            for native, command, delivery in batch:
                original = messages.get(delivery)
                if original is None:
                    identifier, separator, publication = delivery.partition(":result:")
                    original = messages.get(identifier)
                    if not separator or not original or original["source_run_id"] != publication:
                        continue
                wire = receipts.get(command)
                if original is None or wire is None:
                    continue
                if _same_message(native, wire):
                    result[native["message_id"]] = original

        # Initial reply inputs can have their own ID and explanatory wrapper.
        # The reply owner and frozen Run spec establish their actual source.
        native = {item["message_id"]: item for item in snapshot["messages"] if item["role"] == "user"}
        pending = set()
        source_inputs = {}
        identifiers = list(native)
        for offset in range(0, len(identifiers), 200):
            params = {f"input{i}": value for i, value in enumerate(identifiers[offset:offset + 200])}
            rows = store.all("""SELECT q.run_id,q.input_id,q.state,m.id,m.actor,m.kind
                FROM research_replies q JOIN research_messages m ON m.id=q.message_id
                WHERE q.session_id=:session AND m.session_id=:session
                AND q.input_id IN (""" + ",".join(":" + key for key in params) + ")",
                {"session": run["session_id"], **params})
            for row in rows:
                if row["run_id"] not in ancestors:
                    continue
                identifier = row["input_id"]
                if row["state"] in {"pending", "awaiting", "needs_attention"}:
                    pending.add(identifier)
                if identifier in result:
                    continue
                if row["run_id"] not in source_inputs:
                    spec = json.loads(store.require("research_runs", row["run_id"])["spec"])
                    source_inputs[row["run_id"]] = {item["message_id"]: item for item in spec["messages"]}
                original = source_inputs[row["run_id"]].get(identifier)
                if original is not None and _same_message(native[identifier], original):
                    result[identifier] = {key: row[key] for key in ("id", "actor", "kind")}
        return result, pending

    def _submission(self, run, snapshot, *, memory_target_tokens, source_message_ids=None, model=None, budget=None):
        session_id = run["session_id"]
        if model is not None:
            chosen_model, fallbacks = deepcopy(model), []
        elif self._auxiliary_run(run):
            chosen_model, fallbacks = route(snapshot)
        else:
            chosen_model, fallbacks = resolve(self.service, session_id,
                "Memory/Spirit" if self._memory_run(run) else "SessionSpirit")
        validate_model(chosen_model)
        sources, retained = self._source_context(run, snapshot)
        submission = {"run_id": run["id"], "model": chosen_model,
                      "model_actor": None if model is not None else run["actor"] if run["kind"] == "auxiliary" else "SessionSpirit",
                      "budget": deepcopy(budget if budget is not None else snapshot["spec"].get("budget", {})),
                      "memory_target_tokens": memory_target_tokens, "source_message_ids": deepcopy(source_message_ids),
                      "derived_message_ids": sources}
        if retained:
            submission["retained_messages"] = retained
        if fallbacks:
            submission["fallback_models"] = fallbacks
        return submission

    def request(self, session_id, *, memory_target_tokens, run_id=None, source_message_ids=None,
                model=None, budget=None, command_id=None, _retry_from=None):
        self.require_configured()
        if type(memory_target_tokens) is not int or memory_target_tokens <= 0:
            raise ValueError("memory_target_tokens must be a positive integer")
        if source_message_ids is not None and (not isinstance(source_message_ids, list)
                or any(not isinstance(item, str) for item in source_message_ids)):
            raise ValueError("source_message_ids must be an array of message IDs")
        if budget is not None and not isinstance(budget, dict):
            raise ValueError("budget must be an object")
        request = dict(session_id=session_id, run_id=run_id, source_message_ids=source_message_ids,
                       memory_target_tokens=memory_target_tokens, model=model, budget=budget)
        if _retry_from is not None:
            request["retry_from"] = _retry_from
        store = self.service.store
        store.require("research_sessions", session_id)
        command_id = command_id or identity("context_command")
        previous = store.replay(command_id, "context_request", request)
        if previous:
            return self.get(session_id, previous["job_id"])
        epoch = control_epoch(self.service, session_id)
        if run_id is not None:
            runs = [store.require("research_runs", run_id)]
            if runs[0]["session_id"] != session_id:
                raise ValueError("Run belongs to another Session")
            if (runs[0]["kind"] not in {"core", "spirit", "dialogue"}
                    and not self._branch_run(runs[0])
                    and not self._memory_run(runs[0]) and not self._auxiliary_run(runs[0])):
                raise ValueError("Context recovery requires a Main, its active dialogue branch or a supported auxiliary owner")
        else:
            runs = store.all("""SELECT * FROM research_runs r WHERE session_id=:session AND consumed=0
                AND (kind IN ('core','spirit','dialogue') OR
                    (kind='branch' AND EXISTS(SELECT 1 FROM research_branches b
                        WHERE b.run_id=r.id AND b.session_id=r.session_id AND b.status='running')))
                AND status NOT IN ('completed','failed','cancelled','pending_create')
                """,
                             {"session": session_id})
        candidates = []
        for run in runs:
            if run["status"] == "pending_create":
                continue
            snapshot = self.app.gateway.get(run["id"])
            if snapshot["status"] == "waiting" and snapshot.get("waiting_reason") in CONTEXT_REASONS:
                candidates.append((run, snapshot))
        if len(candidates) != 1:
            raise ContextBoundaryUnavailable("Select one Run at a recorded context capacity boundary; provide run_id if ambiguous")
        run, snapshot = candidates[0]
        if snapshot["spec"]["domain"].get("session_id") != session_id:
            raise Conflict("Harness Run belongs to another Session")
        submission = self._submission(run, snapshot, memory_target_tokens=memory_target_tokens,
                                      source_message_ids=source_message_ids, model=model, budget=budget)
        if _retry_from is not None:
            prior = self._row(_retry_from)
            if prior["run_id"] != run["id"] or prior["session_id"] != session_id or prior["state"] != "needs_capacity":
                raise Conflict("Retry requires this Run's prior needs_capacity request")
            if self.continuation().planning_state(_retry_from)["has_draft"]:
                submission["reuse_draft_from"] = _retry_from
        with store.transaction(session_id, command_id=command_id):
            previous = store.replay(command_id, "context_request", request)
            if previous:
                job_id = previous["job_id"]
            else:
                if store.one("SELECT id FROM research_context_requests WHERE run_id=:run AND state IN ('pending','organizing','resume_pending')", {"run": run["id"]}):
                    raise Conflict("Run already has an unfinished context request")
                job_id = identity("context")
                self.service.db.execute("""INSERT INTO research_context_requests
                    (id,session_id,run_id,submission,control_epoch,state,created_at,updated_at)
                    VALUES(:job,:session,:run,:submission,:epoch,'pending',:created,:updated)""",
                    {"job": job_id, "session": session_id, "run": run["id"], "submission": encode(submission),
                     "epoch": epoch, "created": now(), "updated": now()})
                store.remember(command_id, "context_request", request, {"job_id": job_id})
                store.event(session_id, "context_requested", {"job_id": job_id, "run_id": run["id"]})
        return self.get(session_id, job_id)

    def _save(self, row, state, *, job=None, error=None, resume_command=None):
        if isinstance(error, dict):
            error = error.get("message") or encode(error)
        values = {"state": state, "error": error}
        if job is not None:
            values["job"] = encode(job)
        if resume_command is not None:
            values["resume_command"] = encode(resume_command)
        if all(row[key] == value for key, value in values.items()):
            return
        with self.service.store.transaction(row["session_id"]):
            previous = self._row(row["id"])
            changed = {key: value for key, value in values.items() if previous[key] != value}
            if not changed:
                return
            assignments = ",".join(f"{key}=:{key}" for key in changed)
            self.service.db.execute(f"""UPDATE research_context_requests SET {assignments},updated_at=:updated
                WHERE id=:id""", {**changed, "updated": now(), "id": row["id"]})
            saved_job = job if job is not None else json.loads(previous["job"]) if previous["job"] else None
            self._changed(previous, _status(state, saved_job), error)

    def _changed(self, row, state, error):
        previous = _status(row["state"], json.loads(row["job"]) if row["job"] else None)
        if previous != state or row["error"] != error:
            self.service.store.event(row["session_id"], "context_recovery_changed",
                {"job_id": row["id"], "run_id": row["run_id"], "status": state, "error": error})

    def _decision_holds(self, run_id):
        return self.service.store.one("""SELECT 1 FROM research_decisions d
            JOIN research_runs r ON r.session_id=d.session_id
            WHERE r.id=:run AND d.status='pending'
              AND (r.kind!='auxiliary' OR d.run_id=r.id) LIMIT 1""", {"run": run_id}) is not None

    def _held(self, row):
        service = self.service
        session = service.store.require("research_sessions", row["session_id"])
        return (session["paused"] or session["cancelled"]
                or control_epoch(service, row["session_id"]) != row["control_epoch"]
                or self._decision_holds(row["run_id"])
                or service.store.one("SELECT id FROM research_branches WHERE source_run_id=:run AND status!='merged' LIMIT 1",
                                      {"run": row["run_id"]}))

    def _apply_latest_control(self, row, run_id, *, parent=False):
        from .core.dispatch import dispatch, dispatch_domain_controls
        with self.service.store.transaction(row["session_id"]):
            session = self.service.store.require("research_sessions", row["session_id"])
            domain_stop = session["cancelled"] or session["paused"]
            action = None
            if parent and not domain_stop and (self._decision_holds(run_id)
                    or self.service.store.one("SELECT id FROM research_branches WHERE source_run_id=:run AND status!='merged' LIMIT 1", {"run": run_id})):
                action = "pause"
            if action:
                epoch = control_epoch(self.service, row["session_id"])
                command_id = f"context-control:{row['id']}:{run_id}:{epoch}:{action}"
                if not self.service.store.one("SELECT 1 FROM research_outbox WHERE command_id=:command", {"command": command_id}):
                    self.service.store.enqueue(row["session_id"], run_id, "control", {"operation": action}, command_id)
        if domain_stop:
            dispatch_domain_controls(self.service, row["session_id"])
        elif action:
            dispatch(self.service, row["session_id"])

    def _retire_organizer(self, row, continuation, parent):
        follow_parent(continuation, row["id"], parent)
        spec = continuation.organizer_spec(row["id"])
        if spec:
            try:
                actual = self.app.gateway.get(spec["run_id"])
            except Exception as error:
                if not isinstance(error, KeyError) and getattr(error, "status", None) != 404:
                    raise
                with self.service.store.transaction(row["session_id"]):
                    self.service.db.execute("""UPDATE research_runs SET status='cancelled',consumed=1
                        WHERE id=:id AND status='pending_create' AND snapshot IS NULL""", {"id": spec["run_id"]})
            else:
                self.service.observe_related_run(actual, actor="ContextOrganizer")
        job = continuation.retire(row["id"], "Parent Run is terminal; no further context adoption")
        self._save(row, "terminal", job=job, error="Parent Run is terminal; no context change")

    def _sync_organizer(self, row, continuation, job):
        from .core.dispatch import register_related_run
        current = self.app.gateway.state(row["run_id"])
        if current["status"] in TERMINAL:
            self._retire_organizer(row, continuation, current)
            return None
        spec = continuation.organizer_spec(row["id"])
        if spec is None:
            return job
        register_related_run(self.service, spec, actor="ContextOrganizer")
        auxiliary = self._auxiliary_run(row)
        held = auxiliary and not follow_parent(continuation, row["id"], current, held=bool(self._held(row)))
        try:
            actual = self.app.gateway.get(spec["run_id"])
        except Exception as error:
            if not isinstance(error, KeyError) and getattr(error, "status", None) != 404:
                raise
            actual = None
        if actual:
            from .context_controls import release_owned_pause
            actual = release_owned_pause(self, row, spec["run_id"], actual)
            self.service.observe_related_run(actual, actor="ContextOrganizer")
            self._apply_latest_control(row, spec["run_id"])
            if job.get("organizer"):
                job["organizer"].update(status=actual["status"], waiting_reason=actual.get("waiting_reason"))
        else:
            session = self.service.store.require("research_sessions", row["session_id"])
            if session["cancelled"]:
                self._save(row, "cancelled", job=job, error="Session cancelled before organizer dispatch")
                return None
            if session["paused"]:
                return job
        if held:
            return job
        try:
            job = continuation.sync(row["id"])
        finally:
            if auxiliary:
                follow_parent(continuation, row["id"], self.app.gateway.state(row["run_id"]), held=bool(self._held(row)))
            # Creation may have succeeded even when its response was lost.
            try:
                actual = self.app.gateway.get(spec["run_id"])
            except Exception as error:
                if not isinstance(error, KeyError) and getattr(error, "status", None) != 404:
                    raise
            else:
                self.service.observe_related_run(actual, actor="ContextOrganizer")
                self._apply_latest_control(row, spec["run_id"])
                if (job.get("organizer") or {}).get("run_id") == spec["run_id"]:
                    job["organizer"].update(status=actual["status"], waiting_reason=actual.get("waiting_reason"))
        return job

    def advance(self, job_id):
        row = self._row(job_id)
        if row["state"] not in PENDING:
            return self._view(row)
        if row["state"] == "resume_pending":
            return self._resume(row)
        continuation = self.continuation()
        try:
            job = continuation.get(job_id)
        except KeyError:
            current = self.app.gateway.get(row["run_id"])
            run = self.service.store.require("research_runs", row["run_id"])
            if self._auxiliary_run(run) and current["status"] == "paused":
                return self._view(row)
            if current["status"] in TERMINAL:
                self._save(row, "terminal", error="Parent Run is terminal; no context change")
                return self.get(row["session_id"], job_id)
            submission = json.loads(row["submission"])
            submission.pop("model_actor", None)
            sources, retained = self._source_context(run, current)
            retained = {message["message_id"]: message for message in retained}
            if (not set(submission["derived_message_ids"]) <= set(sources)
                    or any(retained.get(message["message_id"]) != message
                           for message in submission.get("retained_messages", []))):
                self._save(row, "stale", error="Derived source messages changed before submission")
                return self.get(row["session_id"], job_id)
            try:
                job = continuation.submit(job_id, **submission, start=False)
            except (ValueError, NotReady) as error:
                self._save(row, "rejected", error=str(error))
                return self.get(row["session_id"], job_id)
        job = self._sync_organizer(row, continuation, job)
        if job is None:
            return self.get(row["session_id"], job_id)
        if self._auxiliary_run(row) and not at_capacity(self.app.gateway.state(row["run_id"])):
            self._save(row, row["state"], job=job)
            return self.get(row["session_id"], job_id)
        if job["status"] not in {"running", "ready", "publishing", "applying", "applied"}:
            self._save(row, job["status"], job=job, error=job.get("error"))
            return self.get(row["session_id"], job_id)
        self._save(row, "organizing", job=job, error=job.get("error"))
        if job["ready_for_apply"]:
            current = self.app.gateway.state(row["run_id"])
            if current["status"] in TERMINAL:
                self._retire_organizer(row, continuation, current)
                return self.get(row["session_id"], job_id)
            job = continuation.apply(job_id)
            self._save(row, "organizing", job=job)
        if job["status"] == "applied":
            current = self.app.gateway.get(row["run_id"])
            from .context.file_locations import refresh
            current = refresh(self.service, current)
            from .core.dispatch import observe
            observe(self.service, current)
            # The owner request is also the durable resume outbox. Delivery is a
            # later worker pass, with fresh control checks and revision CAS.
            with self.service.store.transaction(row["session_id"]):
                allowed = (not self._held(row) and current["status"] == "waiting"
                           and current.get("waiting_reason") in CONTEXT_REASONS
                           and current.get("context_source_ref") == job["source_ref"])
                command = {"command_id": "context-resume:" + job_id, "expected_revision": current["revision"]}
                previous = self._row(job_id)
                self.service.db.execute("""UPDATE research_context_requests SET state=:state,resume_command=:command,updated_at=:updated
                    WHERE id=:id""", {"state": "resume_pending" if allowed else "held", "command": encode(command),
                                     "updated": now(), "id": job_id})
                self._changed(previous, "resume_pending" if allowed else "held", previous["error"])
        elif job["status"] != "running" and not job["ready_for_apply"]:
            self._save(row, job["status"], job=job, error=job.get("error"))
        return self.get(row["session_id"], job_id)

    def _resume(self, row):
        if self._held(row):
            self._apply_latest_control(row, row["run_id"], parent=True)
            self._save(row, "held", error="Session control changed; resume remains with the human")
            return self.get(row["session_id"], row["id"])
        current = self.app.gateway.get(row["run_id"])
        job = json.loads(row["job"])
        if self._held(row) or current.get("context_source_ref") != job["source_ref"]:
            self._save(row, "held", error="Control or context changed before resume")
        elif current["status"] in TERMINAL:
            self._save(row, "terminal", error="Parent Run is terminal; no resume")
        elif current["status"] in {"ready", "running"}:
            self._finish_resume(row, current)
        elif current["status"] != "waiting" or current.get("waiting_reason") not in CONTEXT_REASONS:
            self._save(row, "held", error="Parent no longer waits for context organization; no implicit resume")
        else:
            command = json.loads(row["resume_command"])
            try:
                actual = self.app.gateway.control(row["run_id"], "resume", **command)
            except Exception as error:
                if getattr(error, "status", None) == 409:
                    latest = self.app.gateway.get(row["run_id"])
                    if (not self._held(row) and latest["status"] == "waiting"
                            and latest.get("waiting_reason") in CONTEXT_REASONS
                            and latest.get("context_source_ref") == job["source_ref"]):
                        retry = {"command_id": f"context-resume:{row['id']}:revision:{latest['revision']}",
                                 "expected_revision": latest["revision"]}
                        self._save(row, "resume_pending", resume_command=retry)
                    else:
                        self._apply_latest_control(row, row["run_id"], parent=True)
                        self._save(row, "held", error="Run control changed before resume")
                else:
                    raise
            else:
                self._finish_resume(row, actual)
        return self.get(row["session_id"], row["id"])

    def _finish_resume(self, row, actual):
        from .core.dispatch import observe
        observe(self.service, actual)
        with self.service.store.transaction(row["session_id"]):
            held = self._held(row)
            previous = self._row(row["id"])
            self.service.db.execute("UPDATE research_context_requests SET state=:state,error=NULL,updated_at=:updated WHERE id=:id",
                {"state": "held" if held else "resumed", "updated": now(), "id": row["id"]})
            self._changed(previous, "held" if held else "resumed", None)
        if held:
            self._apply_latest_control(row, row["run_id"], parent=True)
