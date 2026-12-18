"""Resolve human work controls at the existing task or import owner."""
import json

from ..storage.sql import json_text

HELD = {"paused", "cancelled"}


def acquisition_state_sql(alias="a"):
    pending = pending_control_sql("'knowledge-acquisition:' || " + alias + ".key")
    return f"CASE WHEN {alias}.control_state='active' AND {pending} THEN 'control_pending' ELSE {alias}.control_state END"


def user_state_sql(alias="u"):
    return f"""CASE WHEN {alias}.parent_acquisition_key IS NOT NULL THEN
        COALESCE((SELECT {acquisition_state_sql()} FROM knowledge_acquisitions a
            WHERE a.key={alias}.parent_acquisition_key),'active')
        WHEN {alias}.status IN ('paused','cancelled') THEN {alias}.status
        WHEN {pending_control_sql("'knowledge-user-task:' || " + alias + '.key')} THEN 'control_pending'
        ELSE 'active' END"""


def user_matches(dialect, alias="t", user="u"):
    domain = json_text(dialect, alias + ".request_json", "spec", "domain", "id")
    prefix = "'user-knowledge:'"
    direct_key = f"""CASE WHEN substr({alias}.operation_id,1,length({prefix}))={prefix}
        THEN substr({alias}.operation_id,length({prefix})+1) END"""
    inherited_operation = f"""CASE WHEN substr({domain},1,length({prefix}))={prefix}
        THEN substr({domain},length({prefix})+1) END"""
    return f"""{user}.scope_json={alias}.scope_json AND
        ({user}.key={direct_key} OR
         ({user}.operation_id={inherited_operation} AND NOT EXISTS (
             SELECT 1 FROM knowledge_user_tasks direct_owner
             WHERE direct_owner.key={direct_key} AND direct_owner.scope_json={alias}.scope_json)))"""


def reading_state_sql(dialect, kind, alias="t"):
    inherited = f"(SELECT {user_state_sql()} FROM knowledge_user_tasks u WHERE {user_matches(dialect, alias)} LIMIT 1)"
    if kind == "overview":
        return f"""COALESCE((SELECT {acquisition_state_sql()} FROM knowledge_acquisitions a
            WHERE a.key={alias}.parent_acquisition_key),{inherited},'active')"""
    return f"COALESCE({inherited},'active')"


def reading_state(knowledge, kind, key):
    table = "knowledge_overviews" if kind == "overview" else "knowledge_syntheses"
    row = knowledge.db.execute(f"SELECT {reading_state_sql(knowledge.db.dialect, kind)} FROM {table} t WHERE t.key=:key",
                               {"key": key}).fetchone()
    return row[0] if row else "active"


def user_state(knowledge, row):
    saved = knowledge.db.execute(f"SELECT {user_state_sql()} FROM knowledge_user_tasks u WHERE u.key=:key",
                                  {"key": row["key"]}).fetchone()
    return saved[0] if saved else "active"


def parent(knowledge, row):
    if row["parent_acquisition_key"] is None:
        return None
    saved = knowledge.db.execute("SELECT operation_id,scope_json FROM knowledge_acquisitions WHERE key=:key",
                                  {"key": row["parent_acquisition_key"]}).fetchone()
    if saved is None:
        raise KeyError(row["parent_acquisition_key"])
    return saved["operation_id"], json.loads(saved["scope_json"])


def pending_control_sql(owner):
    return f"EXISTS(SELECT 1 FROM auxiliary_commands c WHERE c.owner={owner} AND c.delivered=0 AND c.operation='work_control')"
