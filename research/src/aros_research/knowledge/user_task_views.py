"""Task lists read small domain fields, not full library selections or Runs."""
import json

from ..storage.sql import json_int, json_text
from ._storage import scope_filter
from .user_config import UserKnowledgeConfig
from .control_state import HELD, user_state_sql


def page(knowledge, *, scope, before, limit, kind, status):
    db = knowledge.db
    where, values = scope_filter(db.dialect, "scope_json", scope, exact_scope=knowledge.exact_scope)
    for field, value in (("kind", kind), ("status", status)):
        if value is not None:
            selected_field = (f"CASE WHEN status<>'ready' AND {user_state_sql('knowledge_user_tasks')} IN ('paused','cancelled') "
                f"THEN {user_state_sql('knowledge_user_tasks')} ELSE status END") if field == "status" else field
            where += f" AND ({selected_field})=:{field}"
            values[field] = value
    if before is not None:
        where += " AND sequence<:before"
        values["before"] = before
    selected = {
        name: json_text(db.dialect, "request_json", name)
        for name in ("title", "topic", "query", "category", "question", "material_ref", "representation_ref")
    }
    selected.update(
        selection_phase=json_text(db.dialect, "request_json", "selection", "phase"),
        selected_count=json_int(db.dialect, "request_json", "selection", "selected_count"),
        selection_question=json_text(db.dialect, "request_json", "selection", "input", "question"),
        budget_group_id=json_text(db.dialect, "spec_json", "budget_group_id"),
        waiting_reason=json_text(db.dialect, "result_json", "waiting_reason"))
    columns = ",".join(f"{expression} AS {name}" for name, expression in selected.items())
    rows = db.execute(f"""SELECT sequence,operation_id,scope_json,kind,status,configuration_revision,
        error_json,created_at,updated_at,{columns},{user_state_sql('knowledge_user_tasks')} AS control_state
        FROM knowledge_user_tasks WHERE {where}
        ORDER BY sequence DESC LIMIT :limit""", {**values, "limit": limit + 1}).fetchall()
    items = []
    for row in rows[:limit]:
        control = row["control_state"]
        status = control if control in HELD and row["status"] != "ready" else row["status"]
        owner = json.loads(row["scope_json"])
        owner_scope = {key: owner[key] for key in ("user_id", "workspace_id")}
        request = {name: row[name] for name in ("title", "topic", "query", "category", "question") if row[name] is not None}
        for name in ("material_ref", "representation_ref"):
            if row[name] is not None:
                request[name] = json.loads(row[name])
        if row["kind"] == "map":
            request["selection"] = {"phase": row["selection_phase"] or "ready",
                "selected_count": row["selected_count"], "input": {"question": row["selection_question"]}}
        items.append({"operation_id": row["operation_id"], "kind": row["kind"], "scope": owner,
            "owner": {"kind": "user_knowledge", "scope": owner_scope,
                      "budget_group_id": row["budget_group_id"] or UserKnowledgeConfig._group_id(owner_scope)},
            "status": status, "waiting_reason": "user_" + control if control in HELD and status != "ready"
                else "model_not_configured" if row["status"] == "awaiting_model"
                else row["waiting_reason"], "configuration_revision": row["configuration_revision"],
            "request": request, "result": None,
            "error": json.loads(row["error_json"]) if row["error_json"] else None,
            "created_at": row["created_at"], "updated_at": row["updated_at"]})
    return {"items": items, "next_before": rows[limit - 1]["sequence"] if len(rows) > limit else None}
