"""Human knowledge organization and annotations share the Agent's owners."""
from .api import ApiError


SECTIONS = {"library", "annotations"}


def dispatch(knowledge, method, parts, payload, command_id, scope, *, application):
    if method == "POST" and len(parts) == 4 and parts[1:3] == ["library", "collections"]:
        from .knowledge.library_collections import KnowledgeLibraryCollections
        owner = KnowledgeLibraryCollections(knowledge)
        action = parts[3]
        if action == "read":
            return owner.read(scope=scope, **payload)
        if action == "list":
            return owner.list(scope=scope, **payload)
        if action == "save":
            return owner.save(scope=scope, command_id=command_id, **payload)
        if action == "member":
            return owner.member(scope=scope, command_id=command_id, **payload)
    if method != "POST" or len(parts) != 3:
        raise ApiError(404, "not_found", "No such knowledge content operation")
    section, action = parts[1:]
    if section == "library":
        from .knowledge.library import KnowledgeLibrary
        owner = KnowledgeLibrary(knowledge)
        if action == "list":
            return owner.list(scope=scope, **payload)
        if action == "read":
            return owner.read(scope=scope, **payload)
        if action == "update":
            return owner.update(scope=scope, command_id=command_id, **payload)
    if section == "annotations":
        from .knowledge.annotations import KnowledgeAnnotations
        reference_scope = None
        if action in {"list", "save"}:
            from .knowledge.activity_access import reference_scope_for_human
            payload = dict(payload)
            reference_scope = reference_scope_for_human(application, knowledge, scope, payload.pop("session_id", None))
        owner = KnowledgeAnnotations(knowledge, reference_scope=reference_scope)
        if action == "list":
            return owner.list(scope=scope, **payload)
        if action == "read":
            return owner.read(scope=scope, **payload)
        if action == "save":
            return owner.save(scope=scope, command_id=command_id, **payload)
    raise ApiError(404, "not_found", "No such knowledge content operation")
