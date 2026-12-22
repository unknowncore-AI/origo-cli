"""Recover the same Run at a context boundary by selecting native history.

A stopped Run keeps instructions, protected user messages and its latest
action. Older complete groups remain readable from the saved snapshot.
The owner decides when to resume. No additional model or tool executes here.
"""
from __future__ import annotations

from copy import deepcopy
import json
from pathlib import Path
from typing import TYPE_CHECKING, Callable

from .context.capacity import input_limit, output_reserve
from .continuation_sources import archive_text, select_groups
from .database import connect, migrate
from .harness import RunGateway
from .storage.heads import HEADS
from .ttcs._runs import TERMINAL, Conflict, NotReady, RunBindings, digest, encode, project_run, transaction, usage_sum

if TYPE_CHECKING:
    from .dreaming.service import UniversePublisher


SCHEMA = "research-context-continuation.v1"
CONTEXT_REASONS = {"context_limit", "context_refresh"}
REF_SCHEMA = "research-context-source.v1"


class CapacityUnknown(ValueError):
    """The actual input capacity cannot be established or the cut cannot fit."""


def _message(identifier, text):
    return {"message_id": identifier, "role": "user",
            "content": [{"type": "text", "text": text}],
            "tool_calls": [], "provider_extensions": {}}


def same_message(native, saved):
    def normalized(message):
        value = {"tool_calls": [], "provider_extensions": {}, **message}
        if value.get("tool_call_id") is None:
            value.pop("tool_call_id", None)
        extensions = value["provider_extensions"]
        usage = extensions.get("_aros_runtime_usage")
        index = usage.get("content_index") if isinstance(usage, dict) else None
        if type(index) is int and 0 <= index == len(value["content"]) - 1:
            value["content"] = value["content"][:index]
            value["provider_extensions"] = {key: item for key, item in extensions.items() if key != "_aros_runtime_usage"}
        return value

    return normalized(native) == normalized(saved)


def _model(snapshot):
    spec = snapshot["spec"]
    routes = [spec["model"], *spec.get("fallback_models", [])]
    index = snapshot.get("model_index", 0)
    if type(index) is not int or not 0 <= index < len(routes):
        raise Conflict("the current model route is absent")
    return routes[index]


def _groups(messages):
    """Match A's closed tool boundary without altering native content blocks."""
    groups, current, pending, ids, calls = [], [], set(), set(), set()
    for message in messages:
        identifier = message["message_id"]
        if identifier in ids:
            raise Conflict("duplicate native message ID")
        ids.add(identifier)
        if message["role"] == "tool":
            call_id = message.get("tool_call_id")
            if call_id not in pending or message.get("tool_calls"):
                raise NotReady("orphan or malformed tool result")
            pending.remove(call_id)
        else:
            if pending:
                raise NotReady("tool results have not reached a closed boundary")
            if message.get("tool_call_id"):
                raise NotReady("tool_call_id belongs on a tool result")
            for call in message.get("tool_calls", []):
                call_id = call["tool_call_id"]
                if message["role"] != "assistant" or call_id in calls:
                    raise NotReady("invalid or duplicate tool call")
                calls.add(call_id)
                pending.add(call_id)
        current.append(message)
        if not pending:
            groups.append(current)
            current = []
    if pending:
        raise NotReady("context ends with unfinished tools")
    return groups


def _source(run_id, messages):
    refs = [{"message_id": item["message_id"], "sha256": digest(item)} for item in messages]
    return {"id": digest([run_id, refs]), "messages": refs}


def _compressible(messages, previous, derived, retained=()):
    groups = _groups(messages)
    return [group for index, group in enumerate(groups)
            if (index < len(groups) - 1 or all(
                item["message_id"] in derived or item["message_id"] in retained for item in group))
            and previous not in group and all(
                item["role"] in {"assistant", "tool"} or item["message_id"] in derived for item in group)]


def planning_fingerprint(snapshot, request):
    """Actual planning inputs, without Run heartbeat/control/usage counters."""
    return digest({"context_source_ref": snapshot.get("context_source_ref"),
        "context_version": snapshot.get("context_version", 0),
        "source_model": _model(snapshot), "policy": snapshot["spec"].get("context_policy"),
        "messages": [digest(message) for message in snapshot["messages"]],
        "model": request["model"], "fallback_models": request.get("fallback_models", []),
        "memory_target_tokens": request["memory_target_tokens"],
        "derived_message_ids": sorted(request.get("derived_message_ids", [])),
        **({"retained_messages": request["retained_messages"]} if request.get("retained_messages") else {}),
        "source_message_ids": sorted(request["source_message_ids"]) if request.get("source_message_ids") is not None else None,
        "continuation_reserve": request.get("continuation_reserve", 0)})


