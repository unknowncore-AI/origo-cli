"""Exact retained material selections for the existing organization batches."""
from copy import deepcopy
from itertools import islice
import json

from ._storage import encoded
from .client import UniverseNotFound
from .overview import _ref


def request(value):
    if not isinstance(value, dict) or set(value) - {"materials", "title"}:
        raise ValueError("Selected organization contains materials and an optional title")
    if not isinstance(value.get("materials"), list) or not value["materials"]:
        raise ValueError("Select at least one retained material")
    result = deepcopy(value)
    selected = set()
    for item in result["materials"]:
        if not isinstance(item, dict) or set(item) - {"material_ref", "representation_ref", "overview_ref"}:
            raise ValueError("Each material selects exact source references")
        item["material_ref"] = _ref(item.get("material_ref"))
        item.setdefault("representation_ref", None)
        for name in ("representation_ref", "overview_ref"):
            if item.get(name) is not None:
                item[name] = _ref(item[name])
        key = encoded([item["material_ref"], item.get("representation_ref")])
        if key in selected:
            raise ValueError("Select each material/representation version pair once")
        selected.add(key)
    if "title" in result and (not isinstance(result["title"], str) or not result["title"].strip()):
        raise ValueError("title must be nonempty text")
    return result


def resolve(knowledge, selection, scope):
    """Resolve visible exact versions in bounded metadata pages, without bodies."""
    refs = {encoded(ref): ref for item in selection for ref in item.values() if isinstance(ref, dict)}
    selected, records = list(refs.values()), []
    for start in range(0, len(selected), 50):
        records.extend(knowledge.universe.select(selected[start:start + 50], scope=scope, include_history=True)["items"])
    if set(refs) != {encoded(record["ref"]) for record in records}:
        raise UniverseNotFound("not_found", "Selected material version is not available")
    return records


def candidates(tasks, row, scope, saved):
    from .organization import _material_inputs
    from .synthesis_sources import validate_source
    selected = json.loads(row["request_json"])["materials"]
    page = list(islice(((ordinal, item) for ordinal, item in enumerate(selected) if ordinal not in saved), 50))
    knowledge = tasks.knowledge
    records = resolve(knowledge, [item for _, item in page], scope)
    records = knowledge.annotate_overviews({"items": records}, scope=scope)["items"]
    records = {encoded(item["ref"]): item for item in knowledge.annotate_files({"items": records})["items"]}

    def read(ref):
        return records[encoded(ref)]

    inputs = []
    for ordinal, item in page:
        raw = read(item["material_ref"])
        value = {"ordinal": ordinal, "status": "ready", "material": raw}
        if item.get("representation_ref"):
            parsed = read(item["representation_ref"])
            validate_source(raw, parsed)
            value.update(representation=parsed, parsing=parsed.get("metadata", {}).get("parsing"))
        overview_ref = item.get("overview_ref") or raw.get("neutral_overview_ref")
        if overview_ref:
            if item.get("overview_ref"):
                overview = read(overview_ref)
                sources = [source["ref"] for source in overview.get("sources", []) if source.get("ref")]
                if not any(ref in sources for ref in (raw["ref"], item.get("representation_ref")) if ref):
                    raise ValueError("Selected overview does not cite the selected material or representation")
                coverage = overview.get("metadata", {}).get("coverage", {})
            else:
                coverage = raw.get("overview_coverage", {})
            value["semantic_representation"] = {"status": "ready" if coverage.get("status") == "complete" else "partial",
                "overview_ref": overview_ref, "coverage": coverage}
        inputs.append(value)
    return _material_inputs(inputs)[0]
