"""One shared conversion request for a retained source and parser profile."""
import json
from pathlib import Path

from ._storage import atomic_json
from . import parser_execution


def retained_parser(retained):
    if not retained:
        return None
    if request := retained.get("request"):
        return request["parser"] if "source_ref" in request else json.loads(request["stdin"])["parser"]
    path = Path(retained["path"])
    try:
        request = json.loads(path.read_text(encoding="utf-8"))
    except FileNotFoundError:
        # Another importer can finish the shared request and release its input.
        # Its published cache still identifies the parser this item selected.
        try:
            return json.loads(path.with_suffix("").with_suffix(".json").read_text(encoding="utf-8"))["parser"]
        except FileNotFoundError:
            return None
    return request["parser"] if "source_ref" in request else json.loads(request["stdin"])["parser"]


def advance(gateway, material, parser, limits, cache_path, *, operation_key, check_lock, retain, retained,
            text_state=None):
    request_path = cache_path.with_suffix(".execution.json")
    request = (retained or {}).get("request")
    if request is None:
        if request_path.exists():
            request = json.loads(request_path.read_text(encoding="utf-8"))
        else:
            request = parser_execution.plan(material["ref"], material["scope"], parser, limits,
                                            operation_key=operation_key, text_state=text_state)
            check_lock()
            atomic_json(request_path, request)
    retain({"path": str(request_path), "execution_id": request["execution_id"], "request": request})
    parsed = parser_execution.advance(gateway, request, source_ref=material["ref"], scope=material["scope"])
    return parsed


def release(cache_path, retained, *, check_lock):
    """Release only the execution whose result the caller has durably frozen."""
    if not retained:
        return
    request_path = cache_path.with_suffix(".execution.json")
    if request_path.exists():
        request = json.loads(request_path.read_text(encoding="utf-8"))
        if request["execution_id"] == retained["execution_id"]:
            check_lock()
            cache_path.with_suffix(".input").unlink(missing_ok=True)
            request_path.unlink(missing_ok=True)