class ContinuationService:
    def __init__(self, db_path: str | Path, gateway: RunGateway,
                 publisher: UniversePublisher, *, token_counter: Callable[[dict], dict | int | None] | None = None):
        self.path, self.gateway, self.publisher, self.count = db_path, gateway, publisher, token_counter
        self.runs = RunBindings(db_path, gateway)
        db = connect(db_path)
        try:
            migrate(db, HEADS["continuation"])
        finally:
            db.close()

    def _row(self, job_id):
        with transaction(self.path) as db:
            row = db.execute("SELECT * FROM continuation_jobs WHERE job_id=:job_id", {"job_id": job_id}).fetchone()
        if row is None:
            raise KeyError(job_id)
        return {**dict(row), "request": json.loads(row["request"]), "record": json.loads(row["record"])}

    def _measurement(self, model, messages, tools=()):
        value = self.count({"model": model, "messages": messages, "tools": list(tools)}) if self.count else None
        if value is None:
            return {"tokens": None, "measure": "unknown"}
        if type(value) is int:
            value = {"tokens": value, "measure": "estimated"}
        if not isinstance(value, dict) or value.get("measure") not in {"exact", "estimated", "utf8_byte_estimate", "unknown"}:
            raise ValueError("counter must label its measurement exact, estimated, utf8_byte_estimate or unknown")
        if value["measure"] == "unknown":
            return {"tokens": None, "measure": "unknown"}
        if type(value.get("tokens")) is not int or value["tokens"] < 0:
            raise ValueError("a known token measurement needs a nonnegative count")
        return deepcopy(value)

    @staticmethod
    def _limit(model, reserve=0):
        if type(reserve) is not int or reserve < 0:
            raise ValueError("continuation reserve must be nonnegative tokens")
        limit, _ = input_limit(model)
        if limit is None:
            return None
        if limit <= reserve:
            raise CapacityUnknown("output and continuation reserves leave no input capacity")
        return limit - reserve

    def _base(self, snapshot):
        source_ref = snapshot.get("context_source_ref")
        if not source_ref:
            return {"text": "", "covered_sources": []}, None
        try:
            reference = json.loads(source_ref)
        except (ValueError, TypeError):
            return {"text": "", "covered_sources": []}, None
        if not isinstance(reference, dict) or reference.get("schema") != REF_SCHEMA:
            return {"text": "", "covered_sources": []}, None
        published = self.publisher.read(reference["ref"])
        if any(published["ref"].get(key) != reference["ref"].get(key)
               for key in ("origin", "object_id", "version_id")):
            raise Conflict("memory read returned a different source version")
        record = json.loads(published["text"])
        if (record.get("schema") != SCHEMA or record.get("run_id") != snapshot["spec"]["run_id"]
                or record.get("scope") != snapshot["spec"]["scope"]):
            raise Conflict("memory source belongs to a different Run or scope")
        if (record["memory_message"] not in snapshot["messages"]
                and (record["memory_message"] is not None or record["memory"] != {"text": "", "covered_sources": []})):
            raise Conflict("the adopted memory message was changed or removed")
        return record["memory"], record["memory_message"]

    @staticmethod
    def can_retain_initial_context(snapshot):
        from .context.measurement import needs_initial_refresh
        return (snapshot["status"] == "waiting" and snapshot["turn_count"] == 0
                and snapshot.get("waiting_reason") == "context_refresh"
                and not needs_initial_refresh({**snapshot["spec"], "model": _model(snapshot)},
                                              messages=snapshot["messages"]))

    def _prepare(self, job_id, request, snapshot):
        target_model = _model(snapshot)
        self._limit(target_model, request["continuation_reserve"])
        memory, previous = self._base(snapshot)
        if self.can_retain_initial_context(snapshot):
            return {"snapshot": snapshot, "memory": memory, "previous_message": previous,
                    "selected_sources": [], "generation": 0, "draft": memory, "retained_context": True}
        messages = snapshot["messages"]
        derived = set(request["derived_message_ids"])
        if not derived <= {m["message_id"] for m in messages if m["role"] == "user" and m != previous}:
            raise ValueError("derived_message_ids must name existing non-memory user messages")
        retained = {message["message_id"]: message for message in request.get("retained_messages", [])}
        if not retained.keys() <= derived or any(message["role"] != "user" for message in retained.values()):
            raise ValueError("retained messages must project declared user-role sources")
        candidates = _compressible(messages, previous, derived, retained)
        requested_cut = request["source_message_ids"]
        if requested_cut is not None:
            requested_cut = set(requested_cut)
            allowed = {m["message_id"] for group in candidates for m in group}
            if not requested_cut or not requested_cut <= allowed:
                raise ValueError("source cut must preserve unclassified user/system messages and the latest native group")
            chosen = []
            for group in candidates:
                ids = {m["message_id"] for m in group}
                if ids & requested_cut:
                    if not ids <= requested_cut:
                        raise ValueError("source cut cannot split an assistant/tool group")
                    chosen.append(group)
            candidates = chosen
        elif candidates:
            candidates = select_groups(snapshot, target_model, candidates, retained, self._measurement)
        if not candidates:
            raise CapacityUnknown("no complete compressible group is available")
        record = {"snapshot": snapshot, "memory": memory, "previous_message": previous,
                  "selected_sources": [_source(request["run_id"], group) for group in candidates],
                  "generation": 0}
        # An older generated memory can carry a real scientific synthesis.
        # An earlier directory is already in the saved snapshot, never nest it.
        text = archive_text(snapshot, job_id)
        inherited = memory.get("inherited", memory["text"] if not memory.get("directory") else "")
        if inherited:
            text = inherited + "\n" + text
        record["draft"] = {**self._merge(record, text), "directory": True}
        if inherited:
            record["draft"]["inherited"] = inherited
        return record

    def remaining_source_ids(self, snapshot, request):
        with transaction(self.path) as db:
            previous = db.execute("""SELECT record FROM continuation_jobs
                WHERE run_id=:run_id AND status='applied' ORDER BY rowid DESC LIMIT 1""",
                {"run_id": snapshot["spec"]["run_id"]}).fetchone()
        if previous is None:
            return None
        receipt = json.loads(previous["record"])["receipt"]
        if (snapshot.get("context_version", 0) != receipt["context_version"]
                or snapshot["turn_count"] != receipt["turn_count"]):
            return None
        _, previous_memory = self._base(snapshot)
        remaining = _compressible(snapshot["messages"], previous_memory, set(request["derived_message_ids"]),
                                  {message["message_id"] for message in request.get("retained_messages", [])})
        identifiers = [item["message_id"] for group in remaining for item in group]
        requested = request.get("source_message_ids")
        if requested is not None and not set(requested) <= set(identifiers):
            return []
        return identifiers

    def submit(self, job_id: str, *, run_id: str, model: dict, budget: dict,
               memory_target_tokens: int, source_message_ids=None,
               derived_message_ids=(), continuation_reserve: int = 0, start: bool = True,
               fallback_models=(), reuse_draft_from=None, retained_messages=()) -> dict:
        """Select original groups. Legacy client planning parameters remain readable."""
        if not job_id.strip() or not isinstance(budget, dict) or type(memory_target_tokens) is not int or memory_target_tokens <= 0:
            raise ValueError("job identity, explicit budget object and positive memory token target are required")
        request = json.loads(encode(dict(run_id=run_id, model=model, budget=budget,
            memory_target_tokens=memory_target_tokens, derived_message_ids=list(derived_message_ids),
            source_message_ids=list(source_message_ids) if source_message_ids is not None else None,
            continuation_reserve=continuation_reserve)))
        if fallback_models:
            request["fallback_models"] = deepcopy(list(fallback_models))
        if retained_messages:
            request["retained_messages"] = deepcopy(list(retained_messages))
        if reuse_draft_from is not None:
            request["reuse_draft_from"] = reuse_draft_from
        try:
            old = self._row(job_id)
        except KeyError:
            old = None
        if old:
            if old["request"] != request:
                raise Conflict("job_id already identifies a different continuation")
            return self.sync(job_id) if start else self.get(job_id)
        snapshot = self.gateway.get(run_id)
        if snapshot["status"] != "waiting" or snapshot.get("waiting_reason") not in CONTEXT_REASONS:
            raise NotReady("source organization requires a recorded context capacity boundary")
        if self.remaining_source_ids(snapshot, request) == [] and not self.can_retain_initial_context(snapshot):
            raise NotReady("this context boundary is already adopted; resume remains with the owner")
        status = "ready"
        if reuse_draft_from is not None:
            prior = self._row(reuse_draft_from)
            if (prior["run_id"] != run_id or prior["status"] != "needs_capacity"
                    or not prior["record"].get("draft") or not self._organizer_bindings(prior)):
                raise Conflict("Draft reuse requires a completed needs_capacity result for this Run")
            record = deepcopy(prior["record"])
            record.pop("error", None)
            record.update(reuse_draft_from=reuse_draft_from,
                          organizer_job_id=record.get("organizer_job_id", reuse_draft_from))
            status = "ready"
        else:
            try:
                record = self._prepare(job_id, request, snapshot)
            except CapacityUnknown as exc:
                status, record = "needs_capacity", {"snapshot": snapshot, "error": str(exc)}
        record["planning_fingerprint"] = planning_fingerprint(snapshot, request)
        with transaction(self.path, write=True, owner=("continuation", run_id)) as db:
            old = db.execute("SELECT request FROM continuation_jobs WHERE job_id=:job_id", {"job_id": job_id}).fetchone()
            if old:
                if old["request"] != encode(request):
                    raise Conflict("job_id already identifies a different continuation")
            else:
                if db.execute("""SELECT 1 FROM continuation_jobs WHERE run_id=:run_id
                    AND status IN ('running','ready','publishing','applying')""", {"run_id": run_id}).fetchone():
                    raise Conflict("this Run already has an unfinished continuation")
                db.execute("""INSERT INTO continuation_jobs(job_id,run_id,request,status,record)
                    VALUES(:job_id,:run_id,:request,:status,:record)""",
                    dict(job_id=job_id, run_id=run_id, request=encode(request), status=status, record=encode(record)))
        return self.sync(job_id) if start else self.get(job_id)

    def organizer_spec(self, job_id: str) -> dict | None:
        bindings = self._organizer_bindings(self._row(job_id))
        return json.loads(bindings[-1]["spec"]) if bindings else None

    def organizer_snapshot(self, job_id: str) -> dict | None:
        """Read the saved native observation without another Host fetch."""
        bindings = self._organizer_bindings(self._row(job_id))
        return json.loads(bindings[-1]["snapshot"]) if bindings and bindings[-1]["snapshot"] else None

    def organizer_runs(self, run_id: str) -> list[dict]:
        """Original Organizer ownership, including completed and retired jobs."""
        with transaction(self.path) as db:
            rows = db.execute("""SELECT r.run_id,r.cursor,r.snapshot IS NOT NULL AS observed,r.control_data
                FROM continuation_jobs j
                JOIN auxiliary_runs r ON r.owner='continuation:' || j.job_id
                WHERE j.run_id=:run ORDER BY j.rowid,r.rowid""", {"run": run_id}).fetchall()
        result = []
        for row in rows:
            spec = json.loads(row["control_data"])["spec"]
            result.append({key: row[key] for key in ("run_id", "cursor", "observed")} |
                          {"scope": spec["scope"], "session_id": spec["domain"].get("session_id")})
        return result

    def _organizer_bindings(self, row):
        return self.runs.rows("continuation:" + row["record"].get("organizer_job_id", row["job_id"]))

    def planning_state(self, job_id: str) -> dict:
        """Read-only owner metadata; never exports the archived native snapshot."""
        row = self._row(job_id)
        record = row["record"]
        return {"fingerprint": record.get("planning_fingerprint") or
                    planning_fingerprint(record["snapshot"], row["request"]),
                "has_draft": bool(record.get("draft")) and bool(self._organizer_bindings(row)), "status": row["status"]}

    def owner_state(self, job_id: str, *, changes=None, expected=None) -> dict:
        """Atomically merge owner receipts, isolated from sync/apply records.

        All writers use the source Run's continuation lock. expected is a
        partial compare-and-swap, for commands delivered outside the transaction.
        This optional owner column is only needed by automatic auxiliary recovery.
        """
        with transaction(self.path) as db:
            row = db.execute("SELECT run_id FROM continuation_jobs WHERE job_id=:job", {"job": job_id}).fetchone()
        if row is None:
            raise KeyError(job_id)
        with transaction(self.path, write=changes is not None, owner=("continuation", row["run_id"])) as db:
            value = json.loads(db.execute("SELECT owner_record FROM continuation_jobs WHERE job_id=:job", {"job": job_id}).fetchone()[0])
            if expected is not None and any(value.get(key) != item for key, item in expected.items()):
                raise Conflict("continuation owner receipt changed concurrently")
            if changes is not None:
                value.update(deepcopy(changes))
                db.execute("UPDATE continuation_jobs SET owner_record=:record WHERE job_id=:job",
                           {"record": encode(value), "job": job_id})
        return value

    def retire(self, job_id: str, reason: str) -> dict:
        row = self._row(job_id)
        owner = "continuation:" + job_id
        with transaction(self.path, write=True, owner=("continuation", row["run_id"])) as db:
            latest = db.execute("SELECT status,record FROM continuation_jobs WHERE job_id=:job", {"job": job_id}).fetchone()
            if latest["status"] in {"running", "ready", "publishing", "applying"}:
                record = json.loads(latest["record"])
                record["error"] = reason
                organizer = db.execute("""SELECT branch_id,snapshot FROM auxiliary_runs
                    WHERE owner=:owner ORDER BY rowid DESC LIMIT 1""", {"owner": owner}).fetchone()
                if organizer and (organizer["snapshot"] is None
                        or json.loads(organizer["snapshot"])["status"] not in {"completed", "cancelled", "failed"}):
                    RunBindings.enqueue(db, owner, organizer["branch_id"], "cancel", {}, "retire")
                db.execute("UPDATE continuation_jobs SET status='cancelled',record=:record WHERE job_id=:job",
                           {"record": encode(record), "job": job_id})
        self.runs.flush(owner)
        return self.get(job_id)

    @staticmethod
    def _merge(record, text):
        if not isinstance(text, str) or not text.strip():
            raise ValueError("a complete nonempty working memory is required")
        old = record["memory"]
        sources = {source["id"]: source for source in [*old["covered_sources"], *record["selected_sources"]]}
        return {"text": text, "covered_sources": list(sources.values())}

    def sync(self, job_id: str, *, on_run_observed=None) -> dict:
        """Drain a pre-upgrade reservation, never dispatch a replacement Run."""
        row = self._row(job_id)
        if row["status"] != "running":
            return self.get(job_id)
        owner = "continuation:" + job_id
        self.runs.command(owner, "cancel", {}, "runtime-selection")
        self.runs.refresh(owner, on_snapshot=(lambda branch, snap: on_run_observed(snap))
                          if on_run_observed is not None else None)
        runs = [project_run(item) for item in self.runs.rows(owner)]
        if any(run["status"] not in TERMINAL or not run["events_complete"] for run in runs):
            return self.get(job_id)
        source = row["record"]["snapshot"]
        current = self.gateway.get(row["run_id"])
        if (self.can_retain_initial_context(current)
                and current.get("context_version", 0) == source.get("context_version", 0)
                and current["messages"][:len(source["messages"])] == source["messages"]):
            source = current
        try:
            record = self._prepare(job_id, row["request"], source)
            status = "ready"
        except CapacityUnknown as exc:
            record, status = {"snapshot": source, "error": str(exc)}, "needs_capacity"
        record["usage"] = usage_sum([run["usage"] for run in runs])
        with transaction(self.path, write=True, owner=("continuation", row["run_id"])) as db:
            db.execute("""UPDATE continuation_jobs SET record=:record,status=:status
                WHERE job_id=:job AND status='running'""",
                {"job": job_id, "record": encode(record), "status": status})
        return self.get(job_id)

    def _selection(self, row, current):
        record, original = row["record"], row["record"]["snapshot"]
        if (current.get("context_version", 0) != original.get("context_version", 0)
                or current["messages"][:len(original["messages"])] != original["messages"]):
            raise Conflict("another context selection or source edit requires a new source cut")
        if record.get("retained_context"):
            messages, memory_message = deepcopy(current["messages"]), record["previous_message"]
        else:
            remove = {message["message_id"] for source in record["selected_sources"] for message in source["messages"]}
            if record["previous_message"]:
                remove.add(record["previous_message"]["message_id"])
            memory_message = _message("continuation-memory-" + digest([row["job_id"], record["draft"]]),
                record["draft"]["text"])
            messages, inserted = [], False
            retained = {message["message_id"]: message for message in row["request"].get("retained_messages", [])}
            for message in current["messages"]:
                if message["message_id"] in remove:
                    if message["message_id"] in retained:
                        projection = deepcopy(retained[message["message_id"]])
                        projection["message_id"] = row["job_id"] + ":retained:" + message["message_id"]
                        messages.append(projection)
                    if not inserted:
                        messages.append(memory_message)
                        inserted = True
                else:
                    messages.append(message)
            if not inserted:
                raise Conflict("the selected source cut is no longer in the Run")
        _groups(messages)
        model = _model(current)
        limit = self._limit(model, row["request"]["continuation_reserve"])
        measurement = self._measurement(model, messages, current["spec"].get("tools", []))
        if measurement["measure"] == "exact" and limit is not None and measurement["tokens"] > limit:
            raise CapacityUnknown(f"complete selected context needs {measurement['tokens']} tokens; actual input allowance is {limit}")
        reserved_output, reserve_basis = output_reserve(model)
        return messages, memory_message, {**measurement, "input_allowance": limit,
            "context_window": model.get("context_window"), "output_reserve": reserved_output,
            "output_reserve_basis": reserve_basis,
            "continuation_reserve": row["request"]["continuation_reserve"], "model": model}

    def apply(self, job_id: str) -> dict:
        """Publish provenance and update context only; NEVER implicitly resume.

        Expected revisions prevent loss of concurrent inputs/control. A lost
        response replays the saved exact command. Definitive HTTP 409 without
        acceptance permits a fresh selection on the next call, never silent
        overwriting of another context version. All I/O is outside write locks.
        """
        row = self._row(job_id)
        if row["status"] == "applied":
            return self.get(job_id)
        if row["status"] not in {"ready", "publishing", "applying"}:
            raise NotReady("a complete organized result is required before context replacement")
        if row["status"] == "ready":
            current = self.gateway.get(row["run_id"])
            if current["status"] not in {"paused", "waiting"}:
                raise NotReady("the original Run must reach its stopped boundary")
            try:
                messages, memory_message, measure = self._selection(row, current)
            except (CapacityUnknown, Conflict) as exc:
                with transaction(self.path, write=True, owner=("continuation", row["run_id"])) as db:
                    record = row["record"]
                    record["error"] = str(exc)
                    db.execute("""UPDATE continuation_jobs SET status=:status,record=:record
                        WHERE job_id=:job_id AND status='ready'""",
                        dict(status="needs_capacity" if isinstance(exc, CapacityUnknown) else "stale", record=encode(record), job_id=job_id))
                return self.get(job_id)
            record = row["record"]
            generation = record["generation"]
            identifier = "continuation-" + digest([job_id, generation])
            organizers = self._organizer_bindings(row)
            manifest = {"schema": SCHEMA, "job_id": job_id, "run_id": row["run_id"],
                "scope": current["spec"]["scope"], "memory": record["draft"], "memory_message": memory_message,
                "source_context_version": current.get("context_version", 0), "source_revision": current["revision"],
                "observed_event_cursor": current["last_event_seq"], "through_turn": current["turn_count"],
                "base_source_ref": current.get("context_source_ref"), "measurement": measure,
                "selected_messages": [{"message_id": m["message_id"], "sha256": digest(m)} for m in messages],
                "organizer_run_id": organizers[-1]["run_id"] if organizers else None,
                "usage": record.get("usage", {})}
            record.update(publication={"scope": manifest["scope"], "kind": "research_context",
                "title": "Research context continuation", "text": encode(manifest),
                "sources": [{"run_id": row["run_id"], "context_version": manifest["source_context_version"],
                             "revision": current["revision"],
                             "covered_sources": [] if record.get("retained_context") else record["selected_sources"]}],
                "object_id": identifier, "operation_id": "publish:" + identifier},
                command={"messages": messages, "expected_revision": current["revision"],
                         "command_id": "apply:" + identifier})
            from .context.measurement import needs_initial_refresh
            if current["turn_count"] == 0 and needs_initial_refresh(
                    {**current["spec"], "model": _model(current)}, messages=messages, measurement=measure):
                record["command"]["initial_context_refresh"] = True
            with transaction(self.path, write=True, owner=("continuation", row["run_id"])) as db:
                db.execute("UPDATE continuation_jobs SET status='publishing',record=:record WHERE job_id=:job_id AND status='ready'",
                           dict(record=encode(record), job_id=job_id))
            row = self._row(job_id)
        if row["status"] == "publishing":
            ref = self.publisher.publish_text(**row["record"]["publication"])
            source_ref = encode({"schema": REF_SCHEMA, "ref": {**ref, "scope": row["record"]["snapshot"]["spec"]["scope"]}})
            with transaction(self.path, write=True, owner=("continuation", row["run_id"])) as db:
                latest = db.execute("SELECT status,record FROM continuation_jobs WHERE job_id=:job_id", {"job_id": job_id}).fetchone()
                record = json.loads(latest["record"])
                # A conflict/reselection may have reused this status during I/O.
                matches = latest["status"] == "publishing" and all(
                    record.get(key) == row["record"][key] for key in ("generation", "publication", "command"))
                if matches:
                    record["source_ref"] = source_ref
                    record["command"]["source_ref"] = source_ref
                    db.execute("UPDATE continuation_jobs SET status='applying',record=:record WHERE job_id=:job_id",
                               dict(record=encode(record), job_id=job_id))
            if not matches:
                return self.get(job_id)
            row = self._row(job_id)
        if row["status"] == "applying":
            try:
                receipt = self.gateway.update_context(row["run_id"], **row["record"]["command"])
            except Exception as exc:
                if getattr(exc, "status", None) == 409:
                    with transaction(self.path, write=True, owner=("continuation", row["run_id"])) as db:
                        latest = db.execute("SELECT status,record FROM continuation_jobs WHERE job_id=:job_id", {"job_id": job_id}).fetchone()
                        record = json.loads(latest["record"])
                        if latest["status"] == "applying" and all(
                                record.get(key) == row["record"][key] for key in ("generation", "publication", "command")):
                            record["generation"] += 1
                            record["error"] = str(exc)
                            for key in ("publication", "command", "source_ref"):
                                record.pop(key, None)
                            db.execute("UPDATE continuation_jobs SET status='ready',record=:record WHERE job_id=:job_id",
                                       dict(record=encode(record), job_id=job_id))
                    return self.get(job_id)
                raise
            if (receipt["spec"]["run_id"] != row["run_id"]
                    or receipt.get("context_source_ref") != row["record"]["source_ref"]):
                raise Conflict("context update receipt does not identify this adoption")
            with transaction(self.path, write=True, owner=("continuation", row["run_id"])) as db:
                latest = db.execute("SELECT status,record FROM continuation_jobs WHERE job_id=:job_id", {"job_id": job_id}).fetchone()
                record = json.loads(latest["record"])
                if latest["status"] == "applying" and all(
                        record.get(key) == row["record"][key] for key in ("generation", "publication", "command")):
                    record["receipt"] = {key: receipt.get(key) for key in
                        ("revision", "context_version", "context_source_ref", "turn_count", "status", "waiting_reason")}
                    record.pop("error", None)
                    db.execute("UPDATE continuation_jobs SET status='applied',record=:record WHERE job_id=:job_id",
                               dict(record=encode(record), job_id=job_id))
        return self.get(job_id)

    def get(self, job_id: str) -> dict:
        row = self._row(job_id)
        record, source = row["record"], row["record"]["snapshot"]
        bindings = self._organizer_bindings(row)
        organizer = None
        error = record.get("error")
        if bindings:
            run = project_run(bindings[-1])
            organizer = {key: run[key] for key in ("run_id", "status", "waiting_reason", "usage", "event_cursor")}
            if error is None and run["status"] == "waiting":
                error = run["error"]
        return {"job_id": job_id, "run_id": row["run_id"], "status": row["status"],
            "ready_for_apply": row["status"] in {"ready", "publishing", "applying"},
            "scope": deepcopy(source["spec"]["scope"]), "budget_group_id": source["spec"].get("budget_group_id"),
            "source_cursor": {"context_version": source.get("context_version", 0),
                              "revision": source["revision"], "event_seq": source["last_event_seq"]},
            "organizer": organizer, "memory": deepcopy(record.get("draft")),
            "source_ref": record.get("source_ref"), "receipt": record.get("receipt"),
            "organizer_measurement": record.get("organizer_measurement"),
            "usage": record.get("usage", {}), "error": error}

    def pending_ids(self) -> list[str]:
        with transaction(self.path) as db:
            return [row[0] for row in db.execute("SELECT job_id FROM continuation_jobs WHERE status IN ('running','ready','publishing','applying') ORDER BY rowid")]
