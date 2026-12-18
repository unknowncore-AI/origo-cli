"""Original-source continuation and publication receipts for collection members."""
from copy import deepcopy
import json

from ._storage import encoded, identity
from .acquisition import AcquisitionService
from .download import AcquisitionLimits
from .ocr import OCRConfig
from .overview_tail import _parsing, _part, locations
from .parsing import validate_cursor


def start(member, collection):
    cursor = member["parsing"].get("next_parse_cursor")
    if collection.get("format") not in {2, 3} or not cursor:
        return None
    try:
        validate_cursor(cursor)
    except ValueError:
        return None
    part = {name: deepcopy(member[name]) for name in ("representation_ref", "scope", "parsing", "acquisition_id")}
    part["units"] = deepcopy(member.get("units", []))
    if member.get("unread"):
        part["unread"] = True
    member["representations"] = [part]
    return {"member": deepcopy(member), "tail": {"limits": collection["limits"], "ocr": collection["ocr"],
                                                "parts": [part]}}


def _aggregate(state):
    _parsing(state)
    state["member"]["parsing"] = state["parsing"]


def advance(overview, request, generation, manifest):
    """Acquire one exact window; the batch owner commits its stage and cursor."""
    from .collection_overview import _retain, acquire_member
    state = manifest["collection"]["active_member"]
    member, tail = state["member"], state["tail"]
    cursor = tail["parts"][-1]["parsing"]["next_parse_cursor"]
    operation = "collection-tail:" + identity([generation, member["material_ref"], cursor, tail["limits"], tail["ocr"]])
    acquirer = AcquisitionService(overview.universe, overview.knowledge.state_path,
        AcquisitionLimits(**tail["limits"]), OCRConfig(**tail["ocr"]) if tail["ocr"] else None,
        gateway=overview.knowledge.gateway)
    source = {"ref": member["material_ref"], "parse_cursor": cursor}
    media = tail["parts"][-1]["parsing"].get("parser", {}).get("media_type")
    if media:
        source["media_type"] = media
    acquired = acquire_member(acquirer, source, member["scope"], operation)
    if acquired["status"] in {"pending", "paused"}:
        return None
    item = acquired["items"][0]
    parsed, report = item.get("representation"), item.get("parsing", {})
    source_range = report.get("coverage", {}).get("source_range", {})
    position = {name: cursor[name] for name in ("unit", "character")}
    end, following = source_range.get("end", {}), report.get("next_parse_cursor")
    error = None
    if parsed and not any(source.get("ref") == member["material_ref"] for source in parsed.get("sources", [])):
        error = "Continuation does not cite the selected member version"
    elif (source_range.get("start") != position or
          tuple(end.get(name, -1) for name in ("unit", "character")) <= (cursor["unit"], cursor["character"]) or
          (following and (following["unit"], following["character"]) <= (cursor["unit"], cursor["character"]))):
        error = "Continuation did not advance the selected member range"
    part = _part(parsed, operation) if parsed else {"representation_ref": None, "scope": member["scope"],
        "parsing": report, "units": [], "unread": True, "acquisition_id": operation}
    anchor = {name: member[name] for name in ("path", "material_ref", "scope")}
    anchor.update(representation_ref=part["representation_ref"], scope=part["scope"], parsing=report, source_range=source_range,
                  read={"action": "read", "ref": part["representation_ref"] or member["material_ref"], "scope": part["scope"]})
    if member.get("overview_ref"):
        anchor["source_overview"] = {"overview_ref": member["overview_ref"], "basis": "neutral_material_overview",
                                    "read": {"action": "read", "ref": member["overview_ref"], "scope": member["scope"]}}
    sections, chars = [], 0
    if error is None and parsed:
        try:
            sections, chars = overview._text_sections(request, manifest, parsed["ref"], part["scope"], anchor,
                section_prefix=f"member:{member['ordinal']}:part:{len(tail['parts'])}:section")
        except (ValueError, UnicodeError) as failure:
            error = str(failure)
    if error:
        failure = {"path": member["path"], "material_ref": member["material_ref"],
            "scope": member["scope"], "parse_cursor": cursor, "acquisition_id": operation,
            "message": error, "parsing": report, **({"error": item["error"]} if item.get("error") else {}),
            **({"representation_ref": parsed["ref"]} if parsed else {})}
        # A failed window is an unread source receipt, not a collection barrier
        # or another interpretation task. Keep the last successful parse cursor.
        manifest["collection"]["active_member"] = None
        return [{**anchor, "id": f"member:{member['ordinal']}:part:{len(tail['parts'])}:unread",
            "start": 0, "end": 0, "byte_start": 0, "byte_end": 0, "unread": True,
            "parse_cursor": cursor, "source_range": {"start": position, "end": None}, "error": failure,
            "_member_failure": {"ordinal": member["ordinal"], **failure},
            "_retained": {"overview": "The remaining original-source range was not read because parsing failed.",
                          "request_view": ""}}], 0
    if parsed:
        _retain(overview, request, [parsed])
        if member["representation_ref"] is None:
            member["representation_ref"] = parsed["ref"]
        member.pop("unread", None)
    else:
        # Empty windows carry a source receipt, not an empty model task.
        sections = [{**anchor, "id": f"member:{member['ordinal']}:part:{len(tail['parts'])}:empty",
            "start": 0, "end": 0, "byte_start": 0, "byte_end": 0, "unread": True,
            "_retained": {"overview": "No readable text was extracted from this source range.", "request_view": ""}}]
    sections[0]["_member_part"] = {"ordinal": member["ordinal"], "part": len(tail["parts"]), **part}
    tail["parts"].append(part)
    _aggregate(state)
    if not following:
        manifest["collection"]["active_member"] = None
    return sections, chars


