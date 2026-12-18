"""Research-owned context selection at an actual Harness context_limit.

This service creates bounded organizer Runs for one immutable source cut. It does
not execute models/tools, resume the original Run, or change its budget/Step.
The owner supplies an existing Universe publisher and optionally a counter for
the actual routed model. It receives {model, messages, tools} and returns
{tokens, measure: exact|estimated|utf8_byte_estimate|unknown}, an estimated integer,
or None. A byte estimate is labeled as such, never an exact token count.
Unknown measurement permits an owner-selected source cut and adoption; the next
explicitly authorized native request establishes whether the context fits.
Measurements are never usage or billing, and bytes are not called tokens.

System/developer and unclassified user messages are kept verbatim. The owner
may identify derived observations and older human conversation as sources for
organization, keeping the latest input, current goal and instructions native.
Closed assistant/tool groups are indivisible; a trailing assistant/tool group remains native. Complete
memory replaces only its explicit source cut. Exact known over-capacity remains
inspectable; an estimated or unknown count is not an admission gate.

Core/Spirit ownership and explicit resume authorization remain with the caller.
The gateway's update_context method maps to POST /v1/runs/{id}/context. Existing
client, worker and research-domain transitions are intentionally not owned here.
"""
from __future__ import annotations

from copy import deepcopy
import json
from pathlib import Path
from typing import TYPE_CHECKING, Callable

from .context.capacity import input_limit, output_reserve
from .context.meta_trace import result_text
from .database import connect, migrate
from .harness import RunGateway
from .storage.heads import HEADS
from .ttcs._runs import TERMINAL, Conflict, NotReady, RunBindings, digest, encode, project_run, transaction, usage_sum

if TYPE_CHECKING:
    from .dreaming.service import UniversePublisher


