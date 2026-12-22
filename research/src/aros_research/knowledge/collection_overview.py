"""Expand a frozen collection into bounded inputs for the existing overview stages."""
from dataclasses import asdict
import json
from pathlib import PurePosixPath

from ._storage import identity, normalize_scope, scope_filter
from .acquisition import AcquisitionService
from .download import AcquisitionLimits
from .ocr import OCRConfig
from .overview_identity import fields as identity_fields
from .parsing import MIME_FORMATS, TEXT_MIMES, TEXT_NAMES, TEXT_SUFFIXES


def base_manifest(overview, request, original):
    counts = original["metadata"]["collection"]
    manifest = {
        "source": {"material_ref": original["ref"], "representation_ref": None,
                   "title": original["title"], "kind": original["kind"], "scope": original["scope"],
                   "material_sha256": original["sha256"], "sources": original["sources"],
                   "metadata": original["metadata"]},
        "parsing": {"status": "pending", "total_files": counts["file_count"], "parsed_files": 0,
                    "unread_files": counts["file_count"], "partial_files": 0, "inventory_complete": False},
        "units": [], "total_chars": 0, "total_sections": 0,
        "collection": {"phase": "entries", "directories": [{"path": "", "cursor": None}],
                       "directory": 0, "entries": [], "members": [], "next_member": 0,
                       "limits": asdict(overview.knowledge.acquisition_limits_for(request["spec"]["scope"])),
                       "ocr": asdict(overview.knowledge.ocr_config) if overview.knowledge.ocr_config else None}}
    overview._limits(request, manifest)
    return manifest


def plan(overview, request, original):
    from .collection_batches import plan as batched_plan
    return batched_plan(overview, request, original)


def _retained(overview, material, parsed, scope):
    visible, values = scope_filter(overview.db.dialect, "scope_json", normalize_scope(scope),
                                   exact_scope=overview.knowledge.exact_scope)
    rows = overview.db.execute(f"""SELECT result_json FROM knowledge_overview_publications
        WHERE {visible} AND source_key=:source AND context_key=:context ORDER BY detail,key""",
        {**values, "source": identity([material, parsed]), "context": identity(None)})
    for row in rows:
        result = json.loads(row[0])
        coverage = result.get("coverage") or {}
        if (coverage.get("status") == "complete" and coverage.get("overview_complete")
                and coverage.get("source_parsing", {}).get("status") == "ready"
                and isinstance(result.get("summary"), str) and result["summary"].strip()):
            return result
    return None


def _entries(overview, request, manifest):
    collection = manifest["collection"]
    directory = collection["directories"][collection["directory"]]
    page = overview.knowledge.collection_entries(manifest["source"]["material_ref"],
        scope=manifest["source"]["scope"], path=directory["path"], cursor=directory["cursor"], limit=50)
    _retain(overview, request, [page, *({"ref": item["ref"], "scope": page["scope"]}
                                      for item in page["items"] if item["kind"] == "file" and item.get("ref"))])
    collection["entries"].extend(page["items"])
    collection["directories"].extend({"path": item["path"], "cursor": None}
                                     for item in page["items"] if item["kind"] == "directory")
    directory["cursor"] = page["next_cursor"]
    if page["next_cursor"] is None:
        collection["directory"] += 1
    if collection["directory"] == len(collection["directories"]):
        collection["phase"] = "members"
        manifest["parsing"]["inventory_complete"] = True
        collection["files"] = [index for index, item in enumerate(collection["entries"]) if item["kind"] == "file"]
        manifest["parsing"]["total_files"] = len(collection["files"])


def _retain(overview, request, records):
    session = request["spec"]["domain"].get("session_id")
    if session:
        from .session_sources import _bind_many
        _bind_many(overview.db, request["spec"]["scope"], session,
                   ((record["ref"], record["scope"]) for record in records),
                   {"kind": "collection_overview", "material_ref": request["material_ref"]})


def _finish(manifest):
    members = manifest["collection"]["members"]
    parsed = sum(member.get("representation_ref") is not None for member in members)
    partial = sum(member.get("representation_ref") is not None and member["parsing"].get("status") != "ready"
                  for member in members)
    unread = sum(member.get("unread", False) or member.get("representation_ref") is None for member in members)
    manifest["parsing"].update(parsed_files=parsed, partial_files=partial, unread_files=unread,
                               status="partial" if unread or partial else "ready")
    manifest["collection"]["phase"] = "ready"


