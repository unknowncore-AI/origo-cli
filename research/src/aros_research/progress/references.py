"""Request-local citations over unchanged canonical research sources."""
from copy import deepcopy
import json

from aros_research.context.native_source import reference
from aros_research.loop_compat import EVENTS, metadata
from . import document, memory
from .sources import spirit_text


def source_refs(request):
    refs = []
    for item in request["fresh"]:
        source = item.get("ref", {})
        ref = {"id": item["id"], "event_seq": item["event_seq"], **source}
        public = {key: value for key, value in ref.items()
                  if key in {"id", "event_seq", *document.SOURCE_LOCATIONS} and value is not None}
        if source.get("kind") == "native_observation":
            public["native_source"] = reference(source)
        if source.get("explanation_source"):
            public["explanation_source"] = deepcopy(source["explanation_source"])
        refs.append(public)
    return refs


def model_view(request):
    """Use one citation vocabulary for previous and newly selected evidence."""
    index = document.source_index(source_refs(request), request["previous"])
    table = {f"r{position}": source for position, source in enumerate(index.values(), 1)}
    names = {source["id"]: short for short, source in table.items()}
    step_ordinals = {names[ident]: target["ordinal"] for target in request.get("step_explanations", [])
                     for ident in target.get("source_ids", [target["source_id"]])}
    previous = deepcopy(request["previous"])
    stored_memory = previous.pop("memory", None) if previous else None
    if previous:
        previous.pop("display_revision", None)
    if previous:
        for phase in previous["phases"]:
            for item in phase["items"]:
                item["source_ids"] = [names[ident] for ident in item["source_ids"]]
        previous.pop("sources", None)
    fresh = [{**{key: value for key, value in item.items() if key not in {"ref", "queue_source_id"}}, "id": names[item["id"]]}
             for item in request["fresh"]]
    authored = {}
    for item in fresh:
        if item["kind"] == "spirit_record":
            item["text"] = spirit_text(item["text"])
            run_id = table[item["id"]].get("run_id")
            try:
                record = json.loads(item["text"])
            except ValueError:
                continue
            if run_id and isinstance(record, dict) and record.get("Method") == "Spirit-Response":
                authored[run_id] = item["id"], record
    for item in fresh:
        if item["id"] in step_ordinals:
            item["step_ordinal"] = step_ordinals[item["id"]]
        item["kind"] = EVENTS.get(item["kind"], item["kind"])
        if item["kind"] in {"loop_started", "spirit_completion_reviewed"}:
            try:
                record = metadata(json.loads(item["text"]))
                original = authored.get(table[item["id"]].get("run_id"))
                if item["kind"] == "spirit_completion_reviewed" and original and isinstance(record, dict):
                    source_id, content = original
                    handoff = content.get("handoff")
                    shared = {"completion_reason": content.get("understanding"),
                              "task": handoff.get("task") if isinstance(handoff, dict) else None}
                    for field, value in shared.items():
                        if isinstance(value, str) and value and record.get(field) == value:
                            del record[field]
                            record["authored_source_id"] = source_id
                item["text"] = json.dumps(record, ensure_ascii=False)
            except (TypeError, ValueError):
                pass  # An excerpt still points to its unchanged complete record.
    remembered = memory.rename_sources(memory.preview(stored_memory), names)
    visible_ids = {item["id"] for item in fresh}
    if previous:
        visible_ids.update(ref for phase in previous["phases"] for item in phase["items"] for ref in item["source_ids"])
    visible_ids.update(memory.source_ids(remembered))
    view = {"session_id": request["session_id"], "goal": request["goal"],
            "previous": previous,
            "sources": [{"id": short, "event_seq": source["event_seq"],
                         **({"uri": source["uri"]} if source.get("uri") else {})}
                        for short, source in table.items() if short in visible_ids]}
    if remembered:
        view["memory"] = remembered
    if request.get("name_session"):
        view["name_session"] = True
    view["overview_only"] = bool(request.get("overview_only"))
    if view["overview_only"]:
        # A requested reorganization should start from the retained research,
        # not invite one-for-one paraphrases of an unsatisfactory old checklist.
        # Keep statuses and original references; the durable publication is intact.
        for phase in previous.get("phases", []):
            phase.pop("items", None)
            phase.pop("summary", None)
    if request.get("step_explanations"):
        view["step_explanations"] = [
            {"source_id": names[item["source_id"]], "ordinal": item["ordinal"],
             "scope": ("Spirit preparation before the first Core Step." if item["ordinal"] == 0 else
                       "One Step includes Core work and its subsequent Spirit participation."),
             "source_ids": [names[ident] for ident in item.get("source_ids", [item["source_id"]])],
             "languages": list(item["languages"]),
             **({"previous_texts": [{"ordinal": item["ordinal"], "scope": "Earlier Summary of this same Step.",
                                    **{key: text[key] for key in ("language", "text")}}
                                   for text in item["previous_texts"] if text["language"] in item["languages"]]}
                if item.get("previous_texts") else {})}
            for item in request["step_explanations"]]
    view["fresh"] = fresh
    view["explanations_only"] = bool(request.get("explanations_only"))
    return view, table


def parse(text, request):
    """Resolve only explicitly supplied IDs, preserving old frozen requests."""
    table = request.get("source_refs")
    if table is None:
        return document.parse(text, source_refs(request), request["previous"],
                              include_title=request.get("name_session", False))
    local = [{**source, "id": short} for short, source in table.items()]
    landscape = document.parse(text, local, include_title=request.get("name_session", False),
                               titles=document.phase_titles(request.get("previous")))
    if (request.get("previous") or {}).get("phases") and not landscape["phases"]:
        raise ValueError("A complete landscape replacement cannot erase all research phases")
    for phase in landscape["phases"]:
        for item in phase["items"]:
            item["source_ids"] = [table[short]["id"] for short in item["source_ids"]]
    landscape["sources"] = [deepcopy(table[source["id"]]) for source in landscape["sources"]]
    if request.get("overview_only"):
        previous = request["previous"]
        landscape["sources"] = deepcopy(previous["sources"])
        if "memory" in previous:
            landscape["memory"] = deepcopy(previous["memory"])
        return landscape
    authored_memory = document.output_object(text).get("memory")
    if authored_memory is not None:
        # Validate new references in the same vocabulary as the visible outputs.
        if not isinstance(authored_memory, dict) or not isinstance(authored_memory.get("threads", []), list):
            raise ValueError("memory needs an object with a threads array")
        for thread in authored_memory.get("threads", []):
            if not isinstance(thread, dict):
                raise ValueError("Memory threads must be objects")
            refs = thread.get("source_ids", [])
            if not isinstance(refs, list) or any(not isinstance(ref, str) or ref not in table for ref in refs):
                raise ValueError("Memory thread cites an unknown source")
            thread["source_ids"] = [table[ref]["id"] for ref in refs]
    index = document.source_index(source_refs(request), request["previous"])
    remembered = memory.update((request["previous"] or {}).get("memory"), authored_memory, index)
    if remembered is not None:
        landscape["memory"] = remembered
        cited = {source["id"] for source in landscape["sources"]} | memory.source_ids(remembered)
        landscape["sources"] = [source for ident, source in index.items() if ident in cited]
    return landscape
