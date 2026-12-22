"""Bounded, read-only inputs for Memory Progress, not an execution history.

Persist ``native_cursor`` with ``through_event`` to select only new native
messages from growing Runs. It is a source-reading cursor, never a Run cursor
or permission to refresh Harness state. Current Session goals are supplied by
the caller separately. Excerpts retain the original record/message identities.
"""
from copy import deepcopy
import json
from urllib.parse import quote

from aros_research.context.meta_trace import is_meta_trace, output_object, result_source, result_text
from aros_research.context.native_source import _continuation_snapshots, reference
from aros_research.human_identity import message_author
from aros_research.outputs import authored
from aros_research.spirit.observations import project
from aros_research.storage.sql import json_text
from aros_research.loop_compat import EVENTS, metadata


TEXT_LIMIT = 3200
STEP_RECORDS = frozenset({"meta_trace", "spirit_record"})
EVENT_LIMIT = 256
NATIVE_LIMIT = 6
MAIN_KINDS = frozenset({"core", "spirit", "dialogue"})
WRITES = frozenset({"write", "write_file", "edit", "edit_file"})
RESEARCH_CONTROLS = frozenset({"start_loop", "continue_research", "revise_goal", "revise_mode"})
EXCERPT = "\n[Excerpt; expand the original source reference for full text.]"


def _render(value):
    return value if isinstance(value, str) else json.dumps(value, ensure_ascii=False, separators=(",", ":"))


def spirit_content(value):
    """Leave execution bookkeeping in the original, not the research overview."""
    if isinstance(value, dict):
        return {key: spirit_content(item) for key, item in value.items() if key != "operational_status"}
    if isinstance(value, list):
        return [spirit_content(item) for item in value]
    return value


def _spirit_record(text, *, unwrap=False):
    try:
        record = output_object(text)
        if unwrap and isinstance(record.get("content"), list):
            record = output_object(result_text({"result": record}))
    except ValueError:
        return None
    if record.get("Method") == "Spirit-Response":
        return _render(spirit_content(record))


def spirit_text(text):
    return _spirit_record(text, unwrap=True) or text


def _clip(value, limit=TEXT_LIMIT, *, marker=EXCERPT):
    text = _render(value)
    if len(text) <= limit:
        return text
    # Conclusions and qualifications often follow long working notes. Keep
    # both ends, and retain the exact source for a complete read.
    room = max(0, limit - len(marker))
    head = (room + 1) // 2
    tail = room - head
    return text[:head] + marker + (text[-tail:] if tail else "")


def queue_item(item):
    if item["kind"] not in STEP_RECORDS or len(item["text"]) <= TEXT_LIMIT:
        return item
    return {**item, "text": _clip(item["text"]), "excerpt": True}


def _committed_step(service, session_id, step_id):
    native = json_text(service.db.dialect, "checkpoint", "completed_run_snapshot")
    row = service.store.one(f"""SELECT id,run_id,meta_trace,{native} AS native FROM research_steps
        WHERE session_id=:session AND id=:step AND status='committed'""",
        {"session": session_id, "step": step_id})
    if row and row["meta_trace"]:
        row["native"] = json.loads(row["native"]) if row["native"] else {}
        return row


def trace_text(service, session_id, ref, *, frozen=None):
    if ref.get("session_id") != session_id or ref.get("kind") != "research_step" or ref.get("field") != "meta_trace":
        return None
    step = frozen if frozen is not None else _committed_step(service, session_id, ref.get("step_id"))
    if (not step or not step.get("meta_trace")
            or step["id"] != ref.get("step_id") or step["run_id"] != ref.get("run_id")):
        return None
    native = step.get("native") or step.get("checkpoint", {}).get("completed_run_snapshot") or {}
    if ref.get("snapshot_id") != native.get("id") or ref.get("revision") != native.get("revision"):
        return None
    return _render(step["meta_trace"])


