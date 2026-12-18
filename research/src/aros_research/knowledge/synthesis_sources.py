"""Select exact parsed sources, retaining interpretations as secondary references."""
import base64
import codecs
from itertools import chain
import json

from ._storage import encoded, identity, normalize_scope
from .overview import TERMINAL as OVERVIEW_TERMINAL
from .overview_identity import fields as identity_fields
from .session_sources import source_scope
from .synthesis_prompt import FINDINGS, capacity
from . import synthesis_prompt as language


def read(knowledge, request, ref, **page):
    scope = request["spec"]["scope"]
    session = request["spec"]["domain"].get("session_id")
    saved = source_scope(knowledge, scope, session, ref) if session else None
    return knowledge.universe.read(ref, scope=saved or scope, **page)


def record(knowledge, request, ref):
    data, offset = bytearray(), 0
    while True:
        page = read(knowledge, request, ref, offset=offset, limit=65536, include_object=offset == 0)
        if offset == 0:
            obj = page["object"]
        data.extend(base64.b64decode(page["data_base64"], validate=True))
        if page["next_offset"] is None:
            return obj, json.loads(data)
        offset = page["next_offset"]


def job_id(operation_id, index):
    return f"{operation_id}:synthesis-source:{index}"


def jobs(knowledge, request, operation_id):
    if request.get("version", 1) >= 2:
        return []
    scope = request["spec"]["scope"]
    selected = [{"operation_id": job_id(operation_id, i), "scope": scope, "status": "pending"}
                for i, item in enumerate(request["materials"]) if not item.get("overview_ref")]
    by_key = {identity([scope, item["operation_id"]]): item for item in selected}
    keys = list(by_key)
    for start in range(0, len(keys), 500):
        params = {f"key_{i}": key for i, key in enumerate(keys[start:start + 500])}
        placeholders = ",".join(":" + key for key in params)
        rows = knowledge.db.execute(f"SELECT key,status FROM knowledge_overviews WHERE key IN ({placeholders})", params)
        for row in rows:
            by_key[row["key"]]["status"] = row["status"]
    return selected


def validate_source(raw, parsed, *, authored=True):
    direct = (authored and raw["ref"] == parsed["ref"] and raw["kind"] in {"note", "topic"})
    if not direct and raw["ref"] not in [source.get("ref") for source in parsed.get("sources", [])]:
        raise ValueError("Selected representation does not cite the selected material version")
    if not parsed["media_type"].startswith("text/"):
        raise ValueError("Select an exact UTF-8 text version for source reading")
    return direct


def _selected(knowledge, request):
    """Validate all exact source bindings before admitting any model work."""
    objects = []
    for item in request["materials"]:
        raw = read(knowledge, request, item["material_ref"], limit=1)["object"]
        parsed = (raw if item["representation_ref"] == raw["ref"] else
                  read(knowledge, request, item["representation_ref"], limit=1)["object"])
        direct = validate_source(raw, parsed, authored=request.get("version", 1) >= 2)
        overview_object, overview = None, None
        overview_ref = item.get("overview_ref")
        if not direct and overview_ref is None and request.get("version", 1) >= 2:
            annotated = knowledge.annotate_overviews({"items": [parsed]}, scope=request["spec"]["scope"])["items"][0]
            if annotated.get("overview_applicability", {}).get("request_context_match"):
                overview_ref = annotated["overview_ref"]
        if overview_ref:
            from .synthesis_metadata import overview as overview_metadata
            overview_object, overview = overview_metadata(knowledge, request, overview_ref)
            check_overview(overview, item)
        objects.append((raw, parsed, overview_object, overview))
    previous_object, previous = (record(knowledge, request, request["previous_ref"])
                                 if request["previous_ref"] else (None, None))
    if previous is not None and previous.get("schema") != "aros.knowledge-synthesis":
        raise ValueError("previous_ref must name an exact Knowledge synthesis")
    return objects, previous_object, previous


