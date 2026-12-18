"""One collection action uses the same library owner as human organization."""
from .library_tools import REF


ACTIONS = {"collection"}
PROPERTIES = {
    "collection_action": {"type": "string", "enum": ["list", "read", "save", "member"],
        "description": "For collection: list roots/children or containing collections, read a ref, save a collection, or set one membership. Defaults to list."},
    "collection_ref": {**REF, "description": "For collection member: destination collection."},
    "member_ref": {**REF, "description": "For collection member: source to add/remove; parsed refs select their original. For list: show only collections already containing this source."},
    "parent_ref": {"anyOf": [REF, {"type": "null"}],
        "description": "For collection save: exact parent ref or null for a root. For list: page this collection's children; omit for roots."},
    "description": {"type": "string", "description": "For collection save: the complete collection description."},
    "present": {"type": "boolean", "description": "For collection member: true adds, false removes; source content is unchanged."},
}


def handle(knowledge, arguments, *, scope, command_id):
    from .library_collections import KnowledgeLibraryCollections
    owner = KnowledgeLibraryCollections(knowledge)
    operation = arguments.get("collection_action", "list")
    required = {"read": {"ref"}, "save": {"title", "description", "parent_ref"},
                "member": {"collection_ref", "member_ref", "present"}}.get(operation, set())
    missing = required - arguments.keys()
    if missing:
        detail = (" Put the collection description in description, not working_text. Set parent_ref=null for a root, "
                  "or use the parent's exact ref; include base_ref when editing." if operation == "save" else "")
        raise ValueError(f"knowledge collection {operation} requires {', '.join(sorted(required))}; missing: {', '.join(sorted(missing))}." + detail)
    if operation == "read":
        return owner.read(arguments["ref"], scope=scope)
    if operation == "list":
        return owner.list(scope=scope, library_filter=arguments.get("filter"),
            **{key: arguments[key] for key in ("parent_ref", "member_ref", "cursor", "limit") if key in arguments})
    if operation == "save":
        return owner.save(scope=scope, command_id=command_id,
            title=arguments["title"], description=arguments["description"], parent_ref=arguments["parent_ref"],
            **{key: arguments[key] for key in ("base_ref",) if key in arguments})
    if operation == "member":
        return owner.member(scope=scope, command_id=command_id,
            collection_ref=arguments["collection_ref"], member_ref=arguments["member_ref"], present=arguments["present"],
            **{key: arguments[key] for key in ("expected_revision",) if key in arguments})
    raise ValueError("collection_action must be list, read, save or member")
