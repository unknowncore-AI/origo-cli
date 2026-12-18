"""Continue one retained material through the existing acquisition/stage owners."""
from copy import deepcopy
from dataclasses import asdict
import json

from ._storage import encoded, identity
from .acquisition import AcquisitionService
from .download import AcquisitionLimits
from .ocr import OCRConfig
from .parsing import validate_cursor
from .session_sources import _bind


def _part(parsed, operation=None):
    return {"representation_ref": parsed["ref"], "scope": parsed["scope"],
            "parsing": parsed["metadata"]["parsing"], "units": parsed["metadata"].get("units", []),
            **({"acquisition_id": operation} if operation else {})}


def begin(overview, manifest, parsed, *, scope):
    report = manifest["parsing"]
    if report.get("status") != "partial" or not report.get("next_parse_cursor"):
        return
    try:
        validate_cursor(report["next_parse_cursor"])
    except ValueError:
        # Legacy page cursors do not identify an exact retained-source parse.
        return
    parser = report.get("parser", {})
    limits = asdict(overview.knowledge.acquisition_limits_for(scope))
    # The selected representation, not a worker's later configuration, fixes
    # the size and OCR profile of its continuation.
    limits.update({name: parser[name] for name in ("max_chars", "max_units") if name in parser})
    manifest["tail"] = {"limits": limits, "ocr": parser.get("ocr", {}).get("settings"),
                        "parts": [_part(parsed)]}
    _parsing(manifest)


def _has_gap(part):
    report = part["parsing"]
    return bool(part.get("unread") or report.get("error") or report.get("ocr", {}).get("issues") or
                (report.get("parser", {}).get("format") == "pdf" and report.get("coverage", {}).get("empty_units")))


def _parsing(manifest):
    parts = manifest["tail"]["parts"]
    first, last = parts[0]["parsing"], parts[-1]["parsing"]
    start = first.get("coverage", {}).get("source_range", {}).get("start")
    end = last.get("coverage", {}).get("source_range", {}).get("end")
    exhausted = last.get("coverage", {}).get("source_exhausted", False)
    cursor = last.get("next_parse_cursor")
    issues = start != {"unit": 0, "character": 0} or any(_has_gap(part) for part in parts)
    issues = issues or any(left["parsing"].get("coverage", {}).get("source_range", {}).get("end") !=
                           right["parsing"].get("coverage", {}).get("source_range", {}).get("start")
                           for left, right in zip(parts, parts[1:]))
    complete = start == {"unit": 0, "character": 0} and exhausted and not cursor and not issues
    manifest["parsing"] = {"basis": "retained_original_ranges", "status": "ready" if complete else "partial",
        "parts": len(parts), "next_parse_cursor": cursor,
        "coverage": {"source_range": {"start": start, "end": end}, "source_exhausted": exhausted,
                     "truncated": not exhausted, "has_gaps": bool(issues),
                     "expected_units": last.get("coverage", {}).get("expected_units"),
                     "note": first.get("coverage", {}).get("note"),
                     "characters": sum(part["parsing"].get("coverage", {}).get("characters", 0) for part in parts)}}


def anchor(manifest, part):
    return {"material_ref": manifest["source"]["material_ref"], "representation_ref": part["representation_ref"],
            "scope": part["scope"], "parsing": part["parsing"],
            "source_range": part["parsing"].get("coverage", {}).get("source_range"),
            "read": {"action": "read", "ref": part["representation_ref"], "scope": part["scope"]}}


def _retain(overview, request, parsed):
    session = request["spec"]["domain"].get("session_id")
    if session:
        _bind(overview.db, request["spec"]["scope"], session, parsed["ref"], parsed["scope"],
              {"kind": "material_overview", "material_ref": request["material_ref"]})


