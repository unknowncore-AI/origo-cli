"""Whole-document citation formatting over exact, retained reference versions."""
from copy import deepcopy

from . import citation_markdown, citation_settings
from ._storage import encoded


def styles(universe):
    return universe.request({"op": "citation_styles"})


def render(knowledge, scope, request, *, reference_scope=None):
    if request.keys() - {"document_ref", "text", "citations"}:
        raise ValueError("Citation rendering accepts document_ref, text and citations")
    document_scope = (reference_scope(request["document_ref"])
                      if reference_scope and request.get("document_ref") is not None else scope)
    document = (knowledge.documents().read(request["document_ref"], scope=document_scope)
                if request.get("document_ref") is not None else {})
    text = request.get("text", document.get("text"))
    if not isinstance(text, str):
        raise ValueError("Supply a saved document_ref or the complete Markdown draft as text")
    settings = citation_settings.normalize(request.get("citations", document.get("citations",
        {"style": "apa", "bindings": []})))
    bindings = {item["key"]: item["ref"] for item in settings["bindings"]}
    markers, unresolved, selected = [], {}, {}
    for marker in citation_markdown.citations(text):
        missing = [item["key"] for item in marker.items if item["key"] not in bindings]
        if missing:
            unresolved.update(dict.fromkeys(missing))
            continue
        markers.append(marker)
        for item in marker.items:
            key, ref = item["key"], bindings[item["key"]]
            identity = encoded(ref)
            if identity not in selected:
                selected[identity] = {"id": f"r{len(selected) + 1}", "key": key, "ref": ref}

    # An authored note participates where it is first called, not where its
    # definition happens to be stored in the Markdown file.
    notes = citation_markdown.plan_footnotes(text, markers)
    markers = notes.citations

    # Read only the cited exact versions, in batches; no global key lookup or latest-version substitution.
    from .bibliography import KnowledgeBibliography
    references = list(selected.values())
    records = KnowledgeBibliography(knowledge).read_many([item["ref"] for item in references],
        scope=scope, reference_scope=reference_scope)
    items = []
    for selection, record in zip(references, records):
        csl = deepcopy(record["csl"])
        csl["id"] = selection["id"]
        items.append(csl)
    clusters = [[{"id": selected[encoded(bindings[item["key"]])]["id"],
                   **{field: item[field] for field in ("label", "locator") if field in item}}
                 for item in marker.items] for marker in markers]
    result = knowledge.universe.request({"op": "citation_render", "style": settings["style"],
        "locale": settings["locale"], "items": items, "citations": clusters,
        "note_numbers": notes.note_numbers})
    entries = {item["id"]: item for item in references}
    bibliography = [{"key": entries[item["id"]]["key"], "ref": entries[item["id"]]["ref"],
                     "text": item["text"]} for item in result["bibliography"]]
    citations = [{"source": marker.source, "text": rendered,
                  "refs": [bindings[item["key"]] for item in marker.items]}
                 for marker, rendered in zip(markers, result["citations"])]
    # The surrounding document is Markdown; formatter output is literal text, not new markup.
    if result["citation_format"] == "note":
        formatted = citation_markdown.replace_footnotes(text, notes, result["citations"])
    else:
        replacements = ((marker, citation_markdown.literal(rendered))
                        for marker, rendered in zip(markers, result["citations"]))
        formatted = citation_markdown.replace(text, sorted(replacements, key=lambda item: item[0].start))
    return {"style": settings["style"], "locale": settings["locale"],
            "text": formatted, "citations": citations,
            "bibliography": bibliography, "unresolved_keys": list(unresolved)}
