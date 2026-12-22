"""Session working memory over frozen research events, using the common Run outbox."""
from __future__ import annotations

from copy import deepcopy
from contextlib import nullcontext
import json
from pathlib import Path

from aros_research.context.capacity import input_limit, output_limit, output_reserve
from aros_research.context.compiler import text_message
from aros_research.continuation import ContinuationService
from aros_research.core import allowance, models
from aros_research.core.context_policy import working_target
from aros_research.core.dispatch import dispatch, register_related_run
from aros_research.core.service import decoded
from aros_research.core.store import encode, identity, now
from aros_research.human_identity import attributed
from aros_research.storage.sql import json_bool
from aros_research.support_parent import SPIRIT_MEMORY_ACTORS
from aros_research.ttcs import Conflict, NotReady
from .observations import SCHEMA as OBSERVATIONS_SCHEMA, model_asset, model_messages, project

SCHEMA = "session-spirit-memory.v1"
SOURCE_KIND = "session_spirit_memory"
ACTOR = "SessionSpirit"
DEFAULT_TARGET_TOKENS = 16_000
EVENT_KINDS = ("message", "step_committed", "goal_revised", "decision_requested",
               "decision_resolved", "decision_withdrawn", "instructions_revised", "mode_revised", "run_consumed")
KINDS_SQL = ",".join(":kind" + str(index) for index in range(len(EVENT_KINDS)))
KIND_PARAMS = {"kind" + str(index): kind for index, kind in enumerate(EVENT_KINDS)}
PROMPT = Path(__file__).resolve().parents[1] / "context" / "prompts" / "spirit_memory.md"


def latest(service, session_id):
    return decoded(service.store.one("SELECT * FROM research_spirit_memory WHERE session_id=:session ORDER BY revision DESC LIMIT 1",
                                    {"session": session_id}), "content", "artifacts", "source_cut")


def published_context(memory):
    """Unknown legacy coverage never removes human records from a working view."""
    if not memory or memory.get("through_event") is None:
        return None
    cut = memory.get("source_cut")
    if isinstance(cut, str):
        cut = json.loads(cut)
    return {"schema": SCHEMA, "session_id": memory["session_id"], "revision": memory["revision"],
            "run_id": memory["run_id"], "through_event": memory["through_event"], "source_cut": cut,
            "content": deepcopy(memory["content"])}


def _previous_content(previous):
    if previous is None:
        return None
    if "record" in previous:
        return {"coverage": previous["coverage"], "content": _previous_content(previous["record"])}
    value = {"content": deepcopy(previous["content"])}
    if previous.get("coverage"):
        value["coverage"] = previous["coverage"]
    if previous.get("artifacts"):
        value["artifacts"] = [model_asset(asset) for asset in previous["artifacts"]]
    return value


def _goal_content(goals):
    # Intervening revisions remain in the frozen sources, outside the active goals.
    active = goals if len(goals) < 3 else (goals[0], goals[-1])
    return [{key: goal[key] for key in ("goal", "reason") if key in goal} for goal in active]


def _core_memory_content(memory):
    if memory is None:
        return None
    value = {key: deepcopy(memory[key]) for key in ("dense", "sparse") if key in memory}
    if isinstance(memory.get("ref"), dict):
        value["read_ref"] = {key: memory["ref"][key] for key in ("origin", "object_id", "version_id")
                             if key in memory["ref"]}
    return value


def recovery_sources(snapshot, checkpoint, *, matches):
    if checkpoint.get("schema") != SCHEMA:
        return [], []
    saved = {message["message_id"]: message for message in checkpoint.get("messages", [])}
    derived, retained = [], []
    for message in snapshot["messages"]:
        identifier = message["message_id"]
        if identifier not in saved or not matches(message, saved[identifier]):
            continue
        if identifier == "spirit-memory-previous":
            derived.append(identifier)
        elif identifier == "spirit-memory-goals":
            body = json.loads(saved[identifier]["content"][0]["text"])
            reference = body.get("core_memory_reference")
            if not isinstance(reference, dict) or not {"dense", "sparse"}.intersection(reference):
                continue
            body["core_memory_reference"] = {key: value for key, value in reference.items()
                                             if key not in {"dense", "sparse"}}
            projection = deepcopy(message)
            projection["content"][0]["text"] = encode(body)
            derived.append(identifier)
            retained.append(projection)
    return derived, retained


