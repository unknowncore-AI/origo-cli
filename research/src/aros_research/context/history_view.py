"""Research-facing history, separate from exact selection and coverage records."""
from copy import deepcopy

from aros_research.long_memory.model_view import reading_reference, record as step, reference


def _pick(value, fields):
    return {key: deepcopy(value[key]) for key in fields if key in value}


def publication(value):
    result = {key: deepcopy(item) for key, item in value.items()
              if key not in {"schema", "session_id", "status", "coverage", "coverage_sha256", "ref",
                             "authored_ref", "authored_revision", "amendment"}}
    # Sparse can stand in for its Dense anchor. Keep that one exact expansion
    # address; the fully inline publication does not need another object ledger.
    if isinstance(result.get("dense_ref"), dict):
        result["dense_ref"] = reference(result["dense_ref"])
    return result


def inherited(value, *, tools=None):
    result = deepcopy(value)
    if isinstance(value.get("origin"), dict):
        result["origin"] = _pick(value["origin"], ("session_id", "format", "archive"))
    if isinstance(value.get("legacy_origin"), dict):
        result["legacy_origin"] = _pick(value["legacy_origin"], ("session_id", "format", "archive"))
    if isinstance(value.get("goal_versions"), list):
        result["goal_versions"] = [_pick(goal, ("goal", "reason")) if isinstance(goal, dict) else deepcopy(goal)
                                   for goal in value["goal_versions"]]
    if isinstance(value.get("conversation"), list):
        result["conversation"] = [_pick(message, ("actor", "kind", "content", "recipient", "human_user_id"))
                                  for message in value["conversation"]]
    if value.get("spirit_memory"):
        from aros_research.spirit.memory_feedback import context_view
        result["spirit_memory"] = context_view(value["spirit_memory"], tools=tools)
    return result


def history(value, *, tools=None):
    result = deepcopy(value)
    if value.get("published_memory") is not None:
        result["published_memory"] = publication(value["published_memory"])
    if value.get("inherited_context") is not None:
        result["inherited_context"] = inherited(value["inherited_context"], tools=tools)
    if "inherited_publications" in value:
        result["inherited_publications"] = [publication(item) for item in value["inherited_publications"]]
    if "steps" in value:
        result["steps"] = [step(item) for item in value["steps"]]
    return result


def retrieved(value):
    items = []
    for item in value.get("items", []):
        view = _pick(item, ("ordinal", "complete", "excerpt", "excerpt_kind", "character_range"))
        if isinstance(item.get("source"), dict) and item["source"].get("session_id"):
            view["source"] = {"session_id": item["source"]["session_id"]}
        if isinstance(item.get("record"), dict):
            view["record"] = step(item["record"])
        if item.get("ref") and (not item.get("complete") or "record" not in view):
            view["ref"] = reading_reference(item["ref"])
        items.append(view)
    return {"items": items}


def instruction_conflicts(values):
    return [_pick(value, ("target", "path", "file_content", "version_content",
                          "destination_path", "destination_content")) for value in values]