def record_text(service, session_id, item):
    ref = item["ref"]
    if item["kind"] == "meta_trace":
        return trace_text(service, session_id, ref)
    if item["kind"] != "spirit_record" or ref.get("kind") not in {"native_observation", "run_result"}:
        return None
    saved = {**ref, "id": item["id"], "event_seq": item["event_seq"]}
    try:
        record, = read_frozen(service, session_id, [saved])
    except KeyError:
        return None
    if record["kind"] == "spirit_record":
        return record["text"]


def _text(blocks):
    return "\n".join(block["text"] for block in blocks
                     if block.get("type") == "text" and isinstance(block.get("text"), str))


def _observer(value):
    parts = str(value or "").lower().replace("/", "_").replace("-", "_").split("_")
    return bool({"progress", "copilot", "observer"}.intersection(parts))


def _result_content(value):
    """Published task bodies, excluding runtime ledgers and provider payloads."""
    if not isinstance(value, dict):
        return {}
    body = {}
    if isinstance(value.get("content"), list):
        text = _text(value["content"])
        if text:
            body["text"] = text
    for key in ("assets", "artifacts", "materials"):
        if value.get(key):
            body[key] = [{name: item[name] for name in
                          ("asset_id", "source_id", "uri", "path", "version", "title", "description")
                          if name in item and not (name == "uri" and str(item[name]).startswith("data:"))}
                         for item in value[key] if isinstance(item, dict)]
    if value.get("error"):
        body["error"] = value["error"]
    for key in ("integration", "result"):
        nested = _result_content(value.get(key))
        if nested:
            body[key] = nested
    if value.get("branches"):
        branches = [_result_content(branch) for branch in value["branches"]]
        if any(branches):
            body["branches"] = [branch for branch in branches if branch]
    if body and value.get("partial"):
        body["partial"] = value["partial"]
    return body


def _support_preview(content, *, previews=None, ident=None):
    """A single head/tail cut can hide an entire contribution between two long ones."""
    text = _render(content)
    branches = content.get("branches", [])
    if len(branches) < 2 or (len(text) <= TEXT_LIMIT and previews is None):
        return text

    parts = [branch["text"] if branch.keys() == {"text"} else _render(branch) for branch in branches]
    other = {key: value for key, value in content.items() if key != "branches"}
    shared = _render(other) if other else ""
    if len(text) > TEXT_LIMIT:
        limited = _support_parts(parts, shared, TEXT_LIMIT)
        if limited is None:
            return text
        parts, shared = limited
        text = _reports(parts, shared)
    if previews is not None:
        previews[ident] = parts, shared
    return text


