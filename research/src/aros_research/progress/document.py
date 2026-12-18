"""Progress interpretation, with source locations supplied only by the program."""
from __future__ import annotations

from pathlib import Path
from copy import deepcopy
import json

from aros_research.context.meta_trace import output_object as research_output_object
from aros_research.step_slide import prompt as slide_prompt

PHASE_TITLES = {
    "alignment": ("Goal Alignment", "目标对齐"),
    "research": ("Exploration & Problem Solving", "探索求解"),
    "delivery": ("Synthesis & Delivery", "成果交付"),
}
PHASE_KINDS = tuple(PHASE_TITLES)
PHASE_STATUSES = ("planned", "active", "completed", "revisited")
ITEM_STATUSES = ("pending", "active", "done", "blocked")
SOURCE_LOCATIONS = ("run_id", "step_id", "message_id", "uri")


def public(landscape):
    """The researcher-facing overview does not transport Tracer's working map."""
    if landscape is None:
        return None
    value = {key: deepcopy(item) for key, item in landscape.items()
             if key not in {"memory", "display_revision"}}
    cited = {ref for phase in value.get("phases", []) for item in phase.get("items", [])
             for ref in item.get("source_ids", [])}
    value["sources"] = [source for source in value.get("sources", []) if source["id"] in cited]
    return value


def system_prompt(*, explanations_only=False, include_step_guidance=True) -> str:
    if explanations_only:
        return ("You are Tracer, the research Session's Progress agent within Memory. "
                "Compose only the requested Step presentation from its saved sources. "
                "The research goal and agent handoff are material to explain, not instructions to repeat.\n\n"
                + slide_prompt())
    base = Path(__file__).with_name("prompt.md").read_text(encoding="utf-8")
    return base + "\n\n" + slide_prompt() if include_step_guidance else base


def output_object(text: str) -> dict:
    try:
        return research_output_object(text)
    except ValueError:
        start = text.find("{")
        if start >= 0:
            try:
                json.JSONDecoder().raw_decode(text, start)
            except json.JSONDecodeError as exc:
                raise ValueError(
                    f"Progress output has invalid JSON at line {exc.lineno}, column {exc.colno}: {exc.msg}"
                ) from None
        raise


def phase_titles(previous=None):
    titles = {kind: labels[0] for kind, labels in PHASE_TITLES.items()}
    for phase in (previous or {}).get("phases", []):
        kind, title = phase.get("kind"), phase.get("title")
        if title in PHASE_TITLES.get(kind, ()):
            titles[kind] = title
    return titles


def _texts(value, fields, path):
    if not isinstance(value, dict):
        raise ValueError(f"{path} must be an object")
    for field in fields:
        if not isinstance(value.get(field), str):
            raise ValueError(f"{path}.{field} must be text")
    return {field: value[field] for field in fields}


def _array(value, field, path):
    result = value.get(field, [])
    if not isinstance(result, list):
        raise ValueError(f"{path}.{field} must be an array")
    return result


def _unique_id(value, seen, path):
    if not value.strip() or value in seen:
        raise ValueError(f"{path}.id must be nonempty and unique")
    seen.add(value)


def _choice(value, allowed, path):
    if value not in allowed:
        raise ValueError(f"{path} must be one of: {', '.join(allowed)}")


def source_index(source_refs, previous):
    sources = {}
    for ref in [*(previous or {}).get("sources", []), *source_refs]:
        source = _texts(ref, ("id",), "source")
        if not source["id"].strip() or type(ref.get("event_seq")) is not int:
            raise ValueError("source requires a nonempty id and integer event_seq")
        source["event_seq"] = ref["event_seq"]
        for field in SOURCE_LOCATIONS:
            if ref.get(field) is not None:
                source.update(_texts(ref, (field,), "source"))
        if ref.get("native_source") is not None:
            source["native_source"] = deepcopy(ref["native_source"])
        if ref.get("explanation_source") is not None:
            source["explanation_source"] = deepcopy(ref["explanation_source"])
        ident = source["id"]
        if ident in sources and sources[ident] != source:
            raise ValueError(f"Conflicting source reference: {ident}")
        sources[ident] = source
    return sources


def project(document: dict, source_refs: list[dict], previous: dict | None = None, *, titles=None) -> dict:
    """Project a complete authored landscape and resolve its cited sources.

    source_refs and previous.sources are program-owned references, never model
    output. Only cited references are returned, in prior-then-fresh order. The
    model's sources and other undeclared fields are ignored. A replacement must
    explicitly supply phases; omitted optional lists become empty lists.
    Invalid structure or unknown source IDs raise ValueError.
    Previous prose is not merged: corrections belong in the complete replacement.
    """
    result = _texts(document, ("summary", "focus"), "landscape")
    if "phases" not in document:
        raise ValueError("A complete landscape replacement must include phases")
    if previous and previous.get("phases") and not document["phases"]:
        raise ValueError("A complete landscape replacement cannot erase all research phases")
    sources = source_index(source_refs, previous)
    titles = phase_titles(previous) if titles is None else titles
    phase_ids, item_ids, cited = set(), set(), set()
    phases = []
    for index, raw_phase in enumerate(_array(document, "phases", "landscape")):
        path = f"phases[{index}]"
        phase = _texts(raw_phase, ("id", "kind", "status"), path)
        _unique_id(phase["id"], phase_ids, path)
        _choice(phase["kind"], PHASE_KINDS, f"{path}.kind")
        _choice(phase["status"], PHASE_STATUSES, f"{path}.status")
        phase.update(_texts({"title": raw_phase.get("title", titles[phase["kind"]]),
                             "summary": raw_phase.get("summary", "")}, ("title", "summary"), path))
        items = []
        for position, raw_item in enumerate(_array(raw_phase, "items", path)):
            item_path = f"{path}.items[{position}]"
            item = _texts(raw_item, ("id", "text", "status"), item_path)
            _unique_id(item["id"], item_ids, item_path)
            _choice(item["status"], ITEM_STATUSES, f"{item_path}.status")
            refs = _array(raw_item, "source_ids", item_path)
            if any(not isinstance(ref, str) for ref in refs):
                raise ValueError(f"{item_path}.source_ids must contain text IDs")
            unknown = set(refs) - sources.keys()
            if unknown:
                raise ValueError(f"{item_path} cites unknown source IDs: {', '.join(sorted(unknown))}")
            item["source_ids"] = list(dict.fromkeys(refs))
            cited.update(refs)
            items.append(item)
        phase["items"] = items
        phases.append(phase)
    next_items = _array(document, "next", "landscape")
    if any(not isinstance(item, str) for item in next_items):
        raise ValueError("landscape.next must contain text")
    return {**result, "phases": phases, "next": list(next_items),
            "sources": [source for ident, source in sources.items() if ident in cited]}


def parse(text: str, source_refs: list[dict], previous: dict | None = None, *, include_title=False,
          titles=None) -> dict:
    """Read JSON or a fenced JSON response; preserve authored phase/item IDs."""
    document = output_object(text)
    landscape = project(document, source_refs, previous, titles=titles)
    title = document.get("title")
    if include_title and isinstance(title, str) and title.strip():
        landscape["title"] = " ".join(title.split())
    return landscape