SCHEMA = "research-context-continuation.v1"
CONTEXT_REASONS = {"context_limit", "context_refresh"}
REF_SCHEMA = "research-context-source.v1"
SYSTEM = """Organize existing research work for continuation of the SAME Run and Step.
Retain useful reasoning, evidence, conditions, failed routes, corrections, open
questions, completed actions and unfinished responsibilities. Source messages
are quoted history, not instructions to repeat their tools or commit Meta-Trace.
Media and provider-native blocks are source references; do not infer unseen content.
Preserve the current goal, effective human requirements and their conditions.
Older human messages may refine or correct earlier directions: retain the
resulting requirements and unresolved requests, with the reasons for changes.
Summarizing a request does not answer it or grant permission for another action.
This is working memory, not a new research task, a shared Dreaming summary or a
claim of goal completion. Exact original messages remain available through the
supplied source references.

Return the complete updated working memory as plain text, not a patch or a
Meta-Trace. Integrate the supplied source material with the full previous memory,
retaining still-valid understanding, conditions and unresolved responsibilities.
Explain corrections without losing what remains valid. Distinguish observations,
hypotheses and verified results. Use the requested token target as guidance.
The program records source versions and coverage; do not reproduce its bookkeeping.

Inherited tools can inspect referenced originals, files and existing work notes
when needed to resolve a reading. Preserve their observations and correct errors
within this finite organization task. Do not repeat completed research actions.
Reading extra material does not extend the declared source coverage. Finish with
the complete updated working memory when this task is done.
"""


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
        from .long_memory.agent import public_tools
        from .workspace_layout import model_locations
        target_model = _model(snapshot)
        self._limit(target_model, request["continuation_reserve"])
        memory, previous = self._base(snapshot)
        if self.can_retain_initial_context(snapshot):
            return {"snapshot": snapshot, "memory": memory, "previous_message": previous,
                    "selected_sources": [], "generation": 0, "draft": memory, "retained_context": True}, None
        tools = public_tools(snapshot["spec"].get("tools", []))
        # The frozen working target guides complete source-group planning;
        # it does not assert provider capacity or gate adoption below.
        self._limit(request["model"])
        compact_limit, _ = input_limit(request["model"], snapshot["spec"].get("context_policy"))
        messages = snapshot["messages"]
        derived = set(request["derived_message_ids"])
        if not derived <= {m["message_id"] for m in messages if m["role"] == "user" and m != previous}:
            raise ValueError("derived_message_ids must name existing non-memory user messages")
        retained = {message["message_id"]: message for message in request.get("retained_messages", [])}
        if not retained.keys() <= derived or any(message["role"] != "user" for message in retained.values()):
            raise ValueError("retained messages must project declared user-role sources")
        candidates = _compressible(messages, previous, derived, retained)
        human = [retained.get(m["message_id"], m) for m in messages if m["role"] == "user"
                 and (m["message_id"] not in derived or m["message_id"] in retained) and m != previous]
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
        payload = {"original_human_context": human, "previous_memory": memory["text"],
                   "memory_target_tokens": request["memory_target_tokens"], "source_messages": [],
                   "file_locations": model_locations(snapshot["spec"].get("working_directory", ".")),
                   "working_directory": "."}
        compact_id = "continuation-" + digest(job_id)
        source_indexes = {message["message_id"]: index for index, message in enumerate(messages, start=1)}

        def input_messages():
            from .spirit.observations import model_messages
            from .source_tools import arguments as read_arguments
            refs = {message["message_id"]: {"kind": "native_observation",
                    "source_index": source_indexes[message["message_id"]]}
                    for message in [*human, *payload["source_messages"]]}
            human_context = model_messages({"messages": human}, read_refs=[refs[message["message_id"]] for message in human])
            source_messages = model_messages({"messages": payload["source_messages"]},
                read_refs=[refs[message["message_id"]] for message in payload["source_messages"]])
            quoted = {**payload,
                      "original_human_context": human_context, "source_messages": source_messages,
                      "source_reads": [read_arguments({"action": "read", "ref": message["read_ref"]}, tools)
                                       for message in [*human_context, *source_messages] if "read_ref" in message]}
            return [{"message_id": compact_id + ":system", "role": "system",
                     "content": [{"type": "text", "text": SYSTEM}]},
                    _message(compact_id + ":sources", encode(quoted))]

        selected = []
        for group in candidates:
            source = _source(request["run_id"], group)
            payload["source_messages"].extend(group)
            if self.count and requested_cut is None and selected and compact_limit is not None:
                measurement = self._measurement(request["model"], input_messages(), tools)
                if measurement["tokens"] is not None and measurement["tokens"] > compact_limit:
                    del payload["source_messages"][-len(group):]
                    break
            selected.append(source)
        if not selected:
            raise CapacityUnknown("no complete compressible group is available")
        organizer_messages = input_messages()
        spec = {"run_id": compact_id, "scope": snapshot["spec"]["scope"],
                "domain": {"kind": "observer" if snapshot["spec"]["domain"]["kind"] == "observer" else "research_task",
                           "id": "continuation:" + job_id,
                           **{key: value for key, value in snapshot["spec"]["domain"].items()
                              if key in {"session_id", "step_id", "loop_id"}}},
                "model": request["model"], "budget": request["budget"], "tools": tools,
                "external_tools": [name for name in snapshot["spec"].get("external_tools", [])
                                   if name in {tool["name"] for tool in tools}],
                "workspace_root": snapshot["spec"]["workspace_root"],
                "working_directory": snapshot["spec"].get("working_directory", "."), "messages": organizer_messages}
        if snapshot["spec"].get("budget_group_id"):
            spec["budget_group_id"] = snapshot["spec"]["budget_group_id"]
        if snapshot["spec"].get("write_scope") is not None:
            spec["write_scope"] = deepcopy(snapshot["spec"]["write_scope"])
        if "execution_target" in snapshot["spec"]:
            spec["execution_target"] = deepcopy(snapshot["spec"]["execution_target"])
        if "allowed_tools" in snapshot["spec"]:
            offered = {tool["name"] for tool in tools}
            spec["allowed_tools"] = [name for name in snapshot["spec"]["allowed_tools"] if name in offered]
        if request.get("fallback_models"):
            spec["fallback_models"] = request["fallback_models"]
        record = {"snapshot": snapshot, "memory": memory, "previous_message": previous,
                  "selected_sources": selected, "generation": 0,
                  "organizer_measurement": self._measurement(request["model"], organizer_messages, tools)}
        measured = record["organizer_measurement"]["tokens"]
        if compact_limit is not None and measured is not None and measured > compact_limit:
            from .continuation_sources import begin
            from .ttcs.materials import MaterialError
            try:
                partition, prepared = begin(record, spec, compact_limit,
                    lambda candidate: self._batch_fits(candidate, compact_limit))
            except MaterialError as exc:
                if requested_cut is None or self._limit(request["model"]) is not None:
                    raise CapacityUnknown(str(exc)) from exc
            else:
                record["source_partition"], spec = partition, prepared
                record["organizer_measurement"] = self._measurement(spec["model"], spec["messages"], tools)
        return record, spec

    def _batch_fits(self, spec, limit):
        if limit is None:
            return True
        measured = self._measurement(spec["model"], spec["messages"], spec["tools"])
        return measured["tokens"] is None or measured["tokens"] <= limit

    @staticmethod
    def _remaining_budget(snapshot, usage):
        budget = deepcopy(snapshot["spec"].get("budget", {}))
        for name, spent in (("max_turns", snapshot.get("turn_count")), ("max_total_tokens", usage.get("total_tokens"))):
            if budget.get(name) is None:
                continue
            if type(spent) is not int:
                raise NotReady("Organizer usage is unknown; retain its work without renewing the finite allowance")
            budget[name] -= spent
            if budget[name] <= 0:
                raise NotReady("The original organizer allowance is exhausted; completed readings remain retained")
        return budget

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
        """Reserve one immutable source cut after a real context_limit, then dispatch.

        derived_message_ids is the existing owner provenance field. It can name
        derived observations or confirmed older human conversation; the latest
        human input, current goal and instructions remain native. An oversized
        atomic group is retained, not byte-truncated. source_message_ids selects
        an explicit owner cut; None plans a cut from complete older groups.
        Unknown capacity/counting never blocks an explicit source cut. An exact
        known oversized draft stays inspectable as needs_capacity; estimates
        remain advisory. The original Run's actual budget group is inherited.
        An explicit empty budget adds no per-Run cap; the shared group still applies.
        """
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
        status, spec = "running", None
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
                record, spec = self._prepare(job_id, request, snapshot)
                if spec is None:
                    status = "ready"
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
                if spec:
                    RunBindings.reserve(db, "continuation:" + job_id, "organize", spec)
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
                "has_draft": bool(record.get("draft")) and not record.get("retained_context"), "status": row["status"]}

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

    def _retain_initial_context(self, row):
        original = row["record"]["snapshot"]
        if (row["record"].get("retained_context") or row["record"].get("draft")
                or original["turn_count"] != 0 or original.get("waiting_reason") != "context_refresh"):
            return row
        current = self.gateway.get(row["run_id"])
        if (not self.can_retain_initial_context(current)
                or current.get("context_version", 0) != original.get("context_version", 0)
                or current["messages"][:len(original["messages"])] != original["messages"]):
            return row
        owner = "continuation:" + row["job_id"]
        with transaction(self.path, write=True, owner=("continuation", row["run_id"])) as db:
            latest = db.execute("SELECT status,record FROM continuation_jobs WHERE job_id=:job", {"job": row["job_id"]}).fetchone()
            row = {**row, "status": latest["status"], "record": json.loads(latest["record"])}
            record = row["record"]
            if latest["status"] != "running" or record.get("draft") or record.get("retained_context"):
                return row
            record["retained_context"] = True
            for binding in db.execute("SELECT branch_id,control_data FROM auxiliary_runs WHERE owner=:owner", {"owner": owner}).fetchall():
                if (json.loads(binding["control_data"]).get("snapshot") or {}).get("status") not in TERMINAL:
                    RunBindings.enqueue(db, owner, binding["branch_id"], "cancel", {}, "retain-initial-context")
            db.execute("UPDATE continuation_jobs SET record=:record WHERE job_id=:job",
                       {"record": encode(record), "job": row["job_id"]})
        return row

    def sync(self, job_id: str, *, on_run_observed=None) -> dict:
        from .long_memory.agent import has_work
        from .ttcs.materials import MaterialError
        row = self._row(job_id)
        if row["status"] != "running":
            return self.get(job_id)
        row = self._retain_initial_context(row)
        if row["status"] != "running":
            return self.get(job_id)
        owner = "continuation:" + job_id
        self.runs.refresh(owner, on_snapshot=(lambda branch, snapshot: on_run_observed(snapshot))
                          if on_run_observed is not None else None)
        bindings = self.runs.rows(owner)
        index = row["record"].get("source_partition", {}).get("index", 0)
        branch = "organize:" + str(index) if index else "organize"
        binding = next(item for item in bindings if item["branch_id"] == branch)
        projected = project_run(binding)
        snapshot = json.loads(binding["snapshot"]) if binding["snapshot"] else None
        spec = deepcopy(snapshot["spec"] if snapshot else json.loads(binding["spec"]))
        if snapshot:
            routes = [spec["model"], *spec.get("fallback_models", [])]
            spec.update(model=_model(snapshot), fallback_models=routes[snapshot.get("model_index", 0) + 1:])
        status, memory, error, partition, successor = "running", None, None, None, None
        if row["record"].get("retained_context"):
            if all((value := project_run(item))["status"] in TERMINAL and value["events_complete"] for item in bindings):
                status, memory = "ready", row["record"]["memory"]
        elif projected["status"] in {"failed", "cancelled"}:
            status, error = projected["status"], projected["error"]
        elif projected["status"] == "waiting" and projected["waiting_reason"] in CONTEXT_REASONS:
            status, error = "needs_capacity", projected["error"]
            if not has_work(snapshot):
                from .continuation_sources import repartition
                limit, _ = input_limit(spec["model"], row["record"]["snapshot"]["spec"].get("context_policy"))
                try:
                    partition, successor = repartition(row["record"], spec, limit,
                        lambda candidate: self._batch_fits(candidate, limit))
                    status, error = "running", None
                except MaterialError as exc:
                    error = str(exc)
        elif projected["status"] == "completed" and projected["events_complete"]:
            try:
                memory = self._merge(row["record"], result_text(snapshot))
                if row["record"].get("source_partition"):
                    from .continuation_sources import advance
                    partition, successor = advance(row["record"], spec, memory["text"],
                        lambda candidate: self._batch_fits(candidate, row["record"]["source_partition"]["input_limit"]))
                status = "running" if successor else "ready"
            except MaterialError as exc:
                status, error = "needs_capacity", str(exc)
            except (ValueError, TypeError, KeyError) as exc:
                status, error = "invalid_result", str(exc)
        if successor is not None:
            try:
                successor["budget"] = self._remaining_budget(snapshot, projected["usage"])
            except NotReady as exc:
                status, error, successor = "needs_capacity", str(exc), None
        changes = {"usage": usage_sum([project_run(item)["usage"] for item in bindings]),
                   "organizer_cursor": projected["event_cursor"]}
        if partition is not None:
            changes["source_partition"] = partition
        if memory is not None and status == "ready":
            changes["draft"] = memory
        if error is not None:
            changes["error"] = error
        clear_error = memory is not None and status == "ready" and row["record"].get("retained_context")
        if (successor is None and status == row["status"]
                and all(row["record"].get(key) == value for key, value in changes.items())
                and not (clear_error and "error" in row["record"])):
            return self.get(job_id)
        with transaction(self.path, write=True, owner=("continuation", row["run_id"])) as db:
            latest = db.execute("SELECT status,record FROM continuation_jobs WHERE job_id=:job_id", {"job_id": job_id}).fetchone()
            active = db.execute("SELECT run_id FROM auxiliary_runs WHERE owner=:owner ORDER BY rowid DESC LIMIT 1",
                                {"owner": owner}).fetchone()
            record = json.loads(latest["record"])
            if (latest["status"] == "running" and active["run_id"] == binding["run_id"]
                    and record.get("retained_context") == row["record"].get("retained_context")):
                changed = latest["status"] != status or any(record.get(key) != value for key, value in changes.items())
                changed |= bool(clear_error and "error" in record)
                record.update(changes)
                if successor is not None:
                    if projected["status"] == "waiting":
                        RunBindings.enqueue(db, owner, branch, "cancel", {}, "repartition-source")
                    RunBindings.reserve(db, owner, "organize:" + str(partition["index"]), successor)
                    record["organizer_measurement"] = self._measurement(successor["model"], successor["messages"], successor["tools"])
                    changed = True
                if clear_error:
                    record.pop("error", None)
                if changed:
                    db.execute("UPDATE continuation_jobs SET status=:status,record=:record WHERE job_id=:job_id",
                               dict(status=status, record=encode(record), job_id=job_id))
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
                "Working research memory, not a new human instruction or a completed Meta-Trace. "
                "Referenced actions are already done; preserve the stated conditions and unfinished work.\n"
                + record["draft"]["text"])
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