def advance(overview, request, scope, generation, manifest, position):
    """Retain one directory page or one member plan per durable worker advance."""
    collection = manifest["collection"]
    if collection["phase"] == "entries":
        _entries(overview, request, manifest)
        return []
    files = collection["files"]
    if collection["next_member"] == len(files):
        _finish(manifest)
        if position:
            return []
        section = {"id": "collection:structure", "start": 0, "end": 0, "byte_start": 0, "byte_end": 0,
                   "structure": {"entry_count": len(collection["entries"]), "file_count": 0,
                                 "read": {"action": "entries", "ref": request["material_ref"],
                                          "scope": manifest["source"]["scope"]}}}
        manifest["total_sections"] = 1
        return [overview._stage(generation, "extract", 0, 0, [section])]

    entry = collection["entries"][files[collection["next_member"]]]
    planned = member_plan(overview, request, generation, manifest, entry, collection["next_member"])
    if planned is None:
        return []
    sections, member, chars, output = planned
    stages = []
    for index, section in enumerate(sections):
        stage = overview._stage(generation, "extract", 0, position + index, [section])
        if output is not None:
            stage["retained_output"] = {**output, "covered_inputs": [section["id"]]}
        stages.append(stage)
    collection["members"].append(member)
    collection["next_member"] += 1
    manifest["total_chars"] += chars
    manifest["total_sections"] += len(stages)
    return stages


def member_acquisition(overview, request, generation, manifest, entry):
    collection = manifest["collection"]
    source_scope = entry.get("scope", manifest["source"]["scope"])
    operation = "collection-reading:" + identity([generation, entry["path"], entry["ref"], collection["limits"], collection["ocr"]])
    acquirer = AcquisitionService(overview.universe, overview.knowledge.state_path,
        AcquisitionLimits(**collection["limits"]), OCRConfig(**collection["ocr"]) if collection["ocr"] else None,
        gateway=overview.knowledge.gateway)
    source = {"ref": entry["ref"], "parse": True}
    media = entry["media_type"].split(";", 1)[0].strip().lower()
    path = PurePosixPath(entry["path"])
    if (media not in MIME_FORMATS and media not in TEXT_MIMES and
            not media.startswith("text/") and not media.endswith(("+json", "+xml")) and
            (path.suffix.lower() in TEXT_SUFFIXES or path.name.lower() in TEXT_NAMES)):
        source["media_type"] = "text/plain"
    return operation, acquire_member(acquirer, source, source_scope, operation)


