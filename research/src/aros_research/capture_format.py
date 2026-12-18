"""Lossless sharing of repeated native-context text inside one immutable capture."""
from copy import deepcopy
import json


SCHEMA = "research-step-capture.v3"
ENCODING = "research-capture-text-refs.v1"


def _json(value):
    return json.dumps(value, ensure_ascii=False, sort_keys=True, separators=(",", ":"), allow_nan=False)


def _pointer(parts):
    return "/" + "/".join(str(part).replace("~", "~0").replace("/", "~1") for part in parts)


def _at(value, parts):
    for part in parts:
        value = value[int(part)] if isinstance(value, list) else value[part]
    return value


def _parts(pointer):
    if not isinstance(pointer, str) or not pointer.startswith("/"):
        raise ValueError("Capture text references require an absolute JSON Pointer")
    return [part.replace("~1", "/").replace("~0", "~") for part in pointer[1:].split("/")]


def pack(record):
    """Share only byte-identical context text where its reference saves space.

    Authored Step fields and the readable Session projection stay literal.
    References live outside user data; an original null or ref-shaped object
    cannot be mistaken for an encoded string. Targets are always literal text.
    """
    if record.get("schema") != SCHEMA or "encoding" in record:
        raise ValueError("Pack a new v3 capture before publication")
    result = json.loads(_json(record))
    occurrences = {}

    def walk(value, path):
        if isinstance(value, str):
            occurrences.setdefault(value, []).append(path)
        elif isinstance(value, dict):
            for key in sorted(value):
                walk(value[key], (*path, key))
        elif isinstance(value, list):
            for index, item in enumerate(value):
                walk(item, (*path, index))

    if "checkpoint" in result["step"]:
        walk(result["step"]["checkpoint"], ("step", "checkpoint"))
    for index, run in enumerate(result.get("session_snapshot", {}).get("runs", [])):
        for field in ("spec", "snapshot"):
            if field in run:
                walk(run[field], ("session_snapshot", "runs", index, field))
    refs, saved_bytes = [], 0
    for text, paths in occurrences.items():
        if len(paths) < 2:
            continue
        size = len(_json(text).encode("utf-8"))
        for path in paths[1:]:
            ref = {"pointer": _pointer(path), "source_pointer": _pointer(paths[0])}
            saving = size - len(_json(ref).encode("utf-8")) - len("null,")
            if saving <= 0:
                continue
            parent = _at(result, path[:-1])
            parent[path[-1]] = None
            refs.append(ref)
            saved_bytes += saving
    if refs:
        overhead = len(_json({"encoding": {"schema": ENCODING, "text_refs": []}}).encode("utf-8")) - 2
        if saved_bytes <= overhead:
            return json.loads(_json(record))
        result["encoding"] = {"schema": ENCODING, "text_refs": refs}
    return result


def restore(record):
    """Restore original fields before a structured read; v1/v2 are unchanged."""
    if not isinstance(record, dict) or record.get("schema") != SCHEMA or "encoding" not in record:
        return record
    encoding = record["encoding"]
    if encoding.get("schema") != ENCODING:
        raise ValueError("Unsupported research capture text encoding")
    result = deepcopy(record)
    for ref in encoding["text_refs"]:
        text = _at(record, _parts(ref["source_pointer"]))
        if not isinstance(text, str):
            raise ValueError("Research capture text reference must point to literal text")
        path = _parts(ref["pointer"])
        parent = _at(result, path[:-1])
        key = int(path[-1]) if isinstance(parent, list) else path[-1]
        if parent[key] is not None:
            raise ValueError("Research capture text reference would replace an original value")
        parent[key] = text
    result.pop("encoding")
    return result