def advance(overview, key, request, generation, manifest, check):
    """Parse at most one source window after its predecessors have been read."""
    cursor = manifest["parsing"].get("next_parse_cursor")
    if not cursor or manifest["tail"].get("failure"):
        return False
    state = manifest["tail"]
    scope = manifest["source"]["scope"]
    operation = "overview-tail:" + identity([key, cursor, state["limits"], state["ocr"]])
    acquirer = AcquisitionService(overview.universe, overview.knowledge.state_path,
        AcquisitionLimits(**state["limits"]), OCRConfig(**state["ocr"]) if state["ocr"] else None,
        gateway=overview.knowledge.gateway)
    check()
    from .collection_overview import acquire_member
    source = {"ref": request["material_ref"], "parse_cursor": cursor}
    media = state["parts"][-1]["parsing"].get("parser", {}).get("media_type")
    if media:
        source["media_type"] = media
    acquired = acquire_member(acquirer, source, scope, operation)
    if acquired["status"] in {"pending", "paused"}:
        overview._update(key, status="pending", result={"coverage": overview._tail_progress(key, manifest)})
        return True
    item = acquired["items"][0]
    parsed, report = item.get("representation"), item.get("parsing", {})
    error = None
    source_range = report.get("coverage", {}).get("source_range", {})
    position = {name: cursor[name] for name in ("unit", "character")}
    next_cursor = report.get("next_parse_cursor")
    end = source_range.get("end", {})
    if parsed and not any(source.get("ref") == request["material_ref"] for source in parsed.get("sources", [])):
        error = "Continuation does not cite the selected material version"
    elif (source_range.get("start") != position or
          tuple(end.get(name, -1) for name in ("unit", "character")) <= (cursor["unit"], cursor["character"]) or
          (next_cursor and (next_cursor["unit"], next_cursor["character"]) <= (cursor["unit"], cursor["character"]))):
        error = "Continuation did not advance the selected original-source range"
    added = []
    if error is None:
        part = _part(parsed, operation) if parsed else {"representation_ref": None, "scope": scope,
            "parsing": report, "units": [], "unread": True, "acquisition_id": operation}
        try:
            sections, chars = (overview._text_sections(request, manifest, parsed["ref"], parsed["scope"],
                anchor(manifest, part), section_prefix=f"part:{len(state['parts'])}:section") if parsed else ([], 0))
        except (ValueError, UnicodeError) as failure:
            error = str(failure)
        else:
            if parsed:
                _retain(overview, request, parsed)
            added = [overview._stage(generation, "extract", 0, manifest["total_sections"] + index, [section])
                     for index, section in enumerate(sections)]
            state["parts"].append(part)
            manifest["total_chars"] += chars
            manifest["total_sections"] += len(sections)
            _parsing(manifest)
    if error:
        # Keep the pending cursor on failure. The acquisition receipt owns any
        # bytes already parsed; no failed range becomes represented evidence.
        state["failure"] = {"acquisition_id": operation, "message": error, "parsing": report,
                            **({"error": item["error"]} if item.get("error") else {}),
                            **({"representation_ref": parsed["ref"]} if parsed else {})}
        manifest["parsing"]["error"] = report.get("error") or item.get("error") or {"message": error}
    check()
    with overview.db.transaction(write=True, owner=("knowledge-overview", key)):
        overview.db.execute("UPDATE knowledge_overviews SET manifest_json=:manifest WHERE key=:key",
                            {"key": key, "manifest": encoded(manifest)})
        overview._save_stages(key, added)
    # Finish the existing reading of successful ranges. The source gap remains
    # partial and is never passed back to acquisition as an automatic retry.
    overview._update(key, status="pending", result={
        **({"error": state["failure"]} if error else {}),
        "coverage": overview._tail_progress(key, manifest)})
    return True


def coverage(manifest, sections):
    pending = [{name: value for name, value in source.items()
                if name in {"id", "material_ref", "representation_ref", "scope", "source_range",
                            "start", "end", "byte_start", "byte_end"}}
               for stage in sections if stage["output_json"] is None
               for source in json.loads(stage["inputs_json"])]
    cursor = manifest["parsing"].get("next_parse_cursor")
    start = manifest["parsing"]["coverage"]["source_range"]["start"]
    parts = manifest["tail"]["parts"]
    gaps = [{"source_range": part["parsing"].get("coverage", {}).get("source_range"), "parsing": part["parsing"]}
            for part in parts if _has_gap(part)]
    for left, right in zip(parts, parts[1:]):
        end = left["parsing"].get("coverage", {}).get("source_range", {}).get("end")
        beginning = right["parsing"].get("coverage", {}).get("source_range", {}).get("start")
        if end != beginning:
            gaps.append({"source_range": {"start": end, "end": beginning}, "reason": "discontinuous_parse_ranges"})
    if start != {"unit": 0, "character": 0}:
        gaps.insert(0, {"source_range": {"start": {"unit": 0, "character": 0}, "end": start}, "reason": "unselected_prefix"})
    return {"unrepresented_ranges": pending, "source_gaps": gaps,
            "unparsed_source": {"material_ref": manifest["source"]["material_ref"],
                "scope": manifest["source"]["scope"], "parse_cursor": cursor,
                "source_range": {"start": {name: cursor[name] for name in ("unit", "character")}, "end": None},
                **({"error": manifest["tail"]["failure"]} if manifest["tail"].get("failure") else {})}
                if cursor else None}


def locations(part, section):
    """Map a local parsed range back to its original units/characters."""
    result = []
    for unit in part["units"]:
        start, end = max(unit["start"], section["start"]), min(unit["end"], section["end"])
        if start >= end:
            continue
        location = deepcopy(unit)
        if "source_start" in unit:
            location.update(source_start=unit["source_start"] + start - unit["start"],
                            source_end=unit["source_start"] + end - unit["start"])
        location.update(start=start, end=end)
        result.append(location)
    return result