def member_plan(overview, request, generation, manifest, entry, ordinal, *, acquisition=None):
    collection = manifest["collection"]
    source_scope = entry.get("scope", manifest["source"]["scope"])
    if not entry.get("ref"):
        error = entry.get("error") or {"code": "member_unavailable", "message": "No retained bytes for this member", "retryable": False}
        parsing = {"status": "unavailable", "error": error}
        member = {"ordinal": ordinal, "path": entry["path"], "material_ref": None, "scope": source_scope,
                  "representation_ref": None, "parsing": parsing, "unread": True, "error": error}
        if entry.get("_collection_ref"):
            member.update(collection_ref=entry["_collection_ref"], collection_path=entry["_collection_path"])
        section = {**member, "id": f"member:{ordinal}:section:0", "start": 0, "end": 0, "byte_start": 0, "byte_end": 0,
            "read": {"action": "entries", "ref": entry.get("_collection_ref", request["material_ref"]), "scope": source_scope}}
        return [section], member, 0, None
    operation, acquired = acquisition or member_acquisition(overview, request, generation, manifest, entry)
    if acquired["status"] == "pending":
        return None
    item = acquired["items"][0]
    parsed = item.get("representation")
    _retain(overview, request, [value for value in (item.get("material"), parsed) if value])
    member = {"ordinal": ordinal, "path": entry["path"], "material_ref": entry["ref"], "scope": source_scope,
              "representation_ref": parsed["ref"] if parsed else None, "acquisition_id": operation,
              "parsing": item.get("parsing") or {"status": item["status"]}}
    if entry.get("_collection_ref"):
        member.update(collection_ref=entry["_collection_ref"], collection_path=entry["_collection_path"])
    if parsed:
        member["units"] = parsed["metadata"].get("units", [])
    if item.get("error"):
        member["error"] = item["error"]
    if item.get("collection") and collection.get("format") == 3:
        nested = item["collection"]
        if nested["manifest_ref"] not in entry["_ancestors"]:
            from .collection_tree import section
            member["collection"] = nested
            return [section(entry, member)], member, 0, None
        member.update(unread=True, parsing={"status": "unavailable"}, error={
            "code": "collection_reference_cycle", "message": "This member refers to an ancestor collection."})
    anchor = {name: member[name] for name in ("path", "material_ref", "representation_ref", "scope")}
    if collection.get("format") in {2, 3}:
        anchor["parsing"] = member["parsing"]
        if member["parsing"].get("next_parse_cursor") and member["parsing"].get("coverage", {}).get("source_range"):
            anchor["source_range"] = member["parsing"]["coverage"]["source_range"]
    anchor["read"] = {"action": "read", "ref": member["representation_ref"] or entry["ref"], "scope": source_scope}
    retained = _retained(overview, entry["ref"], parsed["ref"], source_scope) if parsed else None
    output = None
    if retained:
        publication = overview.universe.read(retained["overview_ref"], scope=source_scope, limit=1)["object"]
        _retain(overview, request, [publication])
        member["overview_ref"] = retained["overview_ref"]
        anchor["source_overview"] = {"overview_ref": retained["overview_ref"], "basis": "neutral_material_overview",
                                     "read": {"action": "read", "ref": retained["overview_ref"], "scope": source_scope}}
        reusable = {"id": "member", "overview": retained["summary"], "request_view": ""}
        if request["request_context"] is None and overview._fits(request, manifest, [reusable], "merge"):
            chars = retained["coverage"]["total_chars"]
            sections = [{**anchor, "overview_ref": retained["overview_ref"], "basis": "retained_neutral_overview",
                         "start": 0, "end": chars, "byte_start": 0, "byte_end": parsed["size_bytes"]}]
            output = {"overview": retained["summary"], "request_view": "", "reused": True,
                      "result_ref": retained["overview_ref"], "source_run_ids": retained.get("source_run_ids", []),
                      **identity_fields(retained)}
            if collection.get("format") in {2, 3} and member["parsing"].get("next_parse_cursor"):
                member.update(parsing=retained["coverage"]["source_parsing"], basis="retained_neutral_overview",
                    representations=[{"representation_ref": source["ref"], "scope": source_scope}
                        for source in publication["sources"] if source.get("ref") != entry["ref"]])
                sections[0].update(parsing=member["parsing"], byte_start=0, byte_end=0,
                                   source_range=member["parsing"].get("coverage", {}).get("source_range"),
                                   read={"action": "read", "ref": retained["overview_ref"], "scope": source_scope})
    if output is None:
        if parsed:
            try:
                sections, chars = overview._text_sections(request, manifest, parsed["ref"], source_scope, anchor,
                    section_prefix=f"member:{ordinal}:section")
            except (ValueError, UnicodeError) as error:
                member["error"] = {"message": str(error)}
                member["parsing"] = {**member["parsing"], "status": "partial"}
                sections, chars = [], 0
        else:
            sections, chars = [], 0
        if not sections:
            member["unread"] = True
            sections = [{**anchor, "start": 0, "end": 0, "byte_start": 0, "byte_end": 0, "unread": True,
                         "parsing": member["parsing"], "error": member.get("error")}]
    for index, section in enumerate(sections):
        section["id"] = f"member:{ordinal}:section:{index}"
    return sections, member, chars, output


def acquire_member(acquirer, source, scope, operation):
    # An accepted parse retains its original format/profile across upgrades.
    try:
        retained = acquirer.get(operation, scope=scope)
    except KeyError:
        if callable(getattr(acquirer.gateway, "start_execution", None)):
            return acquirer.prepare([source], scope=scope, operation_id=operation)
        return acquirer.acquire([source], scope=scope, operation_id=operation, max_workers=1)
    if callable(getattr(acquirer.gateway, "start_execution", None)):
        return retained
    return acquirer.resume(operation, scope=scope, max_workers=1)
