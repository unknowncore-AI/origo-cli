"""Narrow model-tool hook; the caller owns authentication and task delivery."""
from copy import deepcopy
import json

from .delegation import inquiry


PROPERTIES = {
    "material_ref": {"type": "object", "properties": {
        name: {"type": "string"} for name in ("origin", "object_id", "version_id")},
        "required": ["origin", "object_id", "version_id"], "additionalProperties": False},
    "representation_ref": {"type": ["object", "null"], "properties": {
        name: {"type": "string"} for name in ("origin", "object_id", "version_id")},
        "required": ["origin", "object_id", "version_id"], "additionalProperties": False},
    "detail": {"type": "string", "enum": ["overview", "detailed"]},
}


def bind_sources(service, research, spec, arguments):
    """Retain exact source access before the asynchronous overview is prepared."""
    from .session_sources import read_source
    session_id = spec["domain"].get("session_id")
    if session_id:
        for field in ("material_ref", "representation_ref"):
            if arguments.get(field):
                read_source(service, research, arguments[field], scope=spec["scope"],
                            session_id=session_id, limit=1)


def prepare(service, research, parent_spec, arguments, key, model_for):
    """Use actual research context/configuration; never accept a tool-supplied RunSpec or scope."""
    if "material_ref" not in arguments:
        raise ValueError("knowledge overview requires material_ref for one acquired material, "
                         "with representation_ref when available; use synthesize with materials "
                         "to compare multiple materials")
    current = current_reading(service, parent_spec, arguments)
    if current is not None:
        return current
    arguments = deepcopy(arguments)
    arguments["action"] = "overview"
    arguments.setdefault("question", "")
    session_id = parent_spec["domain"].get("session_id")
    model_cursor = research.store.event_cursor(session_id) if session_id else None
    _, spec = inquiry(research, parent_spec, arguments, key, [], model_for)
    bind_sources(service, research, spec, arguments)
    # Message identities and the overview's concision are not semantic context;
    # the actual original/aligned goal, Step and native caller blocks are.
    context = deepcopy(spec["messages"][1]["content"])
    return service.prepare_overview(arguments["material_ref"], arguments.get("representation_ref"),
        scope=parent_spec["scope"], operation_id=key, spec=spec,
        request_context=context, detail=arguments.get("detail", "overview"), model_event_cursor=model_cursor)


def ready(result):
    from .overview import TERMINAL
    return result["status"] in TERMINAL or "current_reading" in result


def current_reading(service, spec, arguments):
    """A reader cannot wait for another overview of its own unfinished source."""
    from .execution import semantic_owner
    owner = semantic_owner(service, spec)
    if owner is None or owner["kind"] != "overview":
        return None
    overview = service._overviews()
    row = overview._row(owner["operation_id"], spec["scope"])
    request = json.loads(row["request_json"])
    if any(request.get(name) != arguments.get(name) for name in ("material_ref", "representation_ref")):
        return None
    stage = service.db.execute("""SELECT inputs_json,output_json,error_json FROM knowledge_overview_stages
        WHERE task_key=:key AND stage_id=:stage""", {"key": row["key"], "stage": owner["stage_id"]}).fetchone()
    if stage["output_json"] is not None or stage["error_json"] is not None:
        return None
    result = overview.get(owner["operation_id"], scope=spec["scope"])
    return {**result, "current_reading": {"run_id": spec["run_id"], "stage_id": owner["stage_id"],
                "source_ranges": [{name: item[name] for name in ("id", "material_ref", "representation_ref",
                    "start", "end", "byte_start", "byte_end") if name in item}
                    for item in json.loads(stage["inputs_json"])]},
            "read": {"action": "read", "ref": request["representation_ref"] or request["material_ref"]},
            "message": "These exact source versions already belong to this Run's unfinished reading. "
                       "Use the supplied ranges or read the original/parsed reference for more, "
                       "then finish the current contribution; no dependent reader was started."}
