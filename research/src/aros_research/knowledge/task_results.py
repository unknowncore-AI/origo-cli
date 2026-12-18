"""Compact task contributions from actual native results and typed material receipts."""
import json
from copy import deepcopy

from ._storage import encoded
from .layout import source_ref
from .overview_identity import FIELDS as IDENTITY_FIELDS, fields as identity_fields
from .parsing import continuation_source
from .task_documents import collect as collect_documents, linked as linked_documents, workspace_path


_ORIGINAL = ("material_ref", "scope", "title", "material_file", "collection")
_SEMANTIC = ("overview_ref", "overview_file", "summary", "coverage", "request_view", "context_key", "overview_applicability", *IDENTITY_FIELDS)


def _parsing(value, material_ref=None, media_type=None):
    result = {name: value[name] for name in ("status", "coverage", "next_parse_cursor", "next_source", "error", "ocr") if name in value}
    source = continuation_source(material_ref, value, media_type=media_type)
    if source:
        result["next_source"] = source
    return result


def _reading(value):
    if value.get("owner"):
        value = value.get("result") or {}
    result = {name: value[name] for name in _SEMANTIC if name in value}
    if value.get("status"):
        result["semantic_status"] = value["status"]
    return result


def _object(value):
    """Only source-owned fields establish a material binding, never body text."""
    if not isinstance(value, dict) or not value.get("ref"):
        return None
    meta, kind = value.get("metadata", {}), value.get("kind")
    if kind in {"material", "collection_member"}:
        result = {"material_ref": value["ref"], "material_file": value.get("file")}
        if meta.get("collection"):
            from .collections import description
            result["collection"] = description(value)
    elif kind in {"representation", "representation_part", "material_overview", "overview_view"}:
        material = value.get("material_ref") or source_ref(value)
        if not material:
            return None
        result = {"material_ref": material,
                  "representation_ref": value["ref"] if kind == "representation" else meta.get("representation_ref"),
                  "parsing": _parsing(meta.get("parsing", {}), material)}
        if kind == "representation":
            result["representation_file"] = value.get("file")
        elif kind == "material_overview":
            result.update(overview_ref=value["ref"], summary=meta.get("summary"),
                          coverage=meta.get("coverage"), context_key=meta.get("context_key"), **identity_fields(meta))
    else:
        return None
    result["title"] = value.get("title")
    if kind in {"material", "collection_member"}:
        result["scope"] = value.get("scope")
    result.update({name: value[name] for name in (
        "representation_ref", "material_file", "representation_file", *_SEMANTIC) if name in value})
    if value.get("overview_coverage") is not None:
        result["coverage"] = value["overview_coverage"]
    if result.get("overview_ref"):
        coverage = result.get("coverage") or {}
        result["semantic_status"] = ("ready" if coverage.get("status") == "complete"
            and coverage.get("source_parsing", {}).get("status", "not_reported") in {"ready", "not_reported"} else "partial")
    return result


def _materials(action, value):
    if action in {"acquire", "ingest"}:
        for item in value.get("items", []) if action == "acquire" else [value]:
            original, parsed = item.get("material") or {}, item.get("representation") or {}
            if not original.get("ref"):
                continue
            yield {"material_ref": original["ref"], "scope": original.get("scope"), "title": original.get("title"),
                   "material_file": original.get("file"), "representation_ref": parsed.get("ref"),
                   "representation_file": parsed.get("file"), "collection": item.get("collection"),
                   "parsing": _parsing(item.get("parsing") or parsed.get("metadata", {}).get("parsing", {}),
                                       original["ref"], original.get("media_type")),
                   **_reading(item.get("semantic_representation") or {})}
    elif action == "overview":
        yield {**{name: value[name] for name in (*_ORIGINAL, "representation_ref") if name in value}, **_reading(value)}
    elif action == "synthesize":
        for item in value.get("materials", []):
            yield {name: item[name] for name in (*_ORIGINAL, "representation_ref", "representation_file") if name in item} | {
                "parsing": _parsing((item.get("coverage") or {}).get("source_parsing", {}), item.get("material_ref")),
                **({"overview_ref": item["overview_ref"], **identity_fields(item)} if item.get("material_identity") else {})}
    elif action in {"read", "find", "query", "history"}:
        for item in [value.get("object")] if action == "read" else value.get("items", []):
            projected = _object(item)
            if projected:
                yield projected
    elif action == "entries":
        if value.get("ref"):
            yield {"material_ref": value["ref"], "scope": value.get("scope")}
        for item in value.get("items", []):
            if item.get("kind") == "file" and item.get("ref"):
                yield {"material_ref": item["ref"], "scope": item.get("scope", value.get("scope")), "title": item["path"]}


def _reference(action, value):
    if action not in {"reference", "read"}:
        return None
    record = value.get("object")
    if not isinstance(record, dict) or record.get("kind") != "reference" or not record.get("ref"):
        return None
    entry = value if action == "reference" else record.get("metadata", {}).get("bibliography", {})
    if not entry.get("citation_key"):
        return None
    return {"ref": record["ref"], "title": record["title"], "citation_key": entry["citation_key"],
            **({"scope": record["scope"]} if record.get("scope") else {})}


def material_references(action, value):
    """Exact material handles actually included in the typed tool result."""
    for item in _materials(action, value):
        for name in ("material_ref", "representation_ref", "overview_ref"):
            if item.get(name):
                yield item[name]