def prepare(knowledge, request, operation_id):
    if request.get("version", 1) >= 2:
        return _parsed_sources(knowledge, request)
    objects, previous_object, previous = _selected(knowledge, request)
    results = []
    from .execution import model_preparation
    task_key = identity([normalize_scope(request["spec"]["scope"]), operation_id])
    cursor = lambda: knowledge.db.execute("SELECT model_event_cursor FROM knowledge_syntheses WHERE key=:key",
                                         {"key": task_key}).fetchone()[0]
    for index, item in enumerate(request["materials"]):
        if item.get("overview_ref"):
            results.append({"overview_ref": item["overview_ref"], "status": "ready"})
            continue
        with model_preparation(knowledge, request, cursor):
            result = knowledge.prepare_overview(item["material_ref"], item["representation_ref"],
                scope=request["spec"]["scope"], operation_id=job_id(operation_id, index),
                spec=request["spec"], request_context=None, model_event_cursor=cursor())
        results.append(result)
    if any(result["status"] not in OVERVIEW_TERMINAL for result in results):
        return None, None
    inputs, materials = [], []
    for index, (item, objects, result) in enumerate(zip(request["materials"], objects, results)):
        raw, parsed, overview_object, overview = objects
        ident = f"material:{index + 1}"
        source = {**item, "id": ident, "title": raw["title"], "scope": raw["scope"],
                  "representation_scope": parsed["scope"], "overview_ref": result.get("overview_ref"),
                  "status": result["status"], "coverage": None}
        if source["overview_ref"]:
            if overview is None:
                overview_object, overview = record(knowledge, request, source["overview_ref"])
            check_overview(overview, item)
            source["overview_scope"] = overview_object["scope"]
            source["coverage"] = overview["coverage"]
            source["status"] = ("ready" if overview["coverage"]["status"] == "complete"
                and overview["coverage"]["source_parsing"].get("status") in {"ready", "not_reported"} else "partial")
            refs = {name: source[name] for name in ("material_ref", "representation_ref", "overview_ref")}
            common = {**refs, "material_id": ident, "title": raw["title"],
                      "scope": raw["scope"], "representation_scope": parsed["scope"],
                      "overview_scope": overview_object["scope"],
                      "read": {"action": "read", "ref": source["overview_ref"], "scope": overview_object["scope"]},
                      "basis": "material_interpretation", "source_parsing": overview["coverage"]["source_parsing"]}
            inputs.append({**common, "id": ident + ":overview", "text": overview["overview"]})
            for section in overview["sections"]:
                inputs.append({**common, "id": ident + ":" + section["id"], "text": section["overview"],
                    "source_range": {key: section[key] for key in ("start", "end", "byte_start", "byte_end")}})
        else:
            source["errors"] = result.get("errors", []) or [{"message": result.get("error", "No material interpretation is available")}]
            inputs.append({"id": ident + ":unavailable", "material_ref": item["material_ref"],
                           "representation_ref": item["representation_ref"], "scope": raw["scope"],
                           "representation_scope": parsed["scope"], "basis": "unavailable_material",
                           "text": encoded({"status": source["status"], "errors": source["errors"]})})
        materials.append(source)
    return _manifest(request, materials, inputs, previous_object, previous)


def _manifest(request, materials, inputs, previous_object, previous):
    previous_materials = (previous or {}).get("materials", [])
    old = {encoded([item["material_ref"], item["representation_ref"]]): item for item in previous_materials}
    current = {encoded([item["material_ref"], item["representation_ref"]]): item for item in materials}
    changes = {name: [{key: selected[ident][key] for key in ("material_ref", "representation_ref")}
                     for ident in selected if ident not in compared]
               for name, selected, compared in (("added", current, old), ("removed", old, current))}
    if previous is not None:
        inputs.append({"id": "previous", "basis": "historical_comparison", "source_ref": request["previous_ref"],
                       "scope": previous_object["scope"],
                       "text": encoded({name: previous[name] for name in ("summary", *FINDINGS)})})
    manifest = {"materials": materials, "previous_ref": request["previous_ref"],
                "previous_scope": previous_object["scope"] if previous_object else None,
                "selection_changes": changes, "planning": capacity(request)}
    return manifest, inputs


def _text(knowledge, request, ref, start=0, end=None):
    data, offset = bytearray(), start
    while end is None or offset < end:
        page = read(knowledge, request, ref, offset=offset,
                    limit=min(65536, end - offset) if end is not None else 65536, include_object=False)
        block = base64.b64decode(page["data_base64"], validate=True)
        data.extend(block)
        offset += len(block)
        if page["next_offset"] is None:
            break
        if not block or page["next_offset"] != offset:
            raise ValueError("Invalid parsed source cursor")
    if end is not None and offset != end:
        raise ValueError("Parsed source range is no longer complete")
    return data.decode("utf-8")


def _parsed_sources(knowledge, request):
    objects, previous_object, previous = _selected(knowledge, request)
    materials = []
    for index, (item, (raw, parsed, overview_object, overview)) in enumerate(zip(request["materials"], objects)):
        ident = f"material:{index + 1}"
        parsing = ({"status": "not_reported", "basis": "authored_text"} if raw["ref"] == parsed["ref"] else
                   parsed["metadata"].get("parsing", {"status": "not_reported"}))
        source = {**item, "id": ident, "title": raw["title"], "scope": raw["scope"],
            "kind": raw["kind"],
            "representation_scope": parsed["scope"], "overview_ref": overview_object["ref"] if overview_object else None,
            "status": "ready" if parsing.get("status") in {"ready", "not_reported"} else "partial",
            "coverage": {"basis": "selected_parsed_text", "status": "partial", "reading_complete": False,
                         "total_chars": 0, "represented_chars": 0, "source_parsing": parsing}}
        if overview_object:
            source["overview_scope"] = overview_object["scope"]
            source.update(identity_fields(overview))
        materials.append(source)
    manifest, history = _manifest(request, materials, [], previous_object, previous)
    return manifest, chain(_parsed_inputs(knowledge, request, manifest, objects), history)


