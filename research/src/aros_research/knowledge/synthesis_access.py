"""Session-bound synthesis hook; product adapters own admission and delivery."""
from copy import deepcopy

from .delegation import inquiry
from .overview_access import PROPERTIES as OVERVIEW_PROPERTIES


REF = OVERVIEW_PROPERTIES["material_ref"]
PROPERTIES = {
    "materials": {"type": "array", "minItems": 1, "items": {
        "type": "object", "properties": {"material_ref": REF, "representation_ref": REF, "overview_ref": REF},
        "required": ["material_ref", "representation_ref"], "additionalProperties": False}},
    "previous_ref": REF,
}


def bind_sources(service, research, spec, arguments):
    from .session_sources import read_source
    session_id = spec["domain"].get("session_id")
    refs = [item[field] for item in arguments["materials"]
            for field in ("material_ref", "representation_ref", "overview_ref") if item.get(field)]
    if arguments.get("previous_ref"):
        refs.append(arguments["previous_ref"])
    for ref in refs:
        read_source(service, research, ref, scope=spec["scope"], session_id=session_id, limit=1)


def prepare(service, research, parent_spec, arguments, key, model_for):
    arguments = {**deepcopy(arguments), "action": "synthesize"}
    session_id = parent_spec["domain"].get("session_id")
    model_cursor = research.store.event_cursor(session_id) if session_id else None
    _, spec = inquiry(research, parent_spec, arguments, key, [], model_for)
    bind_sources(service, research, spec, arguments)
    return service.prepare_synthesis(arguments["materials"], question=arguments["question"],
        scope=spec["scope"], operation_id=key, spec=spec,
        request_context=deepcopy(spec["messages"][1]["content"]), previous_ref=arguments.get("previous_ref"),
        model_event_cursor=model_cursor)


def ready(result):
    from .synthesis import TERMINAL
    return result["status"] in TERMINAL
