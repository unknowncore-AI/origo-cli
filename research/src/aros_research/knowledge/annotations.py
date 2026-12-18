"""Versioned annotations on exact sources, without modifying their contents."""
import base64

from ._storage import identity, normalize_scope
from .client import UniverseConflict
from .structured import _parts


def _anchor(value):
    """Offsets/lengths are UTF-8 bytes; parsed page numbers are 1-based."""
    if not isinstance(value, dict) or value.keys() - {"pointer", "offset", "length", "quote", "page"}:
        raise ValueError("An annotation anchor accepts pointer, offset, length, quote and page")
    if "pointer" in value:
        _parts(value["pointer"])
    if "quote" in value and not isinstance(value["quote"], str):
        raise ValueError("An annotation quote must be text")
    for name in ("offset", "length", "page"):
        if name in value and (type(value[name]) is not int or value[name] < (1 if name == "page" else 0)):
            raise ValueError(f"Annotation {name} must be an integer >= {1 if name == 'page' else 0}")
    return dict(value)


def _view(record, text):
    annotation = record.get("metadata", {}).get("annotation")
    if record.get("kind") != "annotation" or not isinstance(annotation, dict) or "source_ref" not in annotation:
        raise ValueError("The selected object is not a knowledge annotation")
    return {"object": record, "text": text, "source_ref": annotation["source_ref"],
            **({"anchor": annotation["anchor"]} if "anchor" in annotation else {})}


class KnowledgeAnnotations:
    def __init__(self, knowledge, *, reference_scope=None):
        self.universe = knowledge.universe
        self.reference_scope = reference_scope

    def read(self, ref, *, scope):
        page = self.universe.read(ref, scope=scope)
        body = (base64.b64decode(page["data_base64"], validate=True) if page["next_offset"] is None
                else self.universe.read_bytes(ref, scope=scope))
        return _view(page["object"], body.decode("utf-8"))

    def list(self, ref, *, scope, cursor=None, limit=20):
        """Page incoming annotations; follow next_cursor even after an empty page."""
        source_scope = self.reference_scope(ref) if self.reference_scope else scope
        source_options = {"reference_scope": source_scope} if normalize_scope(source_scope) != normalize_scope(scope) else {}
        page = self.universe.related(ref, scope=scope, direction="in", predicate="annotates",
                                     cursor=cursor, limit=limit, **source_options)
        refs = list({tuple(item["subject"].items()): item["subject"] for item in page["items"]}.values())
        # Incoming relations retain old revisions; select their current subjects
        # at the same cursor cut instead of listing the library or mixing versions.
        records = self.universe.select(refs, scope=scope, through=page["source_cut"],
                                       kind="annotation")["items"] if refs else []
        bodies = self.universe.read_bytes_many([record["ref"] for record in records], scope=scope)
        return {"items": [_view(record, body.decode("utf-8")) for record, body in zip(records, bodies)],
                "next_cursor": page["next_cursor"]}

    def save(self, *, scope, command_id, source_ref, text, anchor=None, title=None, base_ref=None):
        """Save a new annotation or revise base_ref; an empty anchor clears it.

        Omitted title/anchor retain the prior values. An explicitly changed
        source_ref does not inherit the old anchor or relocate it automatically.
        """
        if not isinstance(command_id, str) or not command_id.strip() or not isinstance(text, str):
            raise ValueError("Annotation saving requires a command_id and text")
        scope = normalize_scope(scope)
        source_scope = self.reference_scope(source_ref) if self.reference_scope else scope
        source = self.universe.read(source_ref, scope=source_scope, limit=1)["object"]
        source_ref = source["ref"]
        base = self.read(base_ref, scope=scope) if base_ref is not None else None
        if base and normalize_scope(base["object"]["scope"]) != scope:
            raise ValueError("Revise an annotation in its existing owner scope")
        if title is None:
            title = base["object"]["title"] if base else "Annotation: " + source["title"]
        if not isinstance(title, str) or not title.strip():
            raise ValueError("An annotation title must not be empty")
        if anchor is None and base and base["source_ref"] == source_ref:
            anchor = base.get("anchor")
        if anchor is not None:
            anchor = _anchor(anchor)
        metadata = dict(base["object"]["metadata"]) if base else {}
        metadata["annotation"] = {"source_ref": source_ref, **({"anchor": anchor} if anchor else {})}
        publication_id = "knowledge-annotation:" + identity([scope, command_id])
        receipt = self.universe.publication_receipt(publication_id, scope=scope)
        if receipt is not None:
            saved = self.read(receipt["ref"], scope=scope)
            predecessor_matches = (receipt["revision"] == 1 if base is None else
                receipt["revision"] == base["object"]["revision"] + 1 and all(
                    receipt["ref"][key] == base_ref[key] for key in ("origin", "object_id")))
            if (not predecessor_matches or receipt["title"] != title or receipt["metadata"] != metadata
                    or saved["text"] != text):
                raise UniverseConflict("conflict", "This annotation command already contains a different edit")
            return saved
        record = self.universe.publish(command_id=publication_id, scope=scope, kind="annotation",
            title=title, text=text, media_type="text/markdown; charset=utf-8", metadata=metadata,
            sources=[source_ref], relations=[{"predicate": "annotates", "target": source_ref}],
            object_id=base_ref["object_id"] if base_ref is not None else None,
            expected_version=base_ref["version_id"] if base_ref is not None else None)
        return _view(record, text)