def publication(stages):
    """Reconstruct member provenance once from immutable per-stage receipts."""
    members, sections, containers = {}, [], []
    for stage in stages:
        if stage["kind"] != "extract":
            continue
        inputs = json.loads(stage["inputs_json"])
        for source in inputs:
            if "_container" in source:
                containers.append(deepcopy(source["_container"]))
            if "_member" in source:
                member = deepcopy(source["_member"])
                members[member["ordinal"]] = member
            if "_member_part" in source:
                part = source["_member_part"]
                member = members[part["ordinal"]]
                member["representations"].append({name: value for name, value in part.items() if name not in {"ordinal", "part"}})
            if "_member_failure" in source:
                failure = source["_member_failure"]
                members[failure["ordinal"]]["error"] = {name: value for name, value in failure.items() if name != "ordinal"}
        sections.append({**json.loads(stage["output_json"]), "id": stage["stage_id"],
                         "inputs": [{name: value for name, value in source.items() if not name.startswith("_")} for source in inputs]})
    ordered = sorted(members.values(), key=lambda member: member["ordinal"])
    by_path = {member["path"]: member for member in ordered}
    for member in ordered:
        parts = member.get("representations", [])
        if parts and member.get("basis") != "retained_neutral_overview":
            aggregate = {"tail": {"parts": parts}}
            _parsing(aggregate)
            member["parsing"] = aggregate["parsing"]
            if member["representation_ref"] is None:
                member["representation_ref"] = next((part["representation_ref"] for part in parts if part["representation_ref"]), None)
            if member["representation_ref"] is not None:
                member.pop("unread", None)
    for section in sections:
        for source in section["inputs"]:
            member = by_path.get(source.get("path"))
            if member is None or source.get("basis") == "retained_neutral_overview":
                source["locations"] = []
                continue
            part = next((part for part in member.get("representations", [])
                         if part["representation_ref"] == source.get("representation_ref")), member)
            source["locations"] = locations({"units": part.get("units", [])}, source)
    refs = [part["representation_ref"] for member in ordered for part in member.get("representations", [])
            if part.get("representation_ref")]
    refs.extend(member["error"]["representation_ref"] for member in ordered
                if member.get("error", {}).get("representation_ref"))
    refs.extend(container[name] for container in containers for name in ("material_ref", "manifest_ref"))
    return ordered, sections, list({encoded(ref): ref for ref in refs}.values()), containers
