"""User-readable projection of a published synthesis; originals stay in place."""
from copy import deepcopy
import json

from ._storage import encoded
from .client import UniverseConflict
from .files import MaterialFiles
from .synthesis_sources import record as read_record


def files(knowledge, request):
    root = request["spec"].get("workspace_root")
    return MaterialFiles(knowledge.universe, knowledge.state_path, root) if root else None


def annotate(page, bindings):
    refs = [item["ref"] for item in page["items"] if item and item.get("kind") == "knowledge_synthesis"]
    views = bindings.lookup_many(refs, view="synthesis")
    return {**page, "items": [{**item, "synthesis_file": views[encoded(item["ref"])]}
        if item and encoded(item.get("ref")) in views else item for item in page["items"]]}


def render(record, ref, bindings):
    if record.get("schema_version", 1) < 2:
        from .synthesis_coverage import interpretation_manifest
        record = interpretation_manifest(record)
    lines = ["# " + " ".join(record["question"].split()), "", record["summary"], ""]
    for name, heading in (("connections", "Connections"), ("disagreements", "Disagreements"),
                          ("open_questions", "Open Questions"), ("revisions", "Revised Judgments")):
        if record.get(name):
            lines.extend(["## " + heading, ""])
            for finding in record[name]:
                lines.extend([finding["explanation"], ""])
                if finding.get("basis", "unspecified") != "unspecified":
                    lines.extend(["Basis: " + finding["basis"] + ".", ""])
    lines.extend(["## Materials And Coverage", ""])
    originals = bindings.lookup_many(item[name] for item in record["materials"]
                                    for name in ("material_ref", "representation_ref"))
    overviews = bindings.lookup_many((item["overview_ref"] for item in record["materials"] if item["overview_ref"]), view="overview")
    for item in record["materials"]:
        lines.extend(["### " + " ".join(item["title"].split()), "", "Interpretation: " + item["status"] + ".", ""])
        for name, source_bindings in (("material", originals), ("representation", originals), ("overview", overviews)):
            file = source_bindings.get(encoded(item.get(name + "_ref")))
            if file:
                lines.append(f"[{name}]({file['uri']})")
        coverage = item.get("coverage") or {}
        parsing = coverage.get("source_parsing", {})
        if "represented_chars" in coverage and "total_chars" in coverage:
            lines.extend(["", f"Source reading: {coverage['represented_chars']} / {coverage['total_chars']} parsed characters; "
                          f"parsing {parsing.get('status', 'not_reported')}."])
        elif coverage:
            lines.extend(["", f"Source reading: {coverage.get('status', 'not_reported')}; "
                          f"parsing {parsing.get('status', 'not_reported')}."])
        lines.append("")
    basis = "selected parsed source versions" if record.get("schema_version", 1) >= 2 else "supplied interpretations"
    lines.extend(["## Source Record", "", "Coverage is of the " + basis + ", not independent source verification. "
                  "The exact original/parsed versions, source ranges, intermediate explanations and predecessor remain in this record.",
                  "", "```json", json.dumps(ref, ensure_ascii=False, indent=2), "```", ""])
    return "\n".join(lines)


def retain(knowledge, request, scope, result, *, publication=None, record=None):
    ref = result.get("synthesis_ref")
    bindings = files(knowledge, request) if ref else None
    if bindings is None:
        return result
    result = deepcopy(result)
    try:
        view = bindings.lookup(ref, view="synthesis")
        if view is None:
            if record is None:
                publication, record = read_record(knowledge, request, ref)
            view = bindings.publish_view(publication, render(record, ref, bindings), scope=scope, view="synthesis")
        result["synthesis_file"] = view
        result.pop("file_error", None)
    except UniverseConflict as error:
        if error.code != "file_conflict":
            raise
        result["file_error"] = {"code": error.code, "message": str(error)}
    return result
