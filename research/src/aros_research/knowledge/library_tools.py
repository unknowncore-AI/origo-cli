"""Short Knowledge actions for organization and source annotations."""


ACTIONS = {"library", "organize", "annotations", "annotate"}
REF = {"type": "object", "properties": {name: {"type": "string"} for name in
       ("origin", "object_id", "version_id")},
       "required": ["origin", "object_id", "version_id"], "additionalProperties": False}
FILTER = {"type": "object", "properties": {
    "state": {"type": "string", "enum": ["active", "archived", "trashed", "all"]},
    "favorite": {"type": "boolean"}, "labels": {"type": "array", "items": {"type": "string"}},
    "collection_ref": REF, "include_descendants": {"type": "boolean"}},
    "additionalProperties": False}
PROPERTIES = {
    "filter": {**FILTER, "description": "For library, find and query: select status, favorites, classification labels or collection membership. include_descendants includes child collections."},
    "state": {"type": "string", "enum": ["active", "archived", "trashed"],
              "description": "For organize: archive, move to trash, or restore as active. Source versions remain readable."},
    "favorite": {"type": "boolean"},
    "labels": {"type": "array", "items": {"type": "string"},
               "description": "For organize: replace all classification labels before add/remove intents; [] clears them. Use add_labels/remove_labels for incremental changes."},
    "add_labels": {"type": "array", "items": {"type": "string"},
                   "description": "For organize: add labels to the current set without replacing other labels or reading a revision. Additions win if also in remove_labels."},
    "remove_labels": {"type": "array", "items": {"type": "string"},
                      "description": "For organize: remove only these labels from the current set; absent labels have no effect."},
    "expected_revision": {"type": "integer", "minimum": 0,
                          "description": "For organize: optional library.revision condition, useful for full replacement. Omit for independent add_labels/remove_labels intents."},
    "source_ref": {**REF, "description": "For annotate: exact original or parsed version being commented on."},
    "anchor": {"type": "object", "properties": {
        "pointer": {"type": "string"}, "offset": {"type": "integer", "minimum": 0},
        "length": {"type": "integer", "minimum": 0}, "quote": {"type": "string"},
        "page": {"type": "integer", "minimum": 1}}, "additionalProperties": False,
        "description": "For annotate: original quote/location. Offsets and lengths are UTF-8 bytes in the source or selected JSON string; page is one-based. Omit unknown positions."},
}


def handle(knowledge, arguments, *, scope, command_id, reference_scope=None):
    action = arguments["action"]
    required = {"organize": {"ref"}, "annotations": {"ref"}, "annotate": {"source_ref", "text"}}.get(action, set())
    missing = required - arguments.keys()
    if missing:
        detail = (" Put the comment in text; working_text is a file-conflict precondition for document save."
                  if action == "annotate" else " Copy the exact ref returned for the source.")
        raise ValueError(f"knowledge {action} requires {', '.join(sorted(required))}; missing: {', '.join(sorted(missing))}." + detail)
    if action in {"library", "organize"}:
        from .library import KnowledgeLibrary
        owner = KnowledgeLibrary(knowledge)
        if action == "organize":
            return owner.update(arguments["ref"], scope=scope, command_id=command_id,
                **{key: arguments[key] for key in
                   ("state", "favorite", "labels", "add_labels", "remove_labels", "expected_revision")
                   if key in arguments})
        if "ref" in arguments:
            return owner.read(arguments["ref"], scope=scope)
        return owner.list(scope=scope, **{key: arguments[key] for key in
            ("query", "kind", "category", "cursor", "limit", "filter") if key in arguments})
    from .annotations import KnowledgeAnnotations
    owner = KnowledgeAnnotations(knowledge, reference_scope=reference_scope)
    if action == "annotations":
        return owner.list(arguments["ref"], scope=scope,
            **{key: arguments[key] for key in ("cursor", "limit") if key in arguments})
    return owner.save(scope=scope, command_id=command_id,
        **{key: arguments[key] for key in ("source_ref", "text", "anchor", "title", "base_ref")
           if key in arguments})
