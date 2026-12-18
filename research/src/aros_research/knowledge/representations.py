"""Resolve saved HTML body text independently of model interpretations."""
from ._storage import encoded


def annotate(knowledge, page, *, scope):
    originals = {encoded(item["ref"]): item for item in page["items"]
                 if item.get("kind") == "material" and not item.get("representation_ref")
                 and item.get("media_type", "").split(";", 1)[0].strip().lower()
                 in {"text/html", "application/xhtml+xml"}}
    if not originals:
        return page
    pages = knowledge.universe.related_many([item["ref"] for item in originals.values()],
        scope=scope, direction="in", predicate="derived_from", limit=8, through=page.get("source_cut"))
    candidates = {}
    for relations in pages["items"]:
        if relations["next_cursor"] is not None:
            continue
        candidates[encoded(relations["ref"])] = {
            encoded(edge["subject"]): edge["subject"] for edge in relations["items"]
            if edge["predicate"] == "derived_from" and edge["target"] == relations["ref"]}
    refs = {key: ref for choices in candidates.values() for key, ref in choices.items()}
    parsed = {}
    references = list(refs.values())
    for start in range(0, len(references), 100):
        selected = knowledge.universe.select(references[start:start + 100], scope=scope,
            through=pages["source_cut"], include_history=True, kind="representation")
        parsed.update((encoded(item["ref"]), item) for item in selected["items"])
    bodies = {}
    for key, choices in candidates.items():
        usable = []
        for candidate in choices:
            item = parsed.get(candidate)
            if item is None or item["scope"] != originals[key]["scope"]:
                continue
            media = item["media_type"].split(";", 1)[0].strip().lower()
            beginning = item
            for field in ("metadata", "parsing", "coverage", "source_range", "start"):
                beginning = beginning.get(field) if isinstance(beginning, dict) else None
            at_start = beginning is None or isinstance(beginning, dict) and not any(beginning.values())
            if media in {"text/plain", "text/markdown"} and item["size_bytes"] > 0 and at_start:
                usable.append(item["ref"])
        if len(usable) == 1:
            bodies[key] = usable[0]
    return {**page, "items": [{**item, "representation_ref": bodies[encoded(item["ref"])]}
            if encoded(item["ref"]) in bodies else item for item in page["items"]]}