def _text_windows(knowledge, request, ref, bound):
    decoder, offset = codecs.getincrementaldecoder("utf-8")(), 0
    while True:
        page = read(knowledge, request, ref, offset=offset, limit=min(65536, bound), include_object=False)
        block = base64.b64decode(page["data_base64"], validate=True)
        final = page["next_offset"] is None
        yield decoder.decode(block, final=final), final
        offset += len(block)
        if final:
            break
        if not block or page["next_offset"] != offset:
            raise ValueError("Invalid parsed source cursor")


def _parsed_inputs(knowledge, request, manifest, objects):
    for source, (_, parsed, overview_object, overview) in zip(manifest["materials"], objects):
        ident, start, byte_start, has_text = source["id"], 0, 0, False
        plan, buffer = manifest["planning"], ""
        for text, final in _text_windows(knowledge, request, source["representation_ref"], plan["input_bound"]):
            has_text = has_text or bool(text.strip())
            buffer += text
            while buffer:
                end, byte_end = start + len(buffer), byte_start + len(buffer.encode("utf-8"))
                complete = start == 0 and byte_end == parsed["size_bytes"]
                item = {**{key: source[key] for key in ("material_ref", "representation_ref", "scope", "representation_scope")},
                    "id": ident + ":source", "material_id": ident, "title": source["title"], "kind": source["kind"],
                    "basis": "parsed_source", "text": buffer,
                    "source_range": {"start": start, "end": end, "byte_start": byte_start, "byte_end": byte_end},
                    "source_parsing": source["coverage"]["source_parsing"],
                    # Byte length bounds the character count while planning.
                    # Actual counts replace it before any stage is persisted.
                    "source_reading": {"status": "complete" if complete else "range",
                        "total_chars": parsed["size_bytes"], "total_bytes": parsed["size_bytes"]},
                    "read": {"action": "read", "ref": parsed["ref"], "scope": parsed["scope"],
                        "offset": byte_start, "limit": min(65536, byte_end - byte_start)},
                    **({"source_overview": {"ref": overview_object["ref"], "scope": overview_object["scope"], **identity_fields(overview),
                        "read": {"action": "read", "ref": overview_object["ref"], "scope": overview_object["scope"]}}}
                       if overview_object else {})}
                if not final and language.fits(request, plan, [item]):
                    break
                part = next(language.fragments(request, plan, item))
                span = part["source_range"]
                if part["source_reading"]["status"] == "range":
                    part["id"] = f"{ident}:source:{span['start']}:{span['end']}"
                yield part
                buffer = buffer[span["end"] - start:]
                start, byte_start = span["end"], span["byte_end"]
        if not has_text:
            raise ValueError("Selected parsed source is empty")
        if byte_start != parsed["size_bytes"]:
            raise ValueError("Parsed source range is no longer complete")
        source["coverage"]["total_chars"] = start


def source_counts(manifest, groups):
    counts = {item["id"]: item["coverage"]["total_chars"] for item in manifest["materials"]}
    for group in groups:
        for item in group:
            if item.get("basis") == "parsed_source":
                item["source_reading"]["total_chars"] = counts[item["material_id"]]


def retained(inputs):
    """The immutable source already owns these bytes; plans/parts keep ranges."""
    return [{key: value for key, value in item.items() if key != "text"}
            if item.get("basis") == "parsed_source" else item for item in inputs]


def input_size(inputs):
    return sum(item["source_range"]["byte_end"] - item["source_range"]["byte_start"]
               if item.get("basis") == "parsed_source" else len(item.get("text", "").encode("utf-8")) for item in inputs)


def hydrate(knowledge, request, inputs):
    result = []
    for item in inputs:
        if item.get("basis") == "parsed_source" and "text" not in item:
            span = item["source_range"]
            item = {**item, "text": _text(knowledge, request, item["representation_ref"], span["byte_start"], span["byte_end"])}
        result.append(item)
    return result


def check_overview(record, item):
    if (record.get("schema") != "aros.knowledge-overview" or any(
            record.get("source", {}).get(name) != item[name] for name in ("material_ref", "representation_ref"))):
        raise ValueError("Overview does not represent the selected exact material and parsed versions")
