"""Structured inquiry admission over the existing Knowledge task owner."""
from copy import deepcopy

from .delegation import inquiry
from .organization_selection import request as selection
from .overview_access import PROPERTIES as SOURCE_PROPERTIES
from .session_sources import read_source
from .synthesis_sources import validate_source


MATERIALS = {"type": "array", "minItems": 1, "items": {
    "type": "object", "properties": {
        "material_ref": SOURCE_PROPERTIES["material_ref"],
        "representation_ref": SOURCE_PROPERTIES["representation_ref"],
        "overview_ref": SOURCE_PROPERTIES["material_ref"]},
    "required": ["material_ref", "representation_ref"], "additionalProperties": False},
    "description": "For investigate or synthesize: exact retained source versions. investigate also accepts representation_ref=null for an original without parsed text. The reader can expand these references without downloading them again."}
PROPERTIES = {
    "materials": MATERIALS,
    "inquiries": {"type": "array", "minItems": 1, "items": {
        "type": "object", "properties": {
            "question": {"type": "string", "minLength": 1},
            "sources": {"type": "array", "items": {"oneOf": [{"type": "string"}, {"type": "object"}]}},
            "materials": MATERIALS,
            "context": {"type": "array", "items": {"type": "object"}}},
        "required": ["question"], "additionalProperties": False},
        "description": "For investigate: distinct questions and their selected inputs, admitted together as background tasks under this Session's Knowledge model and allowance. Each can search, acquire, compare and save organized knowledge. Omit outer question/sources/materials/context and follow each task_id; there is no implicit whole-library reading or final synthesis."},
}


def selected_materials(knowledge, research, spec, materials):
    """Bind exact readable versions, without loading their bodies or starting readers."""
    selected = selection({"materials": materials})["materials"]
    records = {}

    def read(ref):
        key = tuple(ref[name] for name in ("origin", "object_id", "version_id"))
        if key not in records:
            records[key] = read_source(knowledge, research, ref, scope=spec["scope"],
                session_id=spec["domain"].get("session_id"), limit=1)["object"]
        return records[key]

    for item in selected:
        raw = read(item["material_ref"])
        if item.get("representation_ref"):
            validate_source(raw, read(item["representation_ref"]))
        if item.get("overview_ref"):
            overview = read(item["overview_ref"])
            sources = [source.get("ref") for source in overview.get("sources", [])]
            if not any(ref in sources for ref in (item["material_ref"], item["representation_ref"]) if ref):
                raise ValueError("Selected overview does not cite the selected material or representation")
    return selected


def prepare(knowledge, research, parent, arguments, key, native, model_for):
    """Persist every inquiry before discovery can dispatch any of this call's work."""
    entries = arguments["inquiries"]
    if not isinstance(entries, list) or not entries:
        raise ValueError("inquiries must contain at least one distinct research question")
    if arguments.get("background") is False:
        raise ValueError("Batch inquiries run in the background; use each returned task_id to wait or read results")
    if {"question", "sources", "materials", "context", "requirements"} & arguments.keys():
        raise ValueError("Put each question and its inputs inside inquiries, or submit a single question")
    requests = []
    for entry in entries:
        if not isinstance(entry, dict) or set(entry) - {"question", "sources", "materials", "context"}:
            raise ValueError("Each inquiry contains question and optional sources, materials or context")
        if not isinstance(entry.get("question"), str) or not entry["question"].strip():
            raise ValueError("Each inquiry requires a nonempty question")
        requests.append({**deepcopy(entry), "action": "investigate"})

    prepared = []
    for ordinal, request in enumerate(requests, 1):
        task_id = f"{key}:inquiry:{ordinal}"
        try:
            task = knowledge.get_task(task_id)
        except KeyError:
            if "materials" in request:
                request["materials"] = selected_materials(knowledge, research, parent, request["materials"])
            actor, spec = inquiry(research, parent, request, task_id, native, model_for)
        else:
            actor, spec = task["actor"], task["spec"]
        prepared.append((task_id, actor, spec))

    owners = [owner for task_id, _, spec in prepared for owner in (
        ("knowledge-task", task_id), ("knowledge-run", spec["run_id"]), ("knowledge-command", task_id))]
    with knowledge.db.transaction(write=True, owners=owners):
        for task_id, actor, spec in prepared:
            knowledge.tasks().prepare(task_id, spec, operation_id=task_id, actor=actor)
    return [task_id for task_id, _, _ in prepared]


def directory(tasks, task_ids, owner):
    """Each existing task reports its own state and expandable result."""
    items = []
    for task_id in task_ids:
        task = tasks.get(task_id, catalog_limit=20, **owner)
        items.append({name: task[name] for name in (
            "task_id", "run_id", "title", "status", "waiting_reason", "result_ref", "error") if name in task})
    return {"inquiries": items}