def _merge(materials, item, scope):
    if not item.get("material_ref"):
        return
    versions = materials.setdefault(encoded(item["material_ref"]), {})
    original = {name: item[name] for name in _ORIGINAL if item.get(name) is not None}
    for record in versions.values():
        record.update(original)
    parsed = item.get("representation_ref")
    if parsed is None and versions:
        return
    key = encoded(parsed)
    base = versions.pop("null", None) if parsed is not None else None
    if base is None:
        base = next(iter(versions.values()), {})
    record = versions.setdefault(key, {"material_ref": item["material_ref"], "scope": scope,
        "title": None, "representation_ref": parsed, "material_file": None, "representation_file": None,
        "overview_ref": None, "summary": None, "coverage": None, "semantic_status": "unavailable",
        **{name: base[name] for name in _ORIGINAL if name in base}})
    record.update(original)
    for name in ("representation_file", "parsing"):
        if item.get(name):
            record[name] = item[name]
    # A new parser version has its own reading. Null/pending retry receipts do
    # not erase completed semantics; replacing an overview replaces its context.
    if item.get("overview_ref"):
        if item["overview_ref"] != record.get("overview_ref"):
            for name in _SEMANTIC:
                record.pop(name, None)
            record["semantic_status"] = "unavailable"
        record.update({name: item[name] for name in _SEMANTIC if name in item})
        if item.get("semantic_status"):
            record["semantic_status"] = item["semantic_status"]
    elif not record.get("overview_ref") and item.get("semantic_status"):
        record["semantic_status"] = item["semantic_status"]


def source_contexts(gateway, snapshot):
    """Read one retained native context at a time, only when publishing a task."""
    run_id = snapshot["spec"]["run_id"]
    for version in range(snapshot.get("context_version", 0)):
        archive = gateway.context_archive(run_id, version)
        if archive["run_id"] != run_id or archive["context_version"] != version:
            raise ValueError("Knowledge contribution history belongs to a different native context")
        yield archive["messages"]
    yield snapshot.get("messages", [])


def _receipts(contexts):
    seen = set()
    for messages in contexts:
        calls = {call["tool_call_id"]: call for message in messages
                 for call in message.get("tool_calls", []) if call.get("name") in {"knowledge", "read_source"}}
        for message in messages:
            call_id = message.get("tool_call_id")
            call = calls.get(call_id)
            if message.get("role") != "tool" or not call or call_id in seen:
                continue
            seen.add(call_id)
            for block in message.get("content", []):
                if block.get("type") != "text":
                    continue
                try:
                    value = json.loads(block["text"])
                except (ValueError, KeyError):
                    continue
                from ..source_tools import receipt_arguments
                arguments = receipt_arguments(call, message, value)
                if arguments is not None:
                    yield arguments, value


def _restore_workspace_paths(item, spec):
    for field in ("file", "material_file", "representation_file", "overview_file", "synthesis_file"):
        file = item.get(field)
        if not isinstance(file, dict) or file.get("relative_to") != "working_directory":
            continue
        for key in ("path", "source_path"):
            if isinstance(file.get(key), str) and file[key]:
                file[key] = workspace_path(spec, file[key])
        del file["relative_to"]
    for material in (item.get("coverage") or {}).get("materials", []):
        _restore_workspace_paths(material, spec)


def response(task_id, snapshot, result_ref, coverage=None, *, contexts=None, source_scopes=None):
    from ..spirit.observations import project
    from .task_organization import Contributions
    run_id = snapshot["spec"]["run_id"]
    final = project({"run_id": run_id, "revision": snapshot["revision"],
                     "result": snapshot.get("result")}).get("result") or {}
    materials, syntheses, documents, links, saved, references = {}, {}, {}, {}, {}, {}
    organization = Contributions()
    contexts = contexts if contexts is not None else [snapshot.get("messages", [])]
    for arguments, value in _receipts(contexts):
        action = arguments.get("action")
        organization.collect(arguments, value)
        collect_documents(documents, links, saved, action, value, snapshot["spec"])
        if reference := _reference(action, value):
            references[encoded(reference["ref"])] = reference
        for item in _materials(action, value):
            _merge(materials, item, snapshot["spec"]["scope"])
        if action == "synthesize" and value.get("operation_id"):
            key = encoded([value.get("scope"), value["operation_id"]])
            syntheses[key] = {name: value[name] for name in (
                "operation_id", "scope", "question", "status", "synthesis_ref", "synthesis_file", "summary", "coverage",
                "part_refs", "previous_ref", "previous_scope", "errors") if name in value}
    collected = [item for versions in materials.values() for item in versions.values()]
    for section in (collected, syntheses.values()):
        for item in section:
            _restore_workspace_paths(item, snapshot["spec"])
    if source_scopes and collected:
        owners = source_scopes([item[name] for item in collected
                               for name in ("material_ref", "representation_ref", "overview_ref") if item.get(name)])
        for item in collected:
            owner = owners.get(encoded(item["material_ref"]))
            envelopes = [item]
            if isinstance(item.get("collection"), dict):
                envelopes.append(item["collection"])
                if isinstance(item["collection"].get("read"), dict):
                    envelopes.append(item["collection"]["read"])
            for envelope in envelopes:
                if owner is not None:
                    envelope["scope"] = owner
                else:
                    envelope.pop("scope", None)
    return {"task_id": task_id, "run_id": run_id, "status": snapshot["status"],
            "result_ref": result_ref, "content": final.get("content", []), "assets": final.get("assets", []),
            "materials": deepcopy(collected),
            "syntheses": deepcopy(list(syntheses.values())), "documents": linked_documents(documents, links, saved), "coverage": coverage,
            **({"references": deepcopy(list(references.values()))} if references else {}),
            **({"organization": organization.result()} if organization.entries else {}),
            "error": snapshot.get("error"), "usage": snapshot.get("usage", final.get("usage")),
            "waiting_reason": snapshot.get("waiting_reason")}