def _support_parts(parts, shared, limit):
    available = limit - len(EXCERPT)
    remaining = available - len(parts) + 1
    if shared:
        remaining -= min(len(shared), available // 2) + 1
    if remaining < 3 * len(parts):
        return None
    parts = parts.copy()
    for rank, index in enumerate(sorted(range(len(parts)), key=lambda i: len(parts[i]))):
        parts[index] = _clip(parts[index], remaining // (len(parts) - rank), marker="…")
        remaining -= len(parts[index])
    if shared:
        shared = _clip(shared, available - sum(map(len, parts)) - len(parts), marker="…")
    return parts, shared


def _reports(parts, shared):
    return (shared + "\n" if shared else "") + "\n".join(parts) + EXCERPT


def support_excerpt(parts, shared, limit):
    limited = _support_parts(parts, shared, limit)
    return _reports(*limited) if limited else "…"


class _Sources:
    def __init__(self, service, session_id, native_cursor, *, include_native=True):
        self.service, self.session_id = service, session_id
        self.native_cursor = deepcopy(native_cursor or {})
        self.runs = {}
        self.snapshots = {}
        self.pending = False
        self.include_native = include_native

    def one(self, sql, **values):
        return self.service.store.one(sql, {"session": self.session_id, **values})

    def run(self, run_id):
        if run_id not in self.runs:
            domain = json_text(self.service.db.dialect, "control_data", "spec", "domain", "kind")
            self.runs[run_id] = self.one(f"""SELECT id,actor,kind,parent_run_id,revision,status,{domain} AS domain_kind
                FROM research_runs WHERE id=:run AND session_id=:session""", run=run_id)
        return self.runs[run_id]

    def main(self, run):
        seen = set()
        while run:
            if (run["id"] in seen or run["kind"] not in MAIN_KINDS
                    or _observer(run["actor"]) or _observer(run["domain_kind"])):
                return False
            seen.add(run["id"])
            parent = run.get("parent_run_id")
            if not parent:
                return True
            run = self.run(parent)
        return False

    def snapshot(self, run, revision, *, job_id=None):
        if job_id is not None:
            return next(iter(_continuation_snapshots(self.service, self.session_id, run["id"],
                                                     revision=revision, job_id=job_id)), ({}, None))
        key = run["id"], revision
        if key in self.snapshots:
            return self.snapshots[key]
        saved = self.one("""SELECT id,snapshot FROM research_native_snapshots
            WHERE session_id=:session AND run_id=:run AND revision=:revision""",
            run=run["id"], revision=revision)
        if saved:
            result = {"snapshot_id": saved["id"]}, json.loads(saved["snapshot"])
        else:
            saved = self.one("""SELECT snapshot FROM research_runs
                WHERE id=:run AND session_id=:session AND revision=:revision AND snapshot IS NOT NULL""",
                run=run["id"], revision=revision) if run["revision"] == revision else None
            result = ({}, json.loads(saved["snapshot"])) if saved else next(iter(
                _continuation_snapshots(self.service, self.session_id, run["id"], revision=revision)), ({}, None))
        # Observed revisions are not all archived. Never label today's tail as
        # an older event; a later run_observed event will select that exact tail.
        self.snapshots[key] = result
        return result

    def item(self, event, kind, ident, text, ref, *, excerpt=False):
        text = _render(text)
        return {"id": ident, "event_seq": event["seq"], "kind": kind,
                "text": _clip(text), "excerpt": excerpt or len(text) > TEXT_LIMIT, "ref": ref}

    def frozen_spirit(self, event, ident, text, ref):
        if EVENTS.get(event["kind"], event["kind"]) != "run_consumed" or event["data"].get("run_id") != ref["run_id"]:
            raise KeyError(ident)
        record = _spirit_record(text, unwrap=ref["kind"] == "run_result")
        if record is None:
            return self.item(event, "spirit_message", ident, text, ref)
        return {"id": ident, "event_seq": event["seq"], "kind": "spirit_record",
                "text": record, "excerpt": False, "ref": ref}

    def select(self, event, *, previews=None):
        data, kind = metadata(event["data"]), EVENTS.get(event["kind"], event["kind"])
        if kind in {"spirit_completion_reviewed", "loop_started"}:
            # Keep the recorded outcome ahead of potentially long reasons or
            # handoffs. Never reconstruct historical state from today's Loop.
            body = {key: data[key] for key in
                    ("loop_id", "status", "stage", "next_loop_id", "step_id", "run_id") if key in data}
            body.update(data)
            return self.item(event, kind, f"e{event['seq']}", body,
                {"kind": "research_event", "session_id": self.session_id, "event_seq": event["seq"],
                 **{key: data[key] for key in ("step_id", "run_id") if key in data}})
        if kind == "message":
            row = self.one("SELECT * FROM research_messages WHERE id=:id AND session_id=:session",
                           id=data.get("message_id"))
            if not row or message_author(row) != "human" or _observer(row.get("recipient")) or _observer(row["kind"]):
                return None
            if row.get("source_run_id") and not self.main(self.run(row["source_run_id"])):
                return None
            content = json.loads(row["content"])
            text = _text(content)
            sources = json.loads(row["sources"]) if row.get("sources") else []
            if not text and not sources and not content:
                return None
            return self.item(event, "human_message", f"e{event['seq']}",
                text or {"content_types": [block.get("type") for block in content], "sources": sources},
                {"kind": "research_message", "session_id": self.session_id, "message_id": row["id"]})
        if kind == "goal_revised":
            row = self.one("SELECT * FROM research_goals WHERE session_id=:session AND revision=:revision",
                           revision=data.get("revision"))
            if row:
                return self.item(event, "goal_revision", f"e{event['seq']}",
                    {key: row[key] for key in ("goal", "reason")},
                    {"kind": "goal_revision", "session_id": self.session_id, "revision": row["revision"],
                     "message_id": row["source_message_id"]})
        if kind == "step_committed":
            row = _committed_step(self.service, self.session_id, data.get("step_id"))
            if not row:
                return None
            run = self.run(row["run_id"])
            if not self.main(run):
                return None
            native = row["native"]
            ref = {"kind": "research_step", "session_id": self.session_id, "step_id": row["id"],
                   "run_id": row["run_id"], "field": "meta_trace",
                   "uri": f"/v1/research/sessions/{quote(self.session_id, safe='')}/steps/{quote(row['id'], safe='')}"}
            if native:
                ref.update(snapshot_id=native["id"], revision=native["revision"])
            return self.item(event, "meta_trace", f"e{event['seq']}", json.loads(row["meta_trace"]), ref)
        if kind in {"run_observed", "run_consumed"}:
            run = self.run(data.get("run_id"))
            if not self.main(run):
                return None
            if kind == "run_observed":
                return self.native(event, run) if self.include_native else None
            self.native_cursor.pop(run["id"], None)
            if run["kind"] != "spirit" or run["status"] != "completed":
                return None
            origin, snapshot = self.snapshot(run, run["revision"])
            if snapshot is None:
                return None
            text = result_text(snapshot)
            try:
                record = output_object(text)
            except ValueError:
                record = {}
            formal = record.get("Method") == "Spirit-Response"
            if not text.strip() or (formal and not any(
                    value not in (None, "", [], {}) for key, value in record.items()
                    if key not in {"Method", "published_message_id"})):
                return None
            source = result_source(run["id"], snapshot)
            ref = {"kind": "run_result", "run_id": run["id"], "revision": snapshot["revision"], **origin}
            if source["source_message_id"]:
                ref = reference({**ref, "message_id": source["source_message_id"]})
            return self.item(event, "spirit_record" if formal else "spirit_message", f"e{event['seq']}",
                             spirit_content(record) if formal else text, ref)
        if kind == "support_result_available":
            row = self.one("""SELECT r.*,w.origin_run_id,w.kind,w.task_id FROM research_support_results r
                JOIN research_support_work w ON w.id=r.work_id
                WHERE r.id=:id AND w.session_id=:session""", id=data.get("id"))
            if not row or row["kind"] not in {"ttcs", "knowledge"} or not self.main(self.run(row["origin_run_id"])):
                return None
            result = json.loads(row["result"])
            content = _result_content(result)
            if not content:
                return None
            ident = f"e{event['seq']}"
            preview = _support_preview(content, previews=previews, ident=ident)
            return self.item(event, "support_result", ident, preview,
                {"kind": "support_result", "session_id": self.session_id, "result_id": row["id"],
                 "work_id": row["work_id"], "task_id": row["task_id"], "source_version": row["source_version"],
                 "run_id": row["origin_run_id"]}, excerpt=True)
        return None

    def native(self, event, run):
        revision = event["data"]["revision"]
        cursor = self.native_cursor.get(run["id"], {})
        if cursor.get("revision", -1) > revision or (cursor.get("revision") == revision and cursor.get("complete", True)):
            return None
        origin, snapshot = self.snapshot(run, revision)
        if snapshot is None:
            return None
        messages = snapshot.get("messages", [])
        prefix = snapshot.get("spec", {}).get("messages", [])
        last_id = cursor.get("last_message_id") or (prefix[-1]["message_id"] if prefix else None)
        start = cursor.get("message_count", len(prefix))
        if not (0 < start <= len(messages) and messages[start - 1]["message_id"] == last_id):
            start = next((i + 1 for i in range(len(messages) - 1, -1, -1)
                          if messages[i]["message_id"] == last_id), 0)

        def ref(message):
            return reference({"run_id": run["id"], "revision": revision,
                              "message_id": message["message_id"], **origin})

        final_id = None
        if snapshot.get("status") == "completed":
            try:
                record = output_object(result_text(snapshot))
                if is_meta_trace(record) or record.get("Method") == "Spirit-Response":
                    final_id = result_source(run["id"], snapshot)["source_message_id"]
            except ValueError:
                pass
        calls, previous_loaded = {}, False
        selected, through = [], start
        for index in range(start, len(messages)):
            message = messages[index]
            values = []
            through = index + 1
            if message["role"] == "assistant":
                intents = []
                for call in message.get("tool_calls", []):
                    args = call.get("arguments", {})
                    calls[call["tool_call_id"]] = message, call
                    if call["name"] == "ttcs" and args.get("action") in {"submit", "continue", "input"}:
                        intent = {key: args[key] for key in ("action", "goal", "text", "feedback", "branches", "task_id")
                                  if key in args}
                        intents.append({"tool_call_id": call["tool_call_id"], **intent})
                visible = project({"run_id": run["id"], "revision": revision, "messages": [message]})["messages"][0]
                text = _text(visible.get("content", [])) if message["message_id"] != final_id else ""
                if text or intents:
                    body = {"text": text, "delegation_intent": intents} if intents else text
                    values.append({"kind": "delegation_intent" if intents else "authored_text",
                                   "text": _clip(body, 440), "ref": ref(message)})
            if message["role"] == "tool":
                call_id = message.get("tool_call_id")
                if call_id not in calls and not previous_loaded:
                    # Only resolve a preceding request when a newly observed
                    # reply needs it; ordinary polls never walk the old prefix.
                    for previous_index in range(start - 1, -1, -1):
                        previous = messages[previous_index]
                        if previous.get("tool_calls"):
                            calls.update({call["tool_call_id"]: (previous, call) for call in previous["tool_calls"]})
                            break
                    previous_loaded = True
                request = calls.pop(call_id, None)
                if (request and request[1]["name"] == "session"
                        and request[1].get("arguments", {}).get("action") in RESEARCH_CONTROLS):
                    visible = project({"run_id": run["id"], "revision": revision,
                                       "messages": [message]})["messages"][0]
                    values.append({"kind": "research_control", "ref": ref(message),
                                   "text": _clip({"action": request[1]["arguments"]["action"],
                                                  "result": _text(visible.get("content", []))}, 1000)})
                elif (request and request[1]["name"] in WRITES and not (message.get("is_error")
                        or message.get("provider_extensions", {}).get("is_error"))):
                    previous, call = request
                    args = call.get("arguments", {})
                    body = {key: args[key] for key in ("path", "new", "content", "old") if key in args}
                    values.append({"kind": "file_write", "tool_call_id": call_id,
                                   "text": _clip(body, 440), "ref": ref(message), "request_ref": ref(previous)})
                    artifact = {"path": args.get("path")}
                    # The original tool path is relative to this Run, or an
                    # explicit workspace URI. A displayed receipt also uses
                    # Run-relative paths; it is not a user-root file binding.
                    output = authored({**run, "snapshot": snapshot}, {"artifacts": [artifact]})
                    if output["files"]:
                        values[-1]["uri"] = "workspace:///" + quote(output["files"][0]["path"], safe="/")
            # Absolute position within this event's frozen snapshot, not the
            # selected-part index: one event can span several source batches.
            selected.extend({"id": f"e{event['seq']}:m{index}", **value} for value in values)
            if len(selected) >= NATIVE_LIMIT:
                break
        self.pending = through < len(messages)
        self.native_cursor[run["id"]] = {"revision": revision, "message_count": through,
                                        "last_message_id": messages[through - 1]["message_id"] if through else None,
                                        "complete": not self.pending}
        if not selected:
            return None
        # Coalesce native activity, keeping bounded original-message references.
        ref = {"kind": "native_changes", "run_id": run["id"], "revision": revision, **origin,
               "after_message_id": last_id, "through_message_id": self.native_cursor[run["id"]]["last_message_id"],
               "sources": [{key: value for key, value in item.items() if key != "text"} for item in selected],
               "selected_count": len(selected), "omitted_count": 0, "pending_message_count": len(messages) - through,
               "message_id": selected[-1]["ref"]["message_id"]}
        uri = next((item["uri"] for item in reversed(selected) if "uri" in item), None)
        if uri:
            ref["uri"] = uri
        ident = f"{selected[0]['id']}..{selected[-1]['id']}"
        return {**self.item(event, "authored_changes", ident,
                           [{"kind": item["kind"], "text": item["text"]} for item in selected], ref, excerpt=True),
                "parts": selected}


def read_frozen(service, session_id, refs, *, step=None, previews=None):
    from aros_research.context.native_source import read_source

    reader = _Sources(service, session_id, {})
    caller = {"scope": json.loads(service.store.require("research_sessions", session_id)["scope"]),
              "domain": {"session_id": session_id}}
    items = []
    for saved in refs:
        ref = {key: value for key, value in saved.items() if key not in {"id", "event_seq"}}
        if ref.get("kind") == "research_step" and step is not None:
            text = trace_text(service, session_id, ref, frozen=step)
            if text is None:
                raise KeyError(saved["id"])
            items.append({"id": saved["id"], "queue_source_id": saved["id"], "event_seq": saved["event_seq"],
                          "kind": "meta_trace", "text": text, "excerpt": False, "ref": ref})
            continue
        event = reader.one("SELECT seq,kind,data FROM research_events WHERE session_id=:session AND seq=:seq",
                           seq=saved["event_seq"])
        if event is None:
            raise KeyError(saved["id"])
        event["data"] = json.loads(event["data"])
        if ref.get("kind") == "research_event":
            ref["event_seq"] = saved["event_seq"]
        if ref.get("kind") == "native_observation":
            pages, offset = [], 0
            while offset is not None:
                page = read_source(service, reference(ref), caller=caller, offset=offset, limit=1_048_576,
                                   include_runtime=False)
                pages.append(page["text"])
                offset = page["next_offset"]
            message = json.loads("".join(pages))
            if EVENTS.get(event["kind"], event["kind"]) == "run_consumed":
                item = reader.frozen_spirit(event, saved["id"], result_text({"result": message}), ref)
            else:
                text = _text(message.get("content", []))
                actions = [{"name": call["name"], "arguments": call.get("arguments", {})}
                           for call in message.get("tool_calls", [])
                           if call["name"] in WRITES or (
                               call["name"] == "ttcs" and call.get("arguments", {}).get("action") in
                               {"submit", "continue", "input"})]
                if actions:
                    text = {"text": text, "actions": actions}
                item = reader.item(event, "authored_changes", saved["id"], text, ref)
        elif ref.get("kind") == "run_result":
            run = reader.run(ref["run_id"])
            if not reader.main(run) or run["kind"] != "spirit":
                raise KeyError(saved["id"])
            origin, snapshot = reader.snapshot(run, ref["revision"], job_id=ref.get("continuation_job_id"))
            if snapshot is None or ("snapshot_id" in ref and origin.get("snapshot_id") != ref["snapshot_id"]):
                raise KeyError(saved["id"])
            item = reader.frozen_spirit(event, saved["id"], result_text(snapshot), ref)
        else:
            item = reader.select(event, previews=previews)
            if item is None or item["id"] != saved["id"]:
                raise KeyError(saved["id"])
            item["ref"] = ref
        items.append({**item, "queue_source_id": item["id"]})
    return items


def event_reference(service, session_id, ref):
    """Keep lifecycle citations at their original event location, not an owner."""
    if not ref.get("run_id") or ref.get("event_seq") is None or ref.get("native_source"):
        return ref
    row = service.store.one("SELECT kind,data FROM research_events WHERE session_id=:session AND seq=:seq",
                            {"session": session_id, "seq": ref["event_seq"]})
    if row and EVENTS.get(row["kind"], row["kind"]) == "loop_started":
        data = json.loads(row["data"])
        if "run_id" not in data and ref["run_id"] == data.get("initiator_run_id"):
            return {key: value for key, value in ref.items() if key != "run_id"}
    return ref


def initial_completion(service, session_id, through_event, *, limit=64):
    """Recover an old initial cut that never incorporated its preparation's end."""
    from aros_research.spectrum_sources import Ownership, latest
    source = latest(service, session_id, None)
    if source is None:
        return []
    boundary = service.store.one("""SELECT MIN(seq) AS seq FROM research_events
        WHERE session_id=:session AND kind IN ('loop_started','cycle_started')""", {"session": session_id})["seq"]
    if boundary is None or not source["source_event"] < boundary <= through_event:
        return []
    message = json_text(service.db.dialect, "e.data", "message_id")
    run = json_text(service.db.dialect, "e.data", "run_id")
    events = service.store.all(f"""SELECT e.* FROM research_events e
        WHERE e.session_id=:session AND e.seq>:after AND e.seq<=:boundary
        AND (e.kind IN ('loop_started','cycle_started')
            OR (e.kind='run_consumed' AND EXISTS(SELECT 1 FROM research_runs r
                WHERE r.id={run} AND r.session_id=e.session_id AND r.kind='spirit' AND r.status='completed'))
            OR (e.kind='message' AND EXISTS(SELECT 1 FROM research_messages m
                LEFT JOIN research_replies p ON p.message_id=m.id AND p.session_id=m.session_id
                WHERE m.id={message} AND m.session_id=e.session_id AND m.actor='human'
                AND (p.run_id IS NOT NULL OR m.source_run_id IS NOT NULL))))
        ORDER BY e.seq LIMIT :limit""",
        {"session": session_id, "after": source["source_event"], "boundary": boundary, "limit": limit})
    reader, ownership, items = _Sources(service, session_id, {}, include_native=False), Ownership(service, session_id), []
    for event in events:
        event["data"] = json.loads(event["data"])
        item = reader.select(event)
        if item and ownership.locate(item) == (None, 0):
            items.append(item)
    return items


def collect(service, session_id, after_event=0, limit=64, *, native_cursor=None, include_native=True):
    """Select saved substantive inputs, without models, live I/O or writes.

    ``limit`` bounds items (1..256); at most EVENT_LIMIT events are scanned.
    ``through_event`` includes filtered events, but never an unprocessed event.
    A partial native tail holds that event back while native_cursor advances;
    save that cursor even when through_event did not change.
    ``latest_at`` is the last selected event time, not a tool/status heartbeat;
    ``urgent`` means original human input or a goal revision was selected.
    Save the returned ``native_cursor`` unchanged alongside ``through_event``.
    Native changes are bounded excerpts, not a claim that the research advanced.
    """
    if type(after_event) is not int or after_event < 0 or type(limit) is not int or not 1 <= limit <= 256:
        raise ValueError("Use a nonnegative event cursor and a source limit from 1 to 256")
    reader = _Sources(service, session_id, native_cursor, include_native=include_native)
    result = {"through_event": after_event, "items": [], "urgent": False, "latest_at": None}
    for event in service.events(session_id, after=after_event, limit=EVENT_LIMIT):
        if len(result["items"]) >= limit:
            break
        item = reader.select(event)
        if item:
            result["items"].append(item)
            result["latest_at"] = event["created_at"]
            result["urgent"] |= item["kind"] in {"human_message", "goal_revision"}
        if reader.pending:
            break
        result["through_event"] = event["seq"]
    return {**result, "native_cursor": reader.native_cursor}
