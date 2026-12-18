"""HTTP adapters for the shared bibliography and Markdown document owners."""
from .api import ApiError


SECTIONS = {"bibliography", "vault", "vaults"}


def dispatch(knowledge, method, parts, query, payload, command_id, scope, *, application):
    if parts == ["knowledge", "bibliography", "zotero"] and method == "GET":
        from .knowledge.bibliography import KnowledgeBibliography
        return KnowledgeBibliography(knowledge).list_zotero(scope=scope,
            cursor=query.get("cursor", [None])[0], limit=int(query.get("limit", ["50"])[0]))
    if parts[:2] == ["knowledge", "bibliography"] and len(parts) == 3 and method == "POST":
        from .knowledge.bibliography import KnowledgeBibliography
        bibliography = KnowledgeBibliography(knowledge)
        action = parts[2]
        if action in {"read", "render", "export"}:
            from .knowledge.activity_access import reference_scope_for_human
            request = dict(payload)
            reference_scope = reference_scope_for_human(application, knowledge, scope, request.pop("session_id", None))
            if action == "read":
                return bibliography.read(scope=reference_scope(request["ref"]) if reference_scope else scope, **request)
            if action == "export":
                return bibliography.export(scope=scope, reference_scope=reference_scope, **request)
            return bibliography.render(scope, request, reference_scope=reference_scope)
        if action == "save":
            return bibliography.save(scope=scope, command_id=command_id, **payload)
        if action == "import":
            return bibliography.import_records(scope=scope, command_id=command_id, **payload)
        if action == "zotero":
            reference = payload.get("credential_ref")
            if reference is None:
                saved = bibliography.zotero_connection(scope=scope, library_type=payload["library_type"],
                    library_id=payload["library_id"], collection_key=payload.get("collection_key"))
                reference = (saved or {}).get("credential_ref")
            if "api_key" in payload or "client" in payload:
                raise ValueError("Use the saved Zotero connection")
            key = None
            if reference:
                if knowledge.gateway is None:
                    raise ValueError("The credential service is not connected")
                key = knowledge.gateway.stored_credential(reference)
                if not key:
                    raise ValueError("The selected Zotero connection has no saved key")
            return bibliography.sync_zotero(scope=scope, command_id=command_id, api_key=key, **payload)
    if parts == ["knowledge", "vaults"] and method == "GET":
        from .knowledge.vault import KnowledgeVaults
        return KnowledgeVaults(knowledge).list(scope=scope,
            cursor=query.get("cursor", [None])[0], limit=int(query.get("limit", ["50"])[0]))
    if len(parts) == 5 and parts[:3] == ["knowledge", "vault", "transfers"] and parts[4] == "results" and method == "GET":
        from .knowledge.vault import KnowledgeVaults
        return KnowledgeVaults(knowledge).results(scope=scope, command_id=parts[3],
            cursor=query.get("cursor", [None])[0], limit=int(query.get("limit", ["50"])[0]),
            errors_only=query.get("errors_only", ["false"])[0] == "true")
    if parts[:2] == ["knowledge", "vault"] and len(parts) == 3 and method == "POST":
        from .knowledge.vault import KnowledgeVaults
        vaults = KnowledgeVaults(knowledge)
        if parts[2] == "import":
            return vaults.import_directory(scope=scope, command_id=command_id, **payload)
        if parts[2] == "export":
            return vaults.export(scope=scope, command_id=command_id, **payload)
    raise ApiError(404, "not_found", "No such knowledge library endpoint")
