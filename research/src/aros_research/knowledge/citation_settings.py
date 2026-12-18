"""Exact citation bindings stored in each document's versioned metadata."""
import re

from ._storage import encoded
from .document_profile import exact_ref


def normalize(value):
    if not isinstance(value, dict) or value.keys() - {"style", "locale", "bindings"}:
        raise ValueError("Document citations require style, optional locale and bindings")
    style, locale, bindings = value.get("style"), value.get("locale", "en-US"), value.get("bindings")
    if not isinstance(style, str) or not style.strip():
        raise ValueError("Document citation style must be a nonempty string")
    if not isinstance(locale, str) or not locale.strip():
        raise ValueError("Document citation locale must be a nonempty string")
    if not isinstance(bindings, list):
        raise ValueError("Document citation bindings must be a list")
    selected = {}
    for item in bindings:
        if not isinstance(item, dict) or set(item) != {"key", "ref"}:
            raise ValueError("Each document citation binding requires key and ref")
        key, ref = item["key"], item["ref"]
        if not isinstance(key, str) or not key or re.search(r"[\s\[\];,@]", key):
            raise ValueError("Document citation key must be nonempty and contain no whitespace or any of [];,@")
        if not exact_ref(ref):
            raise ValueError(f"Document citation {key!r} requires an exact origin/object_id/version_id reference")
        if key in selected and selected[key] != ref:
            raise ValueError(f"Document citation key {key!r} is bound to different exact references")
        selected[key] = dict(ref)
    return {"style": style, "locale": locale,
            "bindings": [{"key": key, "ref": ref} for key, ref in selected.items()]}


def read(metadata):
    return normalize(metadata.get("document_citations", {"style": "apa", "bindings": []}))


def incoming_metadata(request, base=None, *, metadata=None):
    """Apply citation input to metadata already prepared for other typed fields."""
    if metadata is None and "metadata" not in request and "citations" not in request:
        return None
    before = base or {}
    metadata = dict(metadata if metadata is not None else request.get("metadata", before))
    if "citations" in request:
        citations = normalize(request["citations"])
        if "document_citations" in metadata and "metadata" in request:
            supplied = normalize(metadata["document_citations"])
            if supplied != citations and supplied != read(before):
                raise ValueError("Supply one document citation setting through citations or metadata.document_citations")
        metadata["document_citations"] = citations
    elif "document_citations" in metadata:
        metadata["document_citations"] = normalize(metadata["document_citations"])
    elif "document_citations" in before:
        metadata["document_citations"] = before["document_citations"]
    return metadata


def authored_relations(existing):
    return [item for item in existing if not isinstance(item.get("conditions", {}).get("document_citation"), dict)]


def relations(citations, existing, *, universe, scope, reference_scope=None, retained=None):
    """Project bindings without resolving newer versions or adding provenance."""
    result = authored_relations(existing)
    # Only a saved document's unchanged bindings can survive without rereading their sources.
    previous = {}
    retained = retained or {"bindings": [], "relations": []}
    bindings = {encoded([item["key"], item["ref"]]) for item in retained["bindings"]}
    for relation in retained["relations"]:
        citation = relation.get("conditions", {}).get("document_citation")
        if relation["predicate"] == "references" and isinstance(citation, dict):
            key = encoded([citation.get("key"), relation["target"]])
            if key in bindings:
                previous[key] = relation
    for binding in citations["bindings"]:
        ref, key = binding["ref"], binding["key"]
        unchanged = previous.get(encoded([key, ref]))
        if unchanged is not None:
            result.append(unchanged)
            continue
        source_scope = reference_scope(ref) if reference_scope else scope
        if universe.read(ref, scope=source_scope, limit=1)["object"]["kind"] != "reference":
            raise ValueError(f"Document citation {key!r} must target a reference object at its exact version")
        result.append({"predicate": "references", "target": ref,
                       "conditions": {"document_citation": {"key": key}}})
    return result
