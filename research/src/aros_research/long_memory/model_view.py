"""Model-facing source references; saved records and coverage stay unchanged."""
from copy import deepcopy

from aros_research.loop_compat import metadata


READING_VIEW = "navigator-reading.v2"
READING_VIEWS = frozenset({"navigator-reading.v1", READING_VIEW})


def reference(ref):
    if ref.get("kind") == "long_memory_raw":
        return {key: ref[key] for key in ("kind", "session_id", "version_id", "view") if key in ref}
    if all(key in ref for key in ("origin", "object_id", "version_id")):
        return {key: value for key, value in ref.items() if key not in {"sha256", "revision"}}
    if ref.get("uri"):
        return {key: value for key, value in ref.items() if key not in {"sha256", "revision"}}
    # Native references need their revision to read the saved observation.
    return dict(ref)


def source_identity(ref):
    if "view" in ref and ref["view"] not in READING_VIEWS:
        raise ValueError("Unknown research reading representation")
    return {key: value for key, value in ref.items() if key != "view"}


def reading_reference(ref, representation=READING_VIEW):
    return {**reference(ref), "view": representation} if ref.get("kind") == "long_memory_raw" else reference(ref)


def source(value):
    return {key: deepcopy(item) for key, item in value.items()
            if key not in {"step_id", "snapshot_id", "run_id", "loop_id", "sha256", "revision"}}


def artifact(value):
    if not isinstance(value, dict):
        return deepcopy(value)
    result = {key: deepcopy(item) for key, item in value.items()
              if key not in {"sha256", "revision", "scope"}}
    if value.get("uri") or value.get("path") or value.get("ref"):
        result.pop("asset_id", None)
    if isinstance(result.get("ref"), dict):
        result["ref"] = reference(result["ref"])
    return result


def _record_v1(value):
    """Existing saved fragment ranges keep their original representation."""
    value = metadata(value)
    result = {key: item for key, item in value.items()
              if key not in {"run_id", "loop_id", "trace_ref", "human_inputs_cut", "coverage"}}
    if isinstance(result.get("human_inputs"), list):
        result["human_inputs"] = [{key: item for key, item in message.items()
                                   if key not in {"session_id", "seq", "created_at", "updated_at", "recipient"}}
                                  for message in result["human_inputs"]]
    if isinstance(result.get("artifacts"), list):
        result["artifacts"] = [reference(item) if isinstance(item, dict) and item.get("uri") else item
                               for item in result["artifacts"]]
    return result


def record(value, representation=READING_VIEW):
    """Project the Step envelope, never an author's scientific JSON tree."""
    if representation == "navigator-reading.v1":
        return _record_v1(value)
    if representation != READING_VIEW:
        raise ValueError("Unknown research reading representation")
    result = {key: deepcopy(item) for key, item in metadata(value).items()
              if key not in {"id", "session_id", "loop_id", "run_id", "source", "source_refs", "trace_ref",
                             "coverage", "human_inputs_cut"}}
    if isinstance(value.get("source"), dict) and value["source"].get("session_id"):
        result["source"] = {"session_id": value["source"]["session_id"]}
    result["artifacts"] = [artifact(item) for item in value.get("artifacts", [])]
    if isinstance(result.get("human_inputs"), list):
        result["human_inputs"] = [{key: deepcopy(item) for key, item in message.items()
                                   if key in {"actor", "kind", "content", "recipient", "human_user_id", "sources"}}
                                  for message in result["human_inputs"]]
    return result


TASK_FIELDS = ("goal", "question", "kind", "module", "research_root", "working_directory", "memory_directory", "source_working_directory")


def task(body):
    return {key: body[key] for key in TASK_FIELDS if key in body}


def sources(body):
    return {key: value for key, value in body.items() if key not in {*TASK_FIELDS, "session_id"}}


def material(value):
    # Only the program-owned envelope is projected, never the author's record.
    if not value.get("ref"):
        return value
    representation = value.get("representation")
    view = {**value, "ref": (reading_reference(value["ref"], representation)
                            if representation in READING_VIEWS else reference(value["ref"]))}
    if isinstance(value.get("source"), dict) and representation != "navigator-reading.v1":
        view["source"] = source(value["source"])
    if value["ref"].get("kind") == "long_memory_raw" and isinstance(value.get("record"), dict):
        view["record"] = record(value["record"], representation=representation or READING_VIEW)
    return view
