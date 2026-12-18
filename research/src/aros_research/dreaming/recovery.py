"""Dreaming-owned source framing and same-Run continuation, not an executor."""
from __future__ import annotations

import json

from aros_research.continuation import CONTEXT_REASONS, CapacityUnknown, ContinuationService, _compressible, _model
from aros_research.database import transaction
from aros_research.ttcs._runs import Conflict, NotReady, RunBindings, encode, digest, project_run


PARTITION = "dreaming-context-partition.v1"
TERMINAL = {"completed", "cancelled", "failed"}


def message(identifier, payload):
    return {"message_id": identifier, "role": "user", "content": [{"type": "text", "text": encode(payload)}]}


class DreamingContinuation(ContinuationService):
    def cancel_reserved(self, job_id):
        row = self._row(job_id)
        with transaction(self.path, write=True, owner=("continuation", row["run_id"])) as db:
            db.execute("UPDATE continuation_jobs SET status='cancelled' WHERE job_id=:job_id AND status='running'",
                       {"job_id": job_id})

    def _base(self, snapshot):
        # A lossless reframing does not invalidate already adopted memory.
        while True:
            try:
                ref = json.loads(snapshot.get("context_source_ref") or "null")
            except (ValueError, TypeError):
                break
            if not isinstance(ref, dict) or ref.get("schema") != PARTITION:
                break
            if ref.get("rebuild_memory"):
                return {"text": "", "covered_sources": ref["covered_sources"]}, None
            snapshot = {**snapshot, "context_source_ref": ref.get("memory_source_ref")}
        return super()._base(snapshot)

    def _prepare(self, job_id, request, snapshot):
        record, spec = super()._prepare(job_id, request, snapshot)
        routes = [snapshot["spec"]["model"], *snapshot["spec"].get("fallback_models", [])]
        spec["fallback_models"] = routes[snapshot.get("model_index", 0) + 1:]
        return record, spec

    def settle_rejected(self, job_id):
        """Keep the failed receipt; release only this rejected source cut."""
        owner = "continuation:" + job_id
        self.runs.command(owner, "cancel", {}, "dreaming-capacity-split")
        self.runs.refresh(owner)
        run = project_run(self.runs.rows(owner)[-1])
        if run["status"] not in TERMINAL or not run["events_complete"]:
            return False
        self.cancel_reserved(job_id)
        return True