class SpiritMemory:
    def __init__(self, service, *, application=None, token_counter=None, child_work=None, publication_guard=None,
                 child_work_view=None):
        self.service, self.app, self.count = service, application, token_counter
        self.child_work = child_work
        self.child_work_view = child_work_view
        self.publication_guard = publication_guard or (lambda session_id: nullcontext())

    def _events(self, session_id, after, *, limit=256):
        from aros_research.storage.sql import json_text
        message_id = json_text(self.service.db.dialect, "e.data", "message_id")
        step_id = json_text(self.service.db.dialect, "e.data", "step_id")
        return self.service.store.all(f"""SELECT e.*,COALESCE(m.content,t.meta_trace,'') AS material FROM research_events e
            LEFT JOIN research_messages m ON e.kind='message' AND m.id={message_id}
            LEFT JOIN research_steps t ON e.kind='step_committed' AND t.id={step_id}
            WHERE e.session_id=:session AND e.seq>:after
            AND e.kind IN ({KINDS_SQL}) AND (e.kind!='run_consumed' OR EXISTS(
                SELECT 1 FROM research_runs r WHERE r.session_id=e.session_id AND r.kind!='auxiliary'
                AND r.id={self._event_run_sql()})) ORDER BY e.seq LIMIT :limit""",
            {**KIND_PARAMS, "session": session_id, "after": after, "limit": limit})

    def _event_run_sql(self):
        from aros_research.storage.sql import json_text
        return json_text(self.service.db.dialect, "e.data", "run_id")

    def _native(self, session_id, run_id, *, snapshots=None):
        run = self.service.store.one("SELECT snapshot FROM research_runs WHERE id=:run AND session_id=:session",
                                     {"run": run_id, "session": session_id})
        if not run or not run["snapshot"]:
            return {"run_id": run_id, "availability": "unknown"}, []
        snapshot = json.loads(run["snapshot"])
        source = {"run_id": run_id, "revision": snapshot["revision"]}
        if snapshots is not None:
            key = (run_id, snapshot["revision"])
            if key not in snapshots:
                old = self.service.store.one("SELECT id FROM research_native_snapshots WHERE run_id=:run AND revision=:revision",
                                             {"run": run_id, "revision": snapshot["revision"]})
                snapshots[key] = {"id": old["id"] if old else identity("native"), "session": session_id,
                                  "run": run_id, "revision": snapshot["revision"],
                                  "snapshot": run["snapshot"], "created": now()}
            source["snapshot_id"] = snapshots[key]["id"]
        initial_ids = {message["message_id"] for message in snapshot["spec"]["messages"]}
        tail = [deepcopy(message) for message in snapshot.get("messages", []) if message["message_id"] not in initial_ids]
        return source, tail

    def _record(self, event, *, snapshots=None):
        service = self.service
        row = decoded(event, "data")
        row.pop("material", None)
        data, kind = row["data"], row["kind"]
        if kind == "message":
            row["record"] = decoded(service.store.require("research_messages", data["message_id"]), "content")
        elif kind == "step_committed":
            step = decoded(service.store.require("research_steps", data["step_id"]), "meta_trace", "artifacts", "checkpoint")
            row["record"] = {key: step[key] for key in ("id", "ordinal", "loop_id", "role", "phase", "run_id", "meta_trace", "artifacts")}
            row["record"]["checkpoint"] = {key: step["checkpoint"].get(key) for key in
                ("goal_revision", "workspace_snapshot", "completed_run_snapshot", "environment_snapshots", "spirit_memory")}
        elif kind == "goal_revised":
            row["record"] = service.store.one("SELECT * FROM research_goals WHERE session_id=:session AND revision=:revision",
                                              {"session": row["session_id"], "revision": data["revision"]})
        elif kind == "instructions_revised":
            from aros_research.core.instructions import read
            row["record"] = read(service, row["session_id"], target=data["target"], revision=data["revision"])
        elif kind in {"decision_requested", "decision_resolved", "decision_withdrawn"}:
            decision = decoded(service.store.require("research_decisions", data["decision_id"]),
                               "options", "questions", "answers")
            if kind == "decision_requested":
                decision.update(status="pending", answer=None, answers=None, resolved_at=None)
                if data.get("inquiry"):
                    # A later Step may now own the wait. Preserve the original publication here.
                    source = service.store.require("research_messages", data["message_id"])
                    decision.update(status="open", run_id=source["source_run_id"],
                                    tool_call_id=source["source_tool_call_id"])
            elif kind == "decision_withdrawn":
                decision["withdrawal_reason"] = data["reason"]
            row["record"] = decision
        elif kind == "run_consumed":
            source, tail = self._native(row["session_id"], data["run_id"], snapshots=snapshots)
            # Native media/replay stays in the frozen snapshot, not encoded as
            # memory-model prose. The same projection governs input sizing.
            row["record"] = {"native_source": source,
                             "new_native_messages": project({**source, "messages": tail})["messages"]}
        return row

    def _formal_answer(self, record):
        """Match only the actual final JSON that produced a committed Core record."""
        from aros_research.context.meta_trace import is_meta_trace, parse_meta_trace, result_source, result_text
        from aros_research.storage.sql import json_text
        run_id = record["data"]["run_id"]
        step_id = json_text(self.service.db.dialect, "e.data", "step_id")
        saved = self.service.store.one(f"""SELECT s.id,s.ordinal,s.role,s.meta_trace,r.snapshot,e.seq
            FROM research_runs r JOIN research_steps s ON s.id=r.step_id AND s.run_id=r.id
            JOIN research_events e ON e.session_id=s.session_id AND e.kind='step_committed'
                AND e.seq<:event
            WHERE r.id=:run AND s.status='committed' AND r.snapshot IS NOT NULL
            AND {step_id}=s.id ORDER BY e.seq DESC LIMIT 1""",
            {"run": run_id, "event": record["seq"]})
        if saved is None:
            return None
        snapshot = json.loads(saved["snapshot"])
        if snapshot.get("status") != "completed" or snapshot["revision"] != record["record"]["native_source"].get("revision"):
            return None
        text = result_text(snapshot)
        try:
            # Extra prose and earlier drafts are not duplicates of the formal record.
            authored = json.loads(text)
            if not is_meta_trace(authored) or parse_meta_trace(text, step_id=saved["ordinal"], actor=saved["role"]) != json.loads(saved["meta_trace"]):
                return None
        except ValueError:
            return None
        message_id = result_source(run_id, snapshot)["source_message_id"]
        return {"message_id": message_id, "event_seq": saved["seq"]} if message_id else None

    def _conversation_copies(self, record):
        from aros_research.storage.sql import json_text
        service = self.service
        run_id = record["data"]["run_id"]
        event_message = json_text(service.db.dialect, "e.data", "message_id")
        params = {"session": record["session_id"], "run": run_id, "event": record["seq"]}
        identities = [message["message_id"].rsplit(":", 1)[0]
                      for message in record["record"]["new_native_messages"]
                      if message["role"] == "user" and message["message_id"].endswith(":" + run_id)]
        delivered = []
        for offset in range(0, len(identities), 200):
            selected = {f"message{i}": identifier for i, identifier in enumerate(identities[offset:offset + 200])}
            names = ",".join(":" + key for key in selected)
            delivered.extend(service.store.all(f"""SELECT m.id,m.content,o.payload,e.seq AS event_seq
                FROM research_messages m JOIN research_outbox o
                    ON o.command_id='input:'||:run||':'||m.id AND m.session_id=o.session_id
                JOIN research_events e ON e.session_id=m.session_id AND e.kind='message' AND {event_message}=m.id
                WHERE m.id IN ({names}) AND m.session_id=:session AND o.run_id=:run AND o.operation='input'
                    AND e.seq<:event""", {**params, **selected}))
        prepared = service.store.one(f"""SELECT e.seq FROM research_events e
            WHERE e.session_id=:session AND e.kind='run_prepared' AND {self._event_run_sql()}=:run
                AND e.seq<:event ORDER BY e.seq LIMIT 1""", params)
        published = service.store.all(f"""SELECT m.content,m.source_message_id,e.seq AS event_seq
            FROM research_events e JOIN research_messages m
                ON e.session_id=m.session_id AND e.kind='message' AND {event_message}=m.id
            WHERE e.session_id=:session AND e.seq>:prepared AND e.seq<:event
                AND m.source_run_id=:run AND m.source_message_id IS NOT NULL AND m.source_tool_call_id IS NULL""",
            {**params, "prepared": prepared["seq"]}) if prepared else []
        copies = {}
        for row in delivered:
            payload, content = json.loads(row["payload"]), json.loads(row["content"])
            prefix = payload.get("content", [])[:len(content) + 1]
            if (payload.get("message_id") == row["id"] + ":" + run_id and payload.get("role") == "user"
                    and len(prefix) == len(content) + 1 and prefix[1:] == content):
                copies[payload["message_id"]] = {"event_seq": row["event_seq"], "prefix": prefix}
        for row in published:
            copies[row["source_message_id"]] = {"event_seq": row["event_seq"], "content": json.loads(row["content"])}
        return copies

    @staticmethod
    def _without_conversation_copy(message, projected, copy, read_ref):
        from .publication import is_response
        content = message.get("content", [])
        reference = {"type": "source_reference", "content_type": "text", "read_ref": read_ref}
        if "prefix" in copy:
            prefix = copy["prefix"]
            if (message["role"] == "user" and content[:len(prefix)] == prefix
                    and all(block.get("type") == "text" for block in prefix[1:])):
                projected["content"][1:len(prefix)] = [reference]
        elif message["role"] == "assistant":
            published = copy["content"]
            text_blocks = [(index, block) for index, block in enumerate(content) if block.get("type") == "text"]
            if len(published) == len(text_blocks) == 1 and published[0].get("type") == "text":
                (index, block), text = text_blocks[0], published[0]["text"]
                if block["text"] == text:
                    projected["content"][index] = reference
                else:
                    try:
                        authored = json.loads(block["text"])
                    except ValueError:
                        authored = None
                    if isinstance(authored, dict) and is_response(authored) and authored.get("message") == text:
                        authored.pop("message")
                        projected["content"][index]["text"] = encode(authored)

    def _model_record(self, record, source_ref, *, formal_answer=None, conversation_copies=None):
        kind, original = record["kind"], record.get("record", {})
        ref = {**source_ref, "view": "record", "event_seq": record["seq"]}
        value = {"kind": kind, "read_ref": ref}
        if kind == "message":
            original = attributed(original)
            value["record"] = {key: deepcopy(original[key]) for key in ("actor", "recipient", "kind", "content") if key in original}
        elif kind == "step_committed":
            value["record"] = {key: deepcopy(original[key]) for key in ("ordinal", "role", "phase", "meta_trace")}
            value["record"]["artifacts"] = [model_asset(asset) for asset in original["artifacts"]]
        elif kind == "run_consumed":
            messages, refs = [], {}
            for index, message in enumerate(original["new_native_messages"], start=1):
                refs[message["message_id"]] = {**ref, "message_index": index}
                if formal_answer and message["message_id"] == formal_answer["message_id"]:
                    message = {**message, "content": [block for block in message.get("content", []) if block.get("type") != "text"]}
                    if not message["content"] and not message.get("tool_calls"):
                        continue
                messages.append(message)
            projected = model_messages(
                {"schema": OBSERVATIONS_SCHEMA, "messages": messages},
                read_refs=[refs[message["message_id"]] for message in messages])
            for message, item in zip(messages, projected, strict=True):
                copy = (conversation_copies or {}).get(message["message_id"])
                if copy is None:
                    continue
                read_ref = ({**source_ref, "view": "record", "event_seq": copy["event_seq"]}
                            if copy["supplied"] else refs[message["message_id"]])
                self._without_conversation_copy(message, item, copy, read_ref)
                item["read_ref"] = refs[message["message_id"]]
            value["record"] = {"new_native_messages": projected}
        else:
            fields = {"goal_revised": ("goal", "reason"), "instructions_revised": ("target", "content", "reason"),
                      "decision_requested": ("question", "options", "questions", "status", "answer", "answers"),
                      "decision_resolved": ("question", "options", "questions", "status", "answer", "answers"),
                      "decision_withdrawn": ("question", "options", "questions", "status", "withdrawal_reason"),
                      "mode_revised": ("mode", "previous_mode")}[kind]
            body = record["data"] if kind == "mode_revised" else original
            value["record"] = {key: deepcopy(body[key]) for key in fields if key in body}
        return value

    def _base(self, session_id, memory, *, snapshots=None):
        if memory:
            previous = deepcopy(memory)
            if memory.get("through_event") is None:
                previous["coverage"] = "unknown_legacy_response"
                previous["native_source"], _ = self._native(session_id, memory["run_id"], snapshots=snapshots)
            return previous
        from aros_research.history import inherited
        historical = inherited(self.service, session_id)
        if historical and historical.get("spirit_memory"):
            return {"coverage": "historical_only", "origin": historical.get("origin"),
                    "record": deepcopy(historical["spirit_memory"])}
        return None

    def _goals(self, session_id, through):
        changed = self.service.store.one("""SELECT data FROM research_events WHERE session_id=:session
            AND seq<=:through AND kind='goal_revised' ORDER BY seq DESC LIMIT 1""", {"session": session_id, "through": through})
        revision = json.loads(changed["data"])["revision"] if changed else 1
        return self.service.store.all("SELECT * FROM research_goals WHERE session_id=:session AND revision<=:revision ORDER BY revision",
                                      {"session": session_id, "revision": revision})

    def _measure(self, value):
        text = encode(value)
        return self.count(text) if self.count else len(text.encode("utf-8"))

    def _input_limit(self, model):
        return ContinuationService._limit(model)

    def _due(self, rows, model, policy):
        if not rows or len(rows) == 256:
            return bool(rows)
        # A byte bound is a materialization trigger, not an invented token count.
        # Metadata-only events can point to large tool observations or human
        # revisions. Measure their source without freezing snapshots during discovery.
        material = [row["data"] + row["material"] if row["material"] else encode(self._record(row))
                    for row in rows]
        # Only new material can trigger a rewrite. The previous account is
        # included when sizing the actual input, once per consolidation.
        text = "\n".join(material)
        limit = self._input_limit(model)
        target = (policy or {}).get("target_input_tokens")
        if self.count and (target or limit):
            # Provider headroom applies to the model's capacity, never twice
            # to a smaller working target chosen for this Session.
            trigger = limit * 3 // 4 if limit else target
            return self.count(text) >= min(trigger, target or trigger)
        return len(text.encode("utf-8")) >= 65536

    def due_sessions(self, *, cache=None):
        """Accept a worker-held dict across polls; restart or omission causes cold reads.

        Cache only observation keys and due results, never material or coverage.
        Eligibility remains a live SQL query, including pauses and pending jobs.
        """
        rows = self.service.store.all(f"""SELECT s.id,s.created_at,
            COALESCE(m.revision,0) AS memory_revision,COALESCE(m.through_event,0) AS through_event,
            COALESCE(c.revision,0) AS config_revision,p.policy,
            CASE WHEN rs.actor IS NOT NULL THEN rs.actor ELSE 'default' END AS model_actor,
            COALESCE(rs.revision,rd.revision,0) AS model_revision,
            (SELECT MAX(e.seq) FROM research_events e WHERE e.session_id=s.id AND e.kind IN ({KINDS_SQL})
                AND (e.kind!='run_consumed' OR EXISTS(SELECT 1 FROM research_runs r
                    WHERE r.id={self._event_run_sql()} AND r.session_id=e.session_id AND r.kind!='auxiliary'))) AS source_seq
            FROM research_sessions s
            LEFT JOIN research_spirit_memory m ON m.session_id=s.id AND m.revision=(
                SELECT MAX(previous.revision) FROM research_spirit_memory previous WHERE previous.session_id=s.id)
            LEFT JOIN research_spirit_memory_config c ON c.session_id=s.id
            LEFT JOIN research_context_policies p ON p.session_id=s.id
            LEFT JOIN research_role_models rs ON rs.session_id=s.id AND rs.actor='SessionSpirit'
                AND NOT COALESCE({json_bool(self.service.db.dialect, 'rs.config', 'inherit')}, FALSE)
            LEFT JOIN research_role_models rd ON rd.session_id=s.id AND rd.actor='default'
            WHERE s.paused=0 AND s.cancelled=0
            AND NOT EXISTS(SELECT 1 FROM research_deleted_objects d WHERE d.kind='session' AND d.id=s.id AND d.deleted_at IS NOT NULL)
            AND NOT EXISTS(SELECT 1 FROM research_spirit_memory_jobs j WHERE j.session_id=s.id
                AND (j.state='running' OR (j.state='needs_attention' AND j.base_revision>=COALESCE(
                    m.revision,0))))
            ORDER BY s.id""", KIND_PARAMS)
        result, observed = [], set()
        target = self.service.db.target
        for row in rows:
            if row["source_seq"] is None or row["source_seq"] <= row["through_event"]:
                continue
            key = (target, row["id"])
            observed.add(key)
            stamp = (row["created_at"], row["source_seq"], row["memory_revision"], row["through_event"],
                     row["model_actor"], row["model_revision"], row["config_revision"], row["policy"], self.count)
            previous = cache.get(key) if cache is not None else None
            if previous is not None and previous[0] == stamp:
                if previous[1]:
                    result.append(row["id"])
                continue
            events = self._events(row["id"], row["through_event"])
            model, _ = models.resolve(self.service, row["id"], ACTOR)
            policy = json.loads(row["policy"]) if row["policy"] is not None else working_target(model)
            due = self._due(events, model, policy)
            if cache is not None:
                cache[key] = (stamp, due)
            if due:
                result.append(row["id"])
        if cache is not None:
            for key in list(cache):
                if key[0] == target and key not in observed:
                    del cache[key]
        return result

    def pending_ids(self):
        return [row["id"] for row in self.service.store.all(
            "SELECT id FROM research_spirit_memory_jobs WHERE state='running' ORDER BY created_at,id")]

    def configuration(self, session_id):
        self.service.store.require("research_sessions", session_id)
        return self.service.store.one("SELECT * FROM research_spirit_memory_config WHERE session_id=:session", {"session": session_id}) or {
            "session_id": session_id, "revision": 0, "memory_target_tokens": DEFAULT_TARGET_TOKENS}

    def configure(self, session_id, *, memory_target_tokens, expected_revision=None, command_id=None):
        if type(memory_target_tokens) is not int or memory_target_tokens <= 0:
            raise ValueError("Spirit memory target must be positive tokens")
        request = dict(session_id=session_id, memory_target_tokens=memory_target_tokens, expected_revision=expected_revision)
        with self.service.store.transaction(session_id, command_id=command_id):
            saved = self.service.store.replay(command_id, "spirit_memory_config", request)
            if saved:
                return saved
            current = self.configuration(session_id)
            if expected_revision is not None and current["revision"] != expected_revision:
                raise Conflict("Spirit memory configuration changed")
            config = {"session_id": session_id, "memory_target_tokens": memory_target_tokens,
                      "revision": current["revision"] + 1, "updated_at": now()}
            self.service.db.execute("""INSERT INTO research_spirit_memory_config(session_id,revision,memory_target_tokens,updated_at)
                VALUES(:session_id,:revision,:memory_target_tokens,:updated_at) ON CONFLICT(session_id) DO UPDATE SET
                revision=excluded.revision,memory_target_tokens=excluded.memory_target_tokens,updated_at=excluded.updated_at""", config)
            self.service.store.remember(command_id, "spirit_memory_config", request, config)
            return config

    def view(self, session_id, *, limit=50, before=None):
        if type(limit) is not int or not 1 <= limit <= 100:
            raise ValueError("Memory job page limit must be in 1..100")
        after = ""
        params = {"session": session_id, "limit": limit + 1}
        if before is not None:
            cursor = self.service.store.require("research_spirit_memory_jobs", before)
            if cursor["session_id"] != session_id:
                raise KeyError(before)
            after = " AND (created_at<:created OR (created_at=:created AND id<:id))"
            params.update(created=cursor["created_at"], id=before)
        rows = self.service.store.all("SELECT id FROM research_spirit_memory_jobs WHERE session_id=:session" + after
                                       + " ORDER BY created_at DESC,id DESC LIMIT :limit", params)
        memory = latest(self.service, session_id)
        public_memory = {key: memory[key] for key in (
            "session_id", "revision", "run_id", "content", "artifacts", "created_at",
            "through_event", "source_cut", "job_id")} if memory else None
        return {"session_id": session_id, "configuration": self.configuration(session_id),
                "latest": public_memory, "jobs": [self.get(row["id"]) for row in rows[:limit]],
                "next_before": rows[limit - 1]["id"] if len(rows) > limit else None}

    def request(self, session_id, *, force=False, command_id=None, shared_snapshot=None, parent=None):
        if type(force) is not bool:
            raise ValueError("force must be boolean")
        service = self.service
        command = {"session_id": session_id, "force": force}
        from aros_research.long_memory.children import freeze_parent
        parent = freeze_parent(session_id, parent)
        if parent is not None:
            command["parent"] = parent
        planned = self._plan_request(session_id, command, command_id, shared_snapshot, parent)
        with service.store.transaction(session_id, command_id=command_id):
            result = self._existing_request(session_id, command, command_id, parent)
            if result is None:
                result = planned.get("existing")
            if result is None:
                if not force and self._needs_attention(session_id):
                    return None
                # Only inputs to this cut must still agree. Appended research
                # events and unrelated auxiliary observations belong to later work.
                if self._planning_inputs(session_id) != planned.get("inputs"):
                    raise Conflict("Memory inputs changed while planning; request the current version")
                result = {"job_id": None}
                if "spec" in planned:
                    for native in planned["snapshots"]:
                        old = service.store.one("SELECT id FROM research_native_snapshots WHERE run_id=:run AND revision=:revision",
                                                 {"run": native["run"], "revision": native["revision"]})
                        if old and old["id"] != native["id"]:
                            raise Conflict("A native source was frozen concurrently; replan with its saved identity")
                        if not old:
                            service.db.execute("""INSERT INTO research_native_snapshots(id,session_id,run_id,revision,snapshot,created_at)
                                VALUES(:id,:session,:run,:revision,:snapshot,:created)""", native)
                    spec, job = planned["spec"], planned["job"]
                    run_id, job_id = spec["run_id"], job["id"]
                    spec["budget_group_id"] = allowance.register(service, session_id)
                    register_related_run(service, spec, actor=ACTOR)
                    payload = {"spec": spec, "initial_context_refresh": True} if planned["initial_refresh"] else spec
                    service.store.enqueue(session_id, run_id, "create", payload, "create:" + run_id)
                    service.db.execute("""INSERT INTO research_spirit_memory_jobs
                        (id,session_id,base_revision,after_event,through_event,request,run_id,state,created_at)
                        VALUES(:id,:session,:base,:after,:through,:request,:run,'running',:created)""", job)
                    service.store.save_run_context(run_id, planned["checkpoint"], serialized=planned["checkpoint_json"])
                    service.store.event(session_id, "spirit_memory_requested", {
                        "job_id": job_id, "run_id": run_id, "through_event": job["through"]})
                    result = {"job_id": job_id}
            service.store.remember(command_id, "spirit_memory", command, result)
        return self.get(result["job_id"]) if result["job_id"] else None

    def _existing_request(self, session_id, command, command_id, parent):
        service = self.service
        saved = service.store.replay(command_id, "spirit_memory", command)
        if saved is not None:
            return saved
        active = service.store.one("SELECT id,request FROM research_spirit_memory_jobs WHERE session_id=:session AND state='running'",
                                   {"session": session_id})
        if active:
            if parent is not None and json.loads(active["request"]).get("parent") != parent:
                raise Conflict("The active Memory task already has a different parent")
            return {"job_id": active["id"]}
        return None

    def _needs_attention(self, session_id):
        return self.service.store.one("""SELECT 1 FROM research_spirit_memory_jobs j WHERE session_id=:session AND state='needs_attention'
            AND base_revision>=COALESCE((SELECT MAX(revision) FROM research_spirit_memory m WHERE m.session_id=j.session_id),0)""",
                                      {"session": session_id}) is not None

    def _planning_inputs(self, session_id):
        from aros_research.core.context_policy import configuration
        service = self.service
        service.lifecycle.ensure_active("session", session_id)
        session = decoded(service.store.require("research_sessions", session_id), "scope")
        if session["paused"] or session["cancelled"]:
            raise NotReady("Session control holds new memory work")
        model, fallbacks = models.resolve(service, session_id, ACTOR)
        return {"session": {key: session[key] for key in ("id", "scope", "workspace_root", "working_directory",
                                                          "session_directory", "tools", "instructions")},
                "memory": latest(service, session_id), "configuration": self.configuration(session_id),
                "model": model, "fallback_models": fallbacks, "context": configuration(service, session_id)}

    def _plan_request(self, session_id, command, command_id, shared_snapshot, parent):
        service, force = self.service, command["force"]
        from aros_research.long_memory.children import task_domain
        # Native reads, file I/O and exact full-input measurement share a read
        # snapshot, never SQLite's writer. Publish the selected cut afterwards.
        with service.db.transaction():
            existing = self._existing_request(session_id, command, command_id, parent)
            if existing is not None:
                return {"existing": existing}
            if not force and self._needs_attention(session_id):
                return {}
            inputs = self._planning_inputs(session_id)
            session, memory, config = inputs["session"], inputs["memory"], inputs["configuration"]
            base_revision, after = (memory or {}).get("revision", 0), (memory or {}).get("through_event") or 0
            events = self._events(session_id, after)
            model, fallbacks = inputs["model"], inputs["fallback_models"]
            policy = inputs["context"]["context_policy"]
            if not events or (not force and not self._due(events, model, policy)):
                return {"inputs": inputs}
            job_id, run_id = identity("spirit_memory"), identity("run")
            snapshots = {}
            previous = self._base(session_id, memory, snapshots=snapshots)
            formal_answers = {}
            conversation_copies = {}
            from aros_research.long_memory.agent import execution, TASK_GUIDANCE
            from aros_research.source_tools import arguments as read_arguments
            from aros_research.workspace_layout import model_location
            capabilities = execution(service, session)
            directory = capabilities["working_directory"]
            self._input_limit(model)
            limit, reserved = input_limit(model, policy)
            output = output_limit(model)
            target = min(config["memory_target_tokens"], output) if output is not None else config["memory_target_tokens"]
            prompt = PROMPT.read_text() + ("\n\n" + TASK_GUIDANCE if capabilities["tools"] else "")

            def plan(records):
                through = records[-1]["seq"]
                through_message = max((record["record"]["seq"] for record in records if record["kind"] == "message"),
                    default=((memory or {}).get("source_cut") or {}).get("through_message", 0))
                source_ref = {"kind": SOURCE_KIND, "session_id": session_id, "job_id": job_id, "view": "sources"}
                native = [record.get("record", {}).get("native_source") for record in records]
                native.append((previous or {}).get("native_source"))
                cut = {"after_event": after, "through_event": through, "through_message": through_message,
                    "event_ids": [record["seq"] for record in records], "previous_revision": base_revision,
                    "ref": source_ref, "native_refs": [{**source_ref, "view": "native", **source}
                        for source in native if source and source.get("snapshot_id")]}
                request = {"schema": SCHEMA, "source_cut": cut, "previous_memory": previous, "configuration": config,
                    "goals": self._goals(session_id, through), "records": records,
                    "legacy_shared_instructions": session["instructions"],
                    "core_memory_reference": deepcopy((shared_snapshot or {}).get("history_memory")),
                    "input_measure": "estimated_tokens" if self.count else "utf8_bytes",
                    "input_limit": limit, "output_reserve": reserved,
                    "output_reserve_basis": output_reserve(model)[1], "context_policy": deepcopy(policy),
                    "memory_directory": capabilities["memory_directory"],
                    "source_working_directory": capabilities["source_working_directory"],
                    "model": model, "fallback_models": fallbacks}
                if parent is not None:
                    request["parent"] = parent
                if self.child_work is not None:
                    request["child_work_required"] = True
                core_memory = _core_memory_content(request["core_memory_reference"])
                messages = [text_message("spirit-memory-system", "system", prompt),
                    text_message("spirit-memory-goals", "user", encode({"goals": _goal_content(request["goals"]),
                        "source_range": {"after_event": after, "through_event": through},
                        "source_read": read_arguments({"action": "read", "ref": source_ref}, capabilities["tools"]),
                        "memory_target_tokens": target, "legacy_shared_instructions": request["legacy_shared_instructions"],
                        "core_memory_reference": {key: value for key, value in core_memory.items()
                                                  if key not in {"dense", "sparse"}} if core_memory else None,
                        "research_root": model_location(".", directory), "working_directory": ".",
                        "memory_directory": model_location(capabilities["memory_directory"], directory),
                        "source_working_directory": model_location(capabilities["source_working_directory"], directory)})),
                    text_message("spirit-memory-previous", "user", "Complete previous memory:\n" + encode(_previous_content(previous)))]
                derived = ["spirit-memory-previous"]
                if core_memory:
                    messages.insert(2, text_message("spirit-memory-core", "user",
                        "Quoted Core research memory:\n" + encode(core_memory)))
                    derived.insert(0, "spirit-memory-core")
                formal_events = {record["seq"] for record in records if record["kind"] == "step_committed"}
                message_events = {record["seq"] for record in records if record["kind"] == "message"}
                for record in records:
                    ident = "spirit-memory-event:" + str(record["seq"])
                    formal = formal_answers.get(record["seq"])
                    if formal and formal["event_seq"] > after and formal["event_seq"] not in formal_events:
                        formal = None
                    copies = {identifier: {**copy, "supplied": copy["event_seq"] in message_events}
                              for identifier, copy in conversation_copies.get(record["seq"], {}).items()
                              if copy["event_seq"] <= after or copy["event_seq"] in message_events}
                    messages.append(text_message(ident, "user", "Quoted original research record:\n"
                        + encode(self._model_record(record, source_ref, formal_answer=formal, conversation_copies=copies))))
                    derived.append(ident)
                messages.append(text_message("spirit-memory-task", "user", "Return the complete integrated memory for this fixed source cut."))
                request["input_size"] = self._measure({"messages": messages, "tools": capabilities["tools"]})
                return request, messages, derived

            records = []
            # Preserve a contiguous prefix of complete events. The next event
            # remains uncovered; an oversized first event waits for capacity.
            for event in events:
                record = self._record(event, snapshots=snapshots)
                if record["kind"] == "run_consumed" and record["data"].get("kind") == "core":
                    formal_answers[record["seq"]] = self._formal_answer(record)
                if record["kind"] == "run_consumed":
                    conversation_copies[record["seq"]] = self._conversation_copies(record)
                candidate = [*records, record]
                planned = plan(candidate)
                size = planned[0]["input_size"]
                over = size > limit if self.count and limit is not None else not self.count and size > 1048576
                if records and over:
                    break
                records = candidate
                request, messages, derived = planned
            cut, through = request["source_cut"], request["source_cut"]["through_event"]
            spec = {"run_id": run_id, "scope": session["scope"],
                    "domain": task_domain(session_id, job_id, parent),
                    "workspace_root": session["workspace_root"],
                    "model": model, "fallback_models": fallbacks, "messages": messages, "context_policy": policy}
            spec.update({key: value for key, value in capabilities.items()
                         if key not in {"memory_directory", "source_working_directory"}})
            selected = {ref["snapshot_id"] for ref in cut["native_refs"]}
            checkpoint = {"schema": SCHEMA, "memory_job_id": job_id,
                "source_cut": cut, "memory_target_tokens": target, "messages": messages, "derived_message_ids": derived}
            from aros_research.context.measurement import needs_initial_refresh
            return {"inputs": inputs, "spec": spec, "initial_refresh": needs_initial_refresh(spec),
                    "snapshots": [row for row in snapshots.values() if row["id"] in selected],
                    "job": {"id": job_id, "session": session_id, "base": base_revision, "after": after,
                            "through": through, "request": encode(request), "run": run_id, "created": now()},
                    "checkpoint": checkpoint, "checkpoint_json": encode(checkpoint)}

    def _run_control(self, run_id):
        row = self.service.store.one("""SELECT session_id,kind,actor,status,control_data,
            snapshot IS NOT NULL AS observed FROM research_runs WHERE id=:run""", {"run": run_id})
        if row is None:
            raise KeyError(run_id)
        row["control_data"] = json.loads(row["control_data"])
        return row

    def get(self, job_id, *, include_children=False, child_after=None, child_limit=100):
        """Read owner state; product readers opt into the saved child projection."""
        row = decoded(self.service.store.require("research_spirit_memory_jobs", job_id), "request")
        run = (self._run_control(row["run_id"])
               if row["run_id"] else {"status": None, "control_data": {"snapshot": {}}})
        from .memory_tool_errors import SpiritToolFailures
        error = SpiritToolFailures(self.service.db.target, row["run_id"], job_id, row["session_id"]).public_error(
            row["error"], row["state"])
        view = {"job_id": row["id"], "session_id": row["session_id"], "run_id": row["run_id"],
                "status": row["state"], "base_revision": row["base_revision"], "source_cut": row["request"]["source_cut"],
                "configuration": row["request"]["configuration"],
                "published_revision": row["published_revision"], "error": error,
                "run_status": run["status"], "waiting_reason": run["control_data"]["snapshot"].get("waiting_reason")}
        if not include_children or self.child_work_view is None:
            return view
        from ..long_memory.child_view import attach
        binding = (self.task_binding(row["run_id"]) if row["run_id"] else
                   {"owner": "spirit_memory", "job_id": job_id, "session_id": row["session_id"], "run_ids": []})
        if not row["run_id"]:
            binding["scope"] = json.loads(self.service.store.require("research_sessions", row["session_id"])["scope"])
        binding.update(child_after=child_after, child_limit=child_limit)
        return attach(view, self.child_work_view(binding))

    def task_binding(self, run_id):
        from aros_research.storage.sql import json_text
        service = self.service
        native = self._run_control(run_id)
        spec = native["control_data"]["spec"]
        if (native["kind"] != "auxiliary" or native["actor"] not in SPIRIT_MEMORY_ACTORS
                or spec["domain"]["kind"] != "research_task"):
            raise KeyError(run_id)
        job = decoded(service.store.require("research_spirit_memory_jobs", spec["domain"]["id"]), "request")
        if job["session_id"] != native["session_id"]:
            raise KeyError(run_id)
        domain_id = json_text(service.db.dialect, "control_data", "spec", "domain", "id")
        attempts = service.store.all(f"""SELECT id FROM research_runs
            WHERE session_id=:session AND kind='auxiliary' AND actor IN ('SessionSpirit','Memory/Spirit')
            AND {domain_id}=:job ORDER BY created_at,id""",
            {"session": job["session_id"], "job": job["id"]})
        return {"owner": "spirit_memory", "job_id": job["id"], "session_id": job["session_id"], "batch_id": None,
                "scope": spec["scope"],
                "domain": deepcopy(spec["domain"]), "parent": job["request"].get("parent"),
                "current_run_id": job["run_id"], "run_ids": [attempt["id"] for attempt in attempts]}

    def _child_state(self, row, snapshot):
        from aros_research.long_memory.children import inspect_children
        request = row["request"] if isinstance(row["request"], dict) else json.loads(row["request"])
        if self.child_work is None and not request.get("child_work_required"):
            return {"pending": [], "messages": []}
        return inspect_children(self.child_work, self.task_binding(snapshot["spec"]["run_id"]), snapshot,
                                required=request.get("child_work_required", False))

    def _task_inputs(self, job_id):
        rows = self.service.store.all("SELECT * FROM research_spirit_memory_inputs WHERE job_id=:job ORDER BY position",
                                      {"job": job_id})
        return [text_message("spirit-memory-human:" + row["command_id"], "user", row["text"]) for row in rows]

    def _append_task_inputs(self, job_id, spec):
        from aros_research.long_memory.children import append_messages
        return append_messages(spec, self._task_inputs(job_id))

    def _continue_children(self, row, snapshot, messages, initial_job_deliveries=()):
        from aros_research.long_memory.agent import successor
        from aros_research.long_memory.children import append_messages, CHILD_FEEDBACK
        from aros_research.ttcs._runs import digest
        service = self.service
        run_id = "memory-children-" + digest([row["id"], row["run_id"], messages, list(initial_job_deliveries)])
        usage = (service.gateway.usage(row["run_id"])
                 if snapshot["spec"].get("budget", {}).get("max_total_tokens") is not None else None)
        spec = append_messages(successor(snapshot, run_id, CHILD_FEEDBACK, usage=usage), messages)
        with service.store.transaction(row["session_id"]):
            current = service.store.require("research_spirit_memory_jobs", row["id"])
            if current["state"] != "running" or current["run_id"] != row["run_id"]:
                return
            session = service.store.require("research_sessions", row["session_id"])
            if session["paused"] or session["cancelled"]:
                return
            if (latest(service, row["session_id"]) or {}).get("revision", 0) != row["base_revision"]:
                service.db.execute("UPDATE research_spirit_memory_jobs SET state='conflict',error=:error WHERE id=:id",
                    {"error": "Published memory changed; the frozen candidate remains readable", "id": row["id"]})
                return
            self._append_task_inputs(row["id"], spec)
            register_related_run(service, spec, actor=ACTOR)
            payload = {"spec": spec, "initial_job_deliveries": list(initial_job_deliveries)} if initial_job_deliveries else spec
            service.store.enqueue(row["session_id"], run_id, "create", payload, "create:" + run_id)
            service.db.execute("UPDATE research_spirit_memory_jobs SET run_id=:run WHERE id=:id",
                               {"run": run_id, "id": row["id"]})
            service.store.copy_run_context(run_id, row["run_id"])
            service.store.event(row["session_id"], "spirit_memory_child_results", {
                "job_id": row["id"], "previous_run_id": row["run_id"], "run_id": run_id})

    def revise(self, session_id, *, content, expected_revision, command_id, source):
        from aros_research.database import migrate
        if (not isinstance(content, str) or not content.strip() or type(expected_revision) is not int
                or expected_revision < 0 or not isinstance(command_id, str) or not command_id.strip()):
            raise ValueError("Complete memory text, expected_revision and command_id are required")
        service = self.service
        migrate(service.db, "research_0018")
        request = dict(session_id=session_id, content=content, expected_revision=expected_revision, source=source)
        with service.store.transaction(session_id, command_id=command_id):
            saved = service.store.replay(command_id, "spirit_memory_revise", request)
            if saved:
                return saved
            service.store.require("research_sessions", session_id)
            previous = latest(service, session_id)
            if (previous or {}).get("revision", 0) != expected_revision:
                raise Conflict("The selected Spirit memory revision changed")
            revision, job_id = expected_revision + 1, identity("memory-revision")
            through = (previous or {}).get("through_event") or 0
            ref = {"kind": SOURCE_KIND, "session_id": session_id, "job_id": job_id, "view": "sources"}
            cut = {"after_event": through, "through_event": through,
                   "through_message": ((previous or {}).get("source_cut") or {}).get("through_message", 0),
                   "event_ids": [], "previous_revision": expected_revision, "ref": ref, "native_refs": []}
            authored = {"schema": SCHEMA, "source_cut": cut, "configuration": self.configuration(session_id),
                        "records": [], "source": source, "previous_revision": expected_revision}
            created = now()
            service.db.execute("""INSERT INTO research_spirit_memory_jobs
                (id,session_id,base_revision,after_event,through_event,request,run_id,state,published_revision,created_at)
                VALUES(:id,:session,:base,:through,:through,:request,NULL,'published',:revision,:created)""",
                {"id": job_id, "session": session_id, "base": expected_revision, "through": through,
                 "request": encode(authored), "revision": revision, "created": created})
            service.db.execute("""INSERT INTO research_spirit_memory
                (session_id,revision,run_id,content,artifacts,created_at,through_event,source_cut,job_id)
                VALUES(:session,:revision,NULL,:content,'[]',:created,:through,:cut,:job)""",
                {"session": session_id, "revision": revision, "content": encode({"memory": content, "source": source}),
                 "created": created, "through": through, "cut": encode(cut), "job": job_id})
            from .memory_feedback import publish
            publish(service, session_id, job_id, revision, through)
            result = {"session_id": session_id, "revision": revision, "job_id": job_id,
                      "content": content, "source_cut": cut}
            service.store.event(session_id, "spirit_memory_revised", {"revision": revision, "job_id": job_id, "source": source})
            service.store.remember(command_id, "spirit_memory_revise", request, result)
            return result

    def input(self, job_id, *, text, command_id, source):
        from aros_research.database import migrate
        if not isinstance(text, str) or not text.strip() or not isinstance(command_id, str) or not command_id.strip():
            raise ValueError("Original input text and command_id are required")
        service = self.service
        migrate(service.db, "research_0018")
        job = service.store.require("research_spirit_memory_jobs", job_id)
        request = dict(job_id=job_id, text=text, source=source)
        with service.store.transaction(job["session_id"], command_id=command_id):
            if not service.store.replay(command_id, "spirit_memory_input", request):
                job = service.store.require("research_spirit_memory_jobs", job_id)
                if job["state"] not in {"running", "needs_attention", "cancelled"}:
                    raise NotReady("The Memory task has settled; revise its published version")
                position = service.store.one("SELECT COALESCE(MAX(position),0)+1 AS n FROM research_spirit_memory_inputs WHERE job_id=:job",
                                             {"job": job_id})["n"]
                message_id = "spirit-memory-human:" + command_id
                service.db.execute("""INSERT INTO research_spirit_memory_inputs(job_id,position,command_id,text,source)
                    VALUES(:job,:position,:command,:text,:source)""",
                    {"job": job_id, "position": position, "command": command_id, "text": text, "source": encode(source)})
                run = service.store.require("research_runs", job["run_id"])
                if run["status"] not in {"completed", "failed", "cancelled"}:
                    service.store.enqueue(job["session_id"], job["run_id"], "input",
                        text_message(message_id, "user", text), message_id)
                service.store.remember(command_id, "spirit_memory_input", request, {"accepted": True})
        return self.get(job_id)

    def retry(self, job_id, *, command_id):
        from aros_research.database import migrate
        from aros_research.long_memory.agent import successor
        service = self.service
        if not isinstance(command_id, str) or not command_id.strip():
            raise ValueError("Memory repair requires command_id")
        migrate(service.db, "research_0018")
        row = service.store.require("research_spirit_memory_jobs", job_id)
        request = {"job_id": job_id}
        saved = service.store.replay(command_id, "spirit_memory_retry", request)
        if saved:
            return self.get(job_id)
        if row["state"] == "running":
            from .memory_tool_errors import SpiritToolFailures
            session = service.store.require("research_sessions", row["session_id"])
            if session["paused"] or session["cancelled"]:
                raise NotReady("Resume the Session before continuing its Memory task")
            failures = SpiritToolFailures(service.db.target, row["run_id"], job_id, row["session_id"])
            state = service.gateway.state(row["run_id"])
            if not failures.blockers(state, service.gateway.pending_tools(row["run_id"])):
                raise NotReady("The original Memory Run has no held tool call to continue")
            with service.store.transaction(row["session_id"], command_id=command_id):
                if not service.store.replay(command_id, "spirit_memory_retry", request):
                    session = service.store.require("research_sessions", row["session_id"])
                    if session["paused"] or session["cancelled"]:
                        raise NotReady("Resume the Session before continuing its Memory task")
                    failures.capture_resume(service.db, command_id)
                    service.store.enqueue(row["session_id"], row["run_id"], "control", {"operation": "resume"}, command_id)
                    service.store.remember(command_id, "spirit_memory_retry", request, {"run_id": row["run_id"]})
                    service.store.event(row["session_id"], "spirit_memory_resume_requested",
                        {"job_id": job_id, "run_id": row["run_id"], "command_id": command_id})
            return self.get(job_id)
        if row["state"] not in {"needs_attention", "cancelled"}:
            raise NotReady("Repair needs a settled failed memory task")
        snapshot = service.gateway.get(row["run_id"])
        if snapshot["status"] not in {"completed", "failed", "cancelled"}:
            raise NotReady("Recover the original Run before preparing its repair")
        children = self._child_state(row, snapshot)
        if children["pending"]:
            raise NotReady("The original Memory task still owns unfinished child work")
        usage = (service.gateway.usage(row["run_id"])
                 if snapshot["spec"].get("budget", {}).get("max_total_tokens") is not None else None)
        spec = successor(snapshot, identity("memory-repair"), self.get(job_id)["error"] or "Complete the interrupted memory task", usage=usage)
        from aros_research.long_memory.children import append_messages
        append_messages(spec, children["messages"])
        with service.store.transaction(row["session_id"], command_id=command_id):
            if service.store.replay(command_id, "spirit_memory_retry", request):
                return self.get(job_id)
            current = service.store.require("research_spirit_memory_jobs", job_id)
            if current["run_id"] != row["run_id"] or current["state"] != row["state"]:
                raise Conflict("Memory repair changed concurrently")
            self._append_task_inputs(job_id, spec)
            register_related_run(service, spec, actor=ACTOR)
            payload = ({"spec": spec, "initial_job_deliveries": children["initial_job_deliveries"]}
                       if children.get("initial_job_deliveries") else spec)
            service.store.enqueue(row["session_id"], spec["run_id"], "create", payload, "create:" + spec["run_id"])
            service.db.execute("UPDATE research_spirit_memory_jobs SET run_id=:run,state='running',error=NULL WHERE id=:id",
                               {"run": spec["run_id"], "id": job_id})
            service.store.copy_run_context(spec["run_id"], row["run_id"])
            service.store.event(row["session_id"], "spirit_memory_repaired", {"job_id": job_id,
                "previous_run_id": row["run_id"], "run_id": spec["run_id"]})
            service.store.remember(command_id, "spirit_memory_retry", request, {"run_id": spec["run_id"]})
        return self.get(job_id)

    def advance(self, job_id, *, on_run_observed=None):
        service = self.service
        row = decoded(service.store.require("research_spirit_memory_jobs", job_id), "request")
        if row["state"] != "running":
            if row["state"] == "published" and self.app:
                from .memory_access import sync_files
                sync_files(self.app, service, row["session_id"])
            return self.get(job_id)
        run = self._run_control(row["run_id"])
        creating = run["status"] == "pending_create"
        if creating:
            ensure = getattr(service.gateway, "ensure_directory", None)
            if ensure:
                ensure(run["control_data"]["spec"]["working_directory"])
            if not allowance.sync(service, row["session_id"]):
                return self.get(job_id)
            dispatch(service, row["session_id"])
            if self._run_control(row["run_id"])["status"] == "pending_create":
                return self.get(job_id)
        run = self._run_control(row["run_id"])
        if run["status"] == "cancelled" and not run["observed"]:
            with service.store.transaction(row["session_id"]):
                service.db.execute("""UPDATE research_spirit_memory_jobs SET state='cancelled',
                    error='Session cancelled before native Run creation' WHERE id=:id AND state='running'""",
                    {"id": job_id})
            return self.get(job_id)
        snapshot = service.gateway.get(row["run_id"])
        service.observe_related_run(snapshot, actor=run["actor"])
        if on_run_observed is not None:
            on_run_observed(snapshot)
        if snapshot["status"] not in {"completed", "failed", "cancelled"}:
            self._child_state(row, snapshot)
            if not creating:
                dispatch(service, row["session_id"])
            if self.app and snapshot.get("waiting_reason") in {"context_limit", "context_refresh"}:
                from aros_research.context_recovery import ContextRecovery
                ContextRecovery(self.app, service).automatic(row["session_id"])
            return self.get(job_id)
        with self.publication_guard(row["session_id"]) as check:
            children = self._accept_terminal(row, snapshot, check=check)
        if children is not None:
            if children["pending"]:
                view = self.get(job_id)
                return {**view, "waiting_reason": "child_work", "child_work": children}
            self._continue_children(row, snapshot, children["messages"], children.get("initial_job_deliveries", ()))
            return self.get(job_id)
        if self.app and self.get(job_id)["status"] == "published":
            from .memory_access import sync_files
            sync_files(self.app, service, row["session_id"])
        return self.get(job_id)

    def _accept_terminal(self, row, snapshot, *, check=None):
        service, job_id = self.service, row["id"]
        current = service.store.require("research_spirit_memory_jobs", job_id)
        if current["state"] != "running" or current["run_id"] != row["run_id"]:
            return None
        children = self._child_state(row, snapshot)
        if snapshot["status"] == "completed":
            if children["pending"] or children["messages"] or children.get("initial_job_deliveries"):
                return children
        # Receiving a terminal result does not need unrelated Session commands
        # to succeed, and does not resume a human pause or admit model work.
        pending_inputs = []
        with service.store.transaction(row["session_id"]):
            if check is not None:
                check()
            current = service.store.require("research_spirit_memory_jobs", job_id)
            if current["state"] != "running" or current["run_id"] != row["run_id"]:
                return None
            from aros_research.long_memory.agent import completed_text
            from aros_research.long_memory.children import unread_inputs
            text = completed_text(snapshot).strip()
            prior = latest(service, row["session_id"])
            if snapshot["status"] != "completed" or not text:
                from .memory_tool_errors import terminal_error
                service.db.execute("UPDATE research_spirit_memory_jobs SET state=:state,error=:error WHERE id=:id",
                    {"state": "cancelled" if snapshot["status"] == "cancelled" else "needs_attention",
                     "error": terminal_error(current["error"], row["run_id"], "Memory Run did not return a complete narrative"),
                     "id": job_id})
            elif (prior or {}).get("revision", 0) != row["base_revision"]:
                service.db.execute("UPDATE research_spirit_memory_jobs SET state='conflict',error=:error WHERE id=:id",
                                   {"error": "Published memory changed; the frozen candidate remains readable", "id": job_id})
            elif unread_inputs(snapshot, self._task_inputs(job_id)):
                pending_inputs = self._task_inputs(job_id)
            else:
                revision = row["base_revision"] + 1
                cut = row["request"]["source_cut"]
                service.db.execute("""INSERT INTO research_spirit_memory
                    (session_id,revision,run_id,content,artifacts,created_at,through_event,source_cut,job_id)
                    VALUES(:session,:revision,:run,:content,:artifacts,:created,:through,:cut,:job)""",
                    {"session": row["session_id"], "revision": revision, "run": row["run_id"],
                     "content": encode({"memory": text}), "artifacts": encode((snapshot.get("result") or {}).get("assets", [])),
                     "created": now(), "through": row["through_event"], "cut": encode(cut), "job": job_id})
                service.db.execute("UPDATE research_spirit_memory_jobs SET state='published',published_revision=:revision WHERE id=:id",
                                   {"revision": revision, "id": job_id})
                service.store.event(row["session_id"], "spirit_memory_published", {"revision": revision,
                    "through_event": row["through_event"], "run_id": row["run_id"], "job_id": job_id})
                from .memory_feedback import publish
                publish(service, row["session_id"], job_id, revision, row["through_event"])
        if pending_inputs:
            return {"pending": [], "messages": []}

    def read(self, ref, *, offset=0, limit=65536):
        if ref.get("kind") != SOURCE_KIND or type(offset) is not int or offset < 0 or type(limit) is not int or not 1 <= limit <= 1048576:
            raise ValueError("Select a Spirit memory source and a bounded character page")
        if ref.get("view") in {"memory", "changes"}:
            if type(ref.get("revision")) is not int or ref["revision"] < 1:
                raise ValueError("Select a fixed published Spirit memory revision")
            saved = self.service.store.one("""SELECT content,source_cut FROM research_spirit_memory
                WHERE session_id=:session AND job_id=:job AND revision=:revision""",
                {"session": ref.get("session_id"), "job": ref.get("job_id"), "revision": ref["revision"]})
            if saved is None:
                raise KeyError(ref.get("job_id"))
            text = json.loads(saved["content"])["memory"]
            if ref["view"] == "changes":
                from difflib import unified_diff
                previous_revision = (json.loads(saved["source_cut"] or "{}") or {}).get("previous_revision")
                previous = self.service.store.one("SELECT content FROM research_spirit_memory WHERE session_id=:session AND revision=:revision",
                                                  {"session": ref["session_id"], "revision": previous_revision})
                before = json.loads(previous["content"]).get("memory", "") if previous else ""
                text = "".join(unified_diff([line + "\n" for line in before.splitlines()],
                                           [line + "\n" for line in text.splitlines()],
                                           fromfile=f"revision-{previous_revision or 0}", tofile=f"revision-{ref['revision']}"))
            end = min(len(text), offset + limit)
            return {"ref": deepcopy(ref), "text": text[offset:end], "offset": offset,
                    "next_offset": end if end < len(text) else None, "total_characters": len(text)}
        row = decoded(self.service.store.require("research_spirit_memory_jobs", ref["job_id"]), "request")
        if row["session_id"] != ref.get("session_id"):
            raise KeyError(ref["job_id"])
        view = ref.get("view", "sources")
        if view == "sources":
            value = row["request"]
        elif view == "record":
            event_seq = ref.get("event_seq")
            if type(event_seq) is not int:
                raise ValueError("Select an event_seq from the frozen Spirit memory source")
            value = next((record for record in row["request"]["records"] if record["seq"] == event_seq), None)
            if value is None:
                raise KeyError(event_seq)
            if "message_index" in ref:
                index = ref["message_index"]
                messages = value.get("record", {}).get("new_native_messages", [])
                if type(index) is not int or not 1 <= index <= len(messages):
                    raise KeyError(index)
                message = messages[index - 1]
                source = value["record"]["native_source"]
                saved = self.service.store.require("research_native_snapshots", source["snapshot_id"])
                snapshot = json.loads(saved["snapshot"])
                value = next(item for item in snapshot["messages"] if item["message_id"] == message["message_id"])
        elif view == "native":
            sources = [record.get("record", {}).get("native_source") for record in row["request"]["records"]]
            sources.append((row["request"].get("previous_memory") or {}).get("native_source"))
            if not any(source and source.get("snapshot_id") == ref.get("snapshot_id") for source in sources):
                raise KeyError(ref.get("snapshot_id"))
            value = json.loads(self.service.store.require("research_native_snapshots", ref["snapshot_id"])["snapshot"])
        else:
            raise ValueError("Spirit memory source view must be memory, sources, record or native")
        text = encode(value)
        end = min(len(text), offset + limit)
        return {"ref": deepcopy(ref), "text": text[offset:end], "offset": offset,
                "next_offset": end if end < len(text) else None, "total_characters": len(text)}
