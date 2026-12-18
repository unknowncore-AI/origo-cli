"""Connect captured materials to the existing durable semantic reader."""
from copy import deepcopy
import json

from ._storage import identity, normalize_scope
from .delegation import run_policy
from .execution import semantic_owner


def owner_spec(parent, key, model_for):
    """A real caller supplies the model and allowance; a catalog has neither."""
    if not parent.get("budget_group_id") or not parent.get("model"):
        return None
    model, fallbacks = model_for(parent, "Knowledge")
    return {
        "run_id": "knowledge-auto:" + key, "scope": deepcopy(parent["scope"]),
        # This is an ownership template, not an admitted Run. Semantic stages
        # assign their own domain when created; retain the caller until then.
        "domain": deepcopy(parent["domain"]),
        "workspace_root": parent["workspace_root"], "working_directory": parent.get("working_directory", "."),
        "model": deepcopy(model), "fallback_models": deepcopy(fallbacks),
        "budget": deepcopy(parent.get("budget", {})), "budget_group_id": parent["budget_group_id"],
        **run_policy(parent, model),
        "messages": [], "tools": [], "external_tools": [],
        **({"write_scope": deepcopy(parent["write_scope"])} if "write_scope" in parent else {}),
        **({"execution_target": deepcopy(parent["execution_target"])} if "execution_target" in parent else {}),
    }


def operation(operation_id, ordinal):
    return f"{operation_id}:material-overview:{ordinal}"


def prepare(service, result):
    from .maintenance import KnowledgeMaintenance
    KnowledgeMaintenance(service).register(result["scope"])
    key = identity([normalize_scope(result["scope"]), result["operation_id"]])
    row = service.db.execute("SELECT interpretation_json,interpretation_ready,control_state FROM knowledge_acquisitions WHERE key=:key",
                             {"key": key}).fetchone()
    # Ready also means no semantic handoff was requested by the low-level
    # parser caller. A worker may have picked it up before parsing finished.
    if not row or row["interpretation_ready"] or row["control_state"] != "active":
        return
    spec = json.loads(row["interpretation_json"]) if row["interpretation_json"] else None
    reader = semantic_owner(service, spec) if spec is not None else None
    pending = service.db.execute("""SELECT ordinal,result_json FROM knowledge_acquisition_items
        WHERE task_key=:key AND done=1 AND interpretation_ready=0 ORDER BY ordinal LIMIT 50""", {"key": key}).fetchall()
    for saved in pending:
        if service.db.execute("SELECT control_state FROM knowledge_acquisitions WHERE key=:key", {"key": key}).fetchone()[0] != "active":
            return
        item = json.loads(saved["result_json"])
        material, parsed = item.get("material"), item.get("representation")
        collection = item.get("collection")
        collection_ref = (collection or {}).get("manifest_ref")
        if collection_ref is None and material and material.get("metadata", {}).get("collection"):
            collection_ref = material["ref"]
        if reader is None and material and (parsed or collection_ref):
            ident = operation(result["operation_id"], item["ordinal"])
            parsed_ref = parsed["ref"] if parsed else None
            if spec is not None:
                service.prepare_overview(collection_ref or material["ref"], parsed_ref, scope=spec["scope"],
                    operation_id=ident, spec=spec, request_context=None, parent_acquisition_key=key)
            else:
                from .user_tasks import UserKnowledgeTasks
                UserKnowledgeTasks(service).prepare(scope=result["scope"], operation_id=ident, kind="overview", parent_acquisition_key=key,
                    request={"material_ref": collection_ref or material["ref"], "representation_ref": parsed_ref,
                             **({"title": material["title"]} if material.get("title") else {})})
        if reader is None and material:
            from .organization import operation as organization_operation
            from .user_tasks import UserKnowledgeTasks
            execution_scope = spec["scope"] if spec is not None else result["scope"]
            UserKnowledgeTasks(service).prepare(scope=execution_scope,
                operation_id=organization_operation(result["operation_id"]), kind="organize", parent_acquisition_key=key,
                request={"acquisition_id": result["operation_id"], "acquisition_scope": result["scope"]})
        with service.db.transaction(write=True, owner=("knowledge-item", f"{key}:{item['ordinal']}")):
            service.db.execute("""UPDATE knowledge_acquisition_items SET interpretation_ready=1
                WHERE task_key=:key AND ordinal=:ordinal""", {"key": key, "ordinal": item["ordinal"]})
    # A semantic stage already owns its reading; this completes acquisition
    # handoff, not semantic publication. Otherwise all children are durable here.
    # Repeating prepare after a crash uses the same commands, never new calls.
    with service.db.transaction(write=True, owner=("knowledge-acquisition", key)):
        service.db.execute("""UPDATE knowledge_acquisitions SET interpretation_ready=1 WHERE key=:key
            AND result_json IS NOT NULL AND NOT EXISTS (SELECT 1 FROM knowledge_acquisition_items
                WHERE task_key=:key AND interpretation_ready=0)""", {"key": key})


def annotate(service, result, *, include_organization=True):
    key = identity([normalize_scope(result["scope"]), result["operation_id"]])
    row = service.db.execute("SELECT interpretation_json FROM knowledge_acquisitions WHERE key=:key", {"key": key}).fetchone()
    if not row:
        return result
    spec = json.loads(row["interpretation_json"]) if row["interpretation_json"] else None
    if spec is not None and semantic_owner(service, spec) is not None:
        return result
    execution_scope = spec["scope"] if spec is not None else result["scope"]
    result = deepcopy(result)
    for item in result["items"]:
        material = item.get("material") or {}
        if not material or not (item.get("representation") or item.get("collection") or material.get("metadata", {}).get("collection")):
            continue
        ident = operation(result["operation_id"], item["ordinal"])
        try:
            if row["interpretation_json"]:
                overview = service.get_overview(ident, scope=execution_scope)
            else:
                from .user_tasks import UserKnowledgeTasks
                overview = UserKnowledgeTasks(service).get(ident, scope=execution_scope)
        except KeyError:
            if not row["interpretation_json"]:
                continue
            overview = {"operation_id": ident, "scope": execution_scope, "status": "pending"}
        item["semantic_representation"] = overview
    if not include_organization:
        return result
    from .organization import operation as organization_operation
    from .user_tasks import UserKnowledgeTasks
    try:
        result["organization"] = UserKnowledgeTasks(service).get(
            organization_operation(result["operation_id"]), scope=execution_scope)
    except KeyError:
        pass
    return result