class DreamingRecovery:
    def __init__(self, service):
        self.service, self.path, self.gateway = service, service.path, service.runs.gateway
        def estimate(request):
            if service.count is None or any(block.get("type") != "text"
                    for item in request["messages"] for block in item["content"]):
                return None
            return {"tokens": service.count(encode(request["messages"])) + service.count(encode(request["tools"])),
                    "measure": "estimated"}
        self.continuation = DreamingContinuation(self.path, self.gateway, service.publisher, token_counter=estimate)

    def _row(self, job_id):
        with transaction(self.path) as db:
            row = db.execute("SELECT * FROM dreaming_context_recovery WHERE job_id=:job_id", {"job_id": job_id}).fetchone()
        return {**dict(row), "record": json.loads(row["record"])} if row else None

    def _save(self, row, record):
        if record["status"] == "needs_capacity":
            record["blocked_boundary"] = record.get("boundary")
        with transaction(self.path, write=True, owner=("dreaming-job", row["job_id"])) as db:
            changed = db.execute("""UPDATE dreaming_context_recovery SET revision=revision+1,record=:record
                WHERE job_id=:job_id AND revision=:revision""",
                                 {"record": encode(record), "job_id": row["job_id"], "revision": row["revision"]}).rowcount
        if not changed:
            raise Conflict("Dreaming continuation advanced concurrently; read its saved receipt")

    def _control(self, job_id):
        with transaction(self.path) as db:
            row = db.execute("SELECT seq,operation FROM dreaming_context_controls WHERE job_id=:job_id ORDER BY seq DESC LIMIT 1",
                             {"job_id": job_id}).fetchone()
        return dict(row) if row else {"seq": 0, "operation": None}

    def control(self, job_id, operation, command_id):
        owner = "dreaming:" + job_id
        with transaction(self.path, write=True, owners=[("dreaming-job", job_id), ("auxiliary-owner", owner)]) as db:
            keys = {"job_id": job_id, "command_id": command_id, "operation": operation}
            old = db.execute("SELECT operation FROM dreaming_context_controls WHERE job_id=:job_id AND command_id=:command_id",
                             keys).fetchone()
            if old and old["operation"] != operation:
                raise Conflict("Dreaming control identity already has another operation")
            db.execute("""INSERT INTO dreaming_context_controls(job_id,command_id,operation)
                VALUES(:job_id,:command_id,:operation) ON CONFLICT(job_id,command_id) DO NOTHING""", keys)
            binding = db.execute("SELECT * FROM auxiliary_runs WHERE owner=:owner ORDER BY rowid DESC LIMIT 1",
                                 {"owner": owner}).fetchone()
            if not old and project_run(dict(binding))["status"] not in TERMINAL:
                RunBindings.enqueue(db, owner, binding["branch_id"], operation, {}, command_id)
        try:
            self.service.runs.flush(owner)
        except NotReady:
            if operation not in {"pause", "cancel"}:
                raise
        self._enforce_control(job_id)

    def _enforce_control(self, job_id, *, terminal=False):
        row, control = self._row(job_id), self._control(job_id)
        if not row or not row["record"].get("continuation_id"):
            return
        ident = row["record"]["continuation_id"]
        try:
            run = self.continuation.get(ident)["organizer"]
        except KeyError:
            return
        operation = "cancel" if terminal else control["operation"]
        if run and operation and run["status"] not in TERMINAL:
            if run["status"] == "pending":
                # Do not flush a not-yet-created organizer just to pause it.
                # Reconcile first in case creation succeeded with a lost reply.
                try:
                    actual = self.gateway.get(run["run_id"])
                except Exception as error:
                    if not isinstance(error, KeyError) and getattr(error, "status", None) != 404:
                        raise
                    if operation == "cancel":
                        self.continuation.cancel_reserved(ident)
                    return
                with transaction(self.path, write=True, owner=("auxiliary-run", run["run_id"])) as db:
                    RunBindings._snapshot(db, run["run_id"], actual)
                run = {**run, "status": actual["status"]}
                if run["status"] in TERMINAL:
                    return
            if operation == "resume" and run["status"] != "paused":
                return
            if operation == "resume":
                with transaction(self.path) as db:
                    paused_here = db.execute("SELECT 1 FROM auxiliary_commands WHERE owner=:owner AND operation='pause' LIMIT 1",
                                             {"owner": "continuation:" + ident}).fetchone()
                if not paused_here:
                    return
            self.continuation.runs.command("continuation:" + ident, operation, {},
                f"dreaming-control:{control['seq']}:{operation}:{terminal}")

    def view(self, job_id, run_id=None):
        row = self._row(job_id)
        if row is None:
            return None
        record = row["record"]
        if run_id is not None and record["run_id"] != run_id:
            return None
        job = None
        if record.get("continuation_id"):
            try:
                job = self.continuation.get(record["continuation_id"])
            except KeyError:
                pass
        return {key: record.get(key) for key in ("status", "run_id", "continuation_id", "waiting_reason", "error")} | {
            "organizer": job["organizer"] if job else None,
            "source_ref": job["source_ref"] if job else None,
            "completed_segments": record.get("completed_segments", 0)}

    def _chunks(self, text, origin, size, prefix):
        result = []
        start = origin.get("start", 0)
        for offset in range(0, len(text), size):
            part = text[offset:offset + size]
            source = {**origin, "start": start + offset, "end": start + offset + len(part)}
            identifier = prefix + digest(source)
            result.append(message(identifier, {"schema": PARTITION, "source": source, "text": part}))
        return result

    def _initial(self, job, snapshot):
        run_id, spec = snapshot["spec"]["run_id"], snapshot["spec"]
        source_runs = {row["run_id"] for row in self.service.runs.rows("dreaming:" + job["job_id"])}
        frozen = next((item for item in snapshot["messages"] if any(item["message_id"] == rid + ":sources"
                       or item["message_id"].startswith(rid + ":sources:view:") for rid in source_runs)), None)
        if frozen is None:
            return list(snapshot["messages"]), {}, False
        context = json.loads(frozen["content"][0]["text"])
        if any(context[key] != job[key] for key in ("question", "scope", "topic", "source_cuts")):
            raise Conflict("Dreaming source provenance differs from its frozen request")
        from .materials import prepare
        selected = prepare(context, spec["tools"])
        if selected != context:
            replacement = message(run_id + ":sources:view:" + digest(selected), selected)
            messages = [replacement if item == frozen else item for item in snapshot["messages"]]
            if self._fits(snapshot, messages):
                return messages, {}, True
        protected = {key: value for key, value in context.items()
                     if key not in {"working_memory", "source_materials", "published", "mature_publications"}}
        protected["source_material_refs"] = [item["ref"] for item in context["source_materials"]]
        protected["published"] = {k: v for k, v in context["published"].items() if k != "text"} if context["published"] else None
        protected["mature_publications"] = [{k: v for k, v in item.items() if k != "text"}
                                            for item in context.get("mature_publications", [])]
        materials = [("working_memory", context["working_memory"], {"memory_revision": context["memory_revision"]})]
        if context["published"]:
            materials.append(("published", context["published"]["text"], {"ref": context["published"]["ref"]}))
        materials.extend((f"source_materials:{i}", item["text"], {"ref": item["ref"]})
                         for i, item in enumerate(context["source_materials"]))
        materials.extend((f"mature_publications:{i}", item["text"], {"ref": item["ref"], "topic": item["topic"]})
                         for i, item in enumerate(context.get("mature_publications", [])))
        model = _model(snapshot)
        capacity = self.continuation._limit(model)
        size = max(1, capacity // 3) if capacity else 8192
        parts = []
        for field, text, metadata in materials:
            origin = {"message_id": frozen["message_id"], "field": field, **metadata}
            pieces = self._chunks(text, origin, size, run_id + ":material:")
            if self.service.count and capacity:
                while any(self.service.count(json.loads(item["content"][0]["text"])["text"]) > capacity // 3
                          for item in pieces) and size > 1:
                    size = max(1, size // 2)
                    pieces = self._chunks(text, origin, size, run_id + ":material:")
            parts.extend(pieces)
        replacement = [*parts, message(run_id + ":contract", protected)]
        messages = [part for item in snapshot["messages"] for part in (replacement if item == frozen else [item])]
        return messages, {item["message_id"]: json.loads(item["content"][0]["text"])["source"] for item in parts}, False

    def _fits(self, snapshot, messages):
        from aros_research.core.context_policy import DEFAULT, input_limit
        limit, _ = input_limit(_model(snapshot), snapshot["spec"].get("context_policy", DEFAULT))
        size = self.continuation._measurement(_model(snapshot), messages, snapshot["spec"].get("tools", []))
        return limit is not None and size["tokens"] is not None and size["tokens"] < limit

    @staticmethod
    def _memory_ref(snapshot):
        source = snapshot.get("context_source_ref")
        try:
            ref = json.loads(source or "null")
        except (ValueError, TypeError):
            ref = None
        return (ref.get("memory_source_ref") if isinstance(ref, dict) and ref.get("schema") == PARTITION
                and not ref.get("rebuild_memory") else source)

    def _prepare(self, row, snapshot, messages, derived):
        record = row["record"]
        ref = encode({"schema": PARTITION, "run_id": record["run_id"],
            "archived_context_version": snapshot.get("context_version", 0),
            "memory_source_ref": self._memory_ref(snapshot), "source_manifest_sha256": digest(derived)})
        record.update(status="preparing", derived=derived, command={"messages": messages, "source_ref": ref,
            "expected_revision": snapshot["revision"],
            "command_id": "dreaming-frame:" + digest([row["job_id"], snapshot["revision"], messages])},
            preparing_from=snapshot["messages"], preparing_version=snapshot.get("context_version", 0))
        self._save(row, record)

    def _apply_frame(self, row, snapshot):
        record, command = row["record"], row["record"]["command"]
        try:
            receipt = self.gateway.update_context(record["run_id"], **command)
        except Exception as error:
            if getattr(error, "status", None) != 409:
                raise
            current = self.gateway.get(record["run_id"])
            original = record["preparing_from"]
            if (current.get("context_version", 0) != record["preparing_version"]
                    or current["messages"][:len(original)] != original):
                record.update(status="stale", error="Source context changed during lossless framing")
            else:
                command = {**command, "messages": command["messages"] + current["messages"][len(original):],
                           "expected_revision": current["revision"],
                           "command_id": "dreaming-frame:" + digest([row["job_id"], current["revision"], command["messages"]])}
                record["command"], record["preparing_from"] = command, current["messages"]
            self._save(row, record)
            return
        with transaction(self.path, write=True, owner=("auxiliary-run", record["run_id"])) as db:
            RunBindings._snapshot(db, record["run_id"], receipt)
        record.update(status="organizing", command=None, prepared=True)
        record.pop("preparing_from", None)
        record.pop("preparing_version", None)
        self._save(row, record)

    def _held(self, job_id, snapshot):
        return (self._control(job_id)["operation"] in {"pause", "cancel"}
                or snapshot["status"] != "waiting" or snapshot.get("waiting_reason") not in CONTEXT_REASONS)

    def advance(self, job):
        binding = self.service.runs.rows("dreaming:" + job["job_id"])[-1]
        if binding["snapshot"] is None:
            self._enforce_control(job["job_id"], terminal=job["run"]["status"] in TERMINAL)
            return
        snapshot = json.loads(binding["snapshot"])
        row = self._row(job["job_id"])
        if row and row["record"]["run_id"] != snapshot["spec"]["run_id"]:
            self._enforce_control(job["job_id"], terminal=True)
            if self._held(job["job_id"], snapshot):
                return
            previous = row["record"]
            self._save(row, {"status": "starting", "run_id": snapshot["spec"]["run_id"], "derived": {},
                "completed_segments": 0, "continuation_id": None, "previous": previous})
            row = self._row(job["job_id"])
        if row is None:
            if self._held(job["job_id"], snapshot):
                return
            record = {"status": "starting", "run_id": snapshot["spec"]["run_id"], "derived": {},
                      "completed_segments": 0, "continuation_id": None}
            with transaction(self.path, write=True, owner=("dreaming-job", job["job_id"])) as db:
                db.execute("""INSERT INTO dreaming_context_recovery(job_id,record)
                    VALUES(:job_id,:record) ON CONFLICT(job_id) DO NOTHING""",
                           {"job_id": job["job_id"], "record": encode(record)})
            row = self._row(job["job_id"])
        self._enforce_control(job["job_id"], terminal=snapshot["status"] in TERMINAL)
        if self._held(job["job_id"], snapshot):
            return
        record = row["record"]
        record["boundary"] = digest([snapshot.get("context_version", 0), snapshot.get("turn_count", 0),
                                      _model(snapshot), snapshot["spec"].get("budget_group_id")])
        if record["status"] == "stale":
            return
        if record["status"] == "needs_capacity":
            if record.get("blocked_boundary") == record["boundary"]:
                return
            record.update(status="organizing" if record.get("prepared") else "starting",
                          continuation_id=None, error=None, chunk_size=None, memory_target=None)
            record.pop("rebuild_size", None)
            self._save(row, record)
            return
        if record["status"] == "starting":
            if not snapshot["spec"].get("budget_group_id") and snapshot["spec"].get("budget", {}).get("max_total_tokens") is not None:
                record.update(status="needs_capacity", error="A finite Run-only allowance cannot be copied to organizer Runs; bind an existing shared budget group")
                self._save(row, record)
                return
            try:
                messages, derived, reading_view = self._initial(job, snapshot)
            except CapacityUnknown as error:
                record.update(status="needs_capacity", error=str(error))
                self._save(row, record)
                return
            record["reading_view"] = reading_view
            if messages == snapshot["messages"]:
                record.update(status="organizing", derived=derived, prepared=True)
                self._save(row, record)
            else:
                self._prepare(row, snapshot, messages, derived)
            return
        if record["status"] == "preparing":
            self._apply_frame(row, snapshot)
            return
        if record["status"] == "resuming":
            self._resume(row, snapshot)
            return
        if record["status"] == "resumed":
            record.update(status="organizing", continuation_id=None)
            self._save(row, record)
            return
        ident = record.get("continuation_id")
        if ident is None:
            self._select(row, snapshot)
            return
        if record["status"] == "splitting":
            self._split(row, snapshot)
            return
        try:
            continued = self.continuation.sync(ident)
        finally:
            self._enforce_control(job["job_id"])
        organizer = continued["organizer"]
        if organizer and organizer["status"] == "waiting" and organizer.get("waiting_reason") in CONTEXT_REASONS:
            record.update(status="splitting", waiting_reason=organizer["waiting_reason"])
            self._save(row, record)
            return
        if continued["ready_for_apply"]:
            current = self.gateway.get(record["run_id"])
            if self._held(job["job_id"], current):
                return
            continued = self.continuation.apply(ident)
            if continued["ready_for_apply"]:
                return
        if continued["status"] == "applied":
            record.update(status="organizing", continuation_id=None, waiting_reason=None,
                          completed_segments=record["completed_segments"] + 1)
        elif continued["status"] != "running":
            record.update(status="stale" if continued["status"] == "stale" else "needs_capacity",
                          error=continued.get("error") or continued["status"])
        else:
            record["waiting_reason"] = organizer.get("waiting_reason") if organizer else None
        self._save(row, record)

    def _select(self, row, snapshot):
        record = row["record"]
        if record.get("reading_view"):
            if record.get("last_resume_version") != snapshot.get("context_version", 0) and self._fits(snapshot, snapshot["messages"]):
                self._prepare_resume(row, snapshot)
                return
            job = self.service.get(row["job_id"])
            messages, derived, reading_view = self._initial(job, snapshot)
            record["reading_view"] = reading_view
            self._prepare(row, snapshot, messages, derived)
            return
        memory, previous = self.continuation._base(snapshot)
        derived = {item["message_id"] for item in snapshot["messages"] if item["message_id"] in record["derived"]}
        candidates = _compressible(snapshot["messages"], previous, derived)
        if not candidates:
            if record.get("last_resume_version") == snapshot.get("context_version", 0) and previous:
                self._rebuild_memory(row, snapshot, memory, previous)
                return
            if not record["completed_segments"]:
                record.update(status="needs_capacity", error="No remaining compressible material; human context and the latest native group are retained")
            else:
                self._prepare_resume(row, snapshot)
                return
            self._save(row, record)
            return
        group = candidates[0]
        if len(group) == 1 and group[0]["message_id"] in derived and record.get("chunk_size"):
            payload = json.loads(group[0]["content"][0]["text"])
            if len(payload["text"]) > record["chunk_size"]:
                self._reframe_segment(row, snapshot, group[0], record["chunk_size"])
                return
        model = _model(snapshot)
        window, output = model.get("context_window"), model.get("max_output_tokens")
        target = min(8000, max(1, window // 8)) if window else 2048
        if output:
            target = min(target, output)
        if record.get("memory_target"):
            target = min(target, record["memory_target"])
        record["memory_target"] = target
        ident = "dreaming-context:" + digest([row["job_id"], record["boundary"], group, target,
                                               snapshot["spec"].get("budget", {})])
        continued = self.continuation.submit(ident, run_id=record["run_id"], model=model,
            budget=snapshot["spec"].get("budget", {}), memory_target_tokens=target,
            source_message_ids=[item["message_id"] for item in group], derived_message_ids=sorted(derived), start=False)
        record.update(continuation_id=ident, selected=[item["message_id"] for item in group], waiting_reason=None)
        if continued["status"] != "running":
            record.update(status="needs_capacity", error=continued.get("error"))
        self._save(row, record)

    def _prepare_resume(self, row, snapshot):
        row["record"].update(status="resuming", resume={
            "command_id": "dreaming-resume:" + digest([row["job_id"], snapshot["revision"]]),
            "expected_revision": snapshot["revision"]}, resume_epoch=self._control(row["job_id"])["seq"],
            resume_source_ref=snapshot.get("context_source_ref"))
        self._save(row, row["record"])

    def _split(self, row, snapshot):
        record, ident = row["record"], row["record"]["continuation_id"]
        if not self.continuation.settle_rejected(ident):
            return
        selected = [item for item in snapshot["messages"] if item["message_id"] in record["selected"]]
        original = self.continuation._row(ident)["record"]["snapshot"]["messages"]
        if selected != [item for item in original if item["message_id"] in record["selected"]]:
            record.update(status="stale", error="The rejected source cut was changed; its coverage remains unadvanced")
            self._save(row, record)
            return
        if len(selected) != 1 or selected[0]["message_id"] not in record["derived"]:
            # A closed older assistant/tool group stays exact in the Harness
            # archive; the organizer reads all its serialized ranges as history.
            text = encode(selected)
            origin = {"field": "closed_native_group", "context_version": snapshot.get("context_version", 0),
                      "message_ids": record["selected"]}
            parts = self._chunks(text, origin, max(1, len(text) // 2), record["run_id"] + ":material:")
            messages, inserted = [], False
            for item in snapshot["messages"]:
                if item["message_id"] in record["selected"]:
                    if not inserted:
                        messages.extend(parts)
                        inserted = True
                else:
                    messages.append(item)
            derived = {**record["derived"], **{part["message_id"]: json.loads(part["content"][0]["text"])["source"] for part in parts}}
            record.update(continuation_id=None, waiting_reason=None)
            self._prepare(row, snapshot, messages, derived)
            return
        fragment = json.loads(selected[0]["content"][0]["text"])
        size = len(fragment["text"]) // 2
        if size < 1:
            record.update(status="needs_capacity", error="Mandatory context exceeds the selected route capacity; no source was discarded")
            self._save(row, record)
            return
        record.update(continuation_id=None, waiting_reason=None, chunk_size=size)
        self._reframe_segment(row, snapshot, selected[0], size)

    def _reframe_segment(self, row, snapshot, selected, size):
        record = row["record"]
        payload = json.loads(selected["content"][0]["text"])
        parts = self._chunks(payload["text"], payload["source"], size, record["run_id"] + ":material:")
        messages = [part for item in snapshot["messages"] for part in (parts if item == selected else [item])]
        derived = {key: value for key, value in record["derived"].items() if key != selected["message_id"]}
        derived.update({part["message_id"]: json.loads(part["content"][0]["text"])["source"] for part in parts})
        self._prepare(row, snapshot, messages, derived)

    def _rebuild_memory(self, row, snapshot, memory, previous):
        record = row["record"]
        old_size, target = record.get("rebuild_size"), record.get("memory_target", 2048)
        if target <= 1 or (old_size is not None and len(memory["text"]) >= old_size):
            record.update(status="needs_capacity", error="Organized memory did not shrink enough for this capacity boundary; complete sources remain saved")
            self._save(row, record)
            return
        parts = self._chunks(memory["text"], {"field": "previous_continuation_memory",
            "message_id": previous["message_id"], "source_ref": snapshot["context_source_ref"]},
            record.get("chunk_size") or 8192, record["run_id"] + ":material:")
        derived = {part["message_id"]: json.loads(part["content"][0]["text"])["source"] for part in parts}
        messages = [part for item in snapshot["messages"] for part in (parts if item == previous else [item])]
        # Reset only the text being rebuilt, not its inherited source coverage.
        source_ref = encode({"schema": PARTITION, "rebuild_memory": True, "covered_sources": memory["covered_sources"],
                             "memory_source_ref": snapshot["context_source_ref"]})
        record.update(memory_target=max(1, target // 2), rebuild_size=len(memory["text"]), continuation_id=None)
        self._prepare(row, {**snapshot, "context_source_ref": source_ref}, messages, derived)

    def _resume(self, row, snapshot):
        record = row["record"]
        if self._control(row["job_id"])["seq"] != record["resume_epoch"]:
            record.update(status="organizing", resume=None)
            self._save(row, record)
            return
        if snapshot.get("context_source_ref") != record["resume_source_ref"]:
            record.update(status="needs_capacity", error="Context changed before Dreaming resume")
            self._save(row, record)
            return
        try:
            receipt = self.gateway.control(record["run_id"], "resume", **record["resume"])
        except Exception as error:
            if getattr(error, "status", None) != 409:
                raise
            record["resume"] = {"command_id": "dreaming-resume:" + digest([row["job_id"], snapshot["revision"]]),
                                "expected_revision": snapshot["revision"]}
            self._save(row, record)
            return
        with transaction(self.path, write=True, owner=("auxiliary-run", record["run_id"])) as db:
            RunBindings._snapshot(db, record["run_id"], receipt)
        record.update(status="resumed", last_resume_version=snapshot.get("context_version", 0))
        self._save(row, record)
