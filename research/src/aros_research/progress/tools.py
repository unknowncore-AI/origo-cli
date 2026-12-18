"""Resolve this Progress request's citations through existing source owners."""
from copy import deepcopy
import json

from aros_research.context.meta_trace import result_text
from aros_research.core.store import encode
from aros_research.observers.tools import RESEARCH_READ as BASE_READ, research_read as base_read, SOURCE_PAGE, MAX_SOURCE_PAGE
from aros_research.tools import tool_result
from aros_research.loop_compat import EVENTS, metadata
from . import memory

RESEARCH_READ = deepcopy(BASE_READ)
RESEARCH_READ["description"] += " For this Progress update's sources, use action=source with source_id."
RESEARCH_READ["input_schema"]["properties"]["source_id"] = {"type": "string"}
RESEARCH_READ["input_schema"]["properties"]["action"]["enum"].append("memory")
RESEARCH_READ["input_schema"]["properties"].update(node_id={"type": "string"}, query={"type": "string"})
RESEARCH_READ["description"] += (
    " memory reads your saved research map: query searches thread titles and text; "
    "node_id reads a thread as paginated JSON text including relations and source IDs. "
    "offset/limit count threads for search, characters for node_id.")


def _event_record(service, session_id, source):
    event = service.store.one("SELECT kind,data FROM research_events WHERE session_id=:session AND seq=:seq",
                              {"session": session_id, "seq": source["event_seq"]})
    if event is None:
        raise KeyError(f"Research source event {source['event_seq']} is unavailable")
    data, kind = metadata(json.loads(event["data"])), EVENTS.get(event["kind"], event["kind"])
    values = {"session": session_id}

    def required(sql, parameters):
        row = service.store.one(sql, parameters)
        if row is None:
            raise KeyError(f"The original record for source event {source['event_seq']} is unavailable")
        return row

    if kind in {"spirit_completion_reviewed", "loop_started"}:
        return data
    if kind == "message":
        row = required("SELECT content FROM research_messages WHERE session_id=:session AND id=:id",
                       {**values, "id": data["message_id"]})
        return json.loads(row["content"])
    if kind == "goal_revised":
        return required("SELECT goal,reason FROM research_goals WHERE session_id=:session AND revision=:revision",
                        {**values, "revision": data["revision"]})
    if kind == "step_committed":
        row = required("SELECT meta_trace FROM research_steps WHERE session_id=:session AND id=:id",
                       {**values, "id": data["step_id"]})
        return json.loads(row["meta_trace"])
    if kind == "support_result_available":
        from .sources import _result_content
        row = required("""SELECT r.result FROM research_support_results r
            JOIN research_support_work w ON w.id=r.work_id WHERE w.session_id=:session AND r.id=:id""",
            {**values, "id": data["id"]})
        return _result_content(json.loads(row["result"]))
    if kind == "run_consumed":
        row = required("SELECT snapshot FROM research_runs WHERE session_id=:session AND id=:id AND status='completed'",
                       {**values, "id": data["run_id"]})
        return result_text(json.loads(row["snapshot"]))
    raise ValueError("This source has no retained exact research record")


def research_read(service, job_id):
    original = base_read(service)

    def handle(run, call):
        arguments = call["arguments"]
        if arguments.get("action") == "memory":
            job = service.store.require("research_progress_jobs", job_id)
            request = json.loads(job["request"])
            remembered = (request["previous"] or {}).get("memory")
            names = {source["id"]: short for short, source in request.get("source_refs", {}).items()}
            value = memory.rename_sources(remembered, names)
            node = arguments.get("node_id")
            offset = arguments.get("offset", 0)
            limit = arguments.get("limit", 6000 if node else 20)
            if type(offset) is not int or offset < 0 or type(limit) is not int or limit < 1:
                raise ValueError("Use a nonnegative memory offset and positive limit")
            result = memory.read(value, node_id=node, query=arguments.get("query", ""),
                                 offset=offset, limit=min(limit, 24000 if node else 100))
            return tool_result(call, result)
        if arguments.get("action") != "source" or "source_id" not in arguments:
            return original(run, call)
        job = service.store.require("research_progress_jobs", job_id)
        request = json.loads(job["request"])
        short = arguments["source_id"]
        source = request.get("source_refs", {}).get(short)
        if source is None:
            raise ValueError(f"Unknown Progress source ID: {short}")
        if source.get("native_source"):
            return original(run, {**call, "arguments": {
                key: value for key, value in {**arguments, "ref": source["native_source"]}.items()
                if key != "source_id"}})
        offset, limit = arguments.get("offset", 0), arguments.get("limit", SOURCE_PAGE)
        if type(offset) is not int or offset < 0 or type(limit) is not int or limit < 1:
            raise ValueError("Use a nonnegative character offset and positive read size")
        limit = min(limit, MAX_SOURCE_PAGE)
        if source.get("explanation_source"):
            from aros_research import step_explanations
            ref = source["explanation_source"]
            payload = step_explanations.read_source(service, job["session_id"], ref["step_id"] or "initial",
                                                    ref["source_version"])
            content = {"source": payload, "native_records": list(step_explanations.native_evidence(service, payload))}
        else:
            content = _event_record(service, job["session_id"], source)
        text = content if isinstance(content, str) else encode(content)
        end = min(len(text), offset + limit)
        return tool_result(call, {"source_id": short, "text": text[offset:end], "offset": offset,
                                  "next_offset": end if end < len(text) else None,
                                  "total_characters": len(text)})

    return handle
