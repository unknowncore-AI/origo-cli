"""Original-message search across a user's Sessions, without loading snapshots."""
from __future__ import annotations

from .lifecycle import listing_condition as life_condition
from .organization import scope_parts, text
from .session_metadata import LIST_JOIN, TITLE_SQL, listing_condition
from .storage.sql import json_text
from .views import _conversation_text, decode


def search(service, *, scope, query, session_id=None, project_filter="all", archive="all",
           life="active", limit=50, cursor=None):
    user_id, workspace_id = scope_parts(scope)
    text(query, "query")
    if not 1 <= limit <= 1000:
        raise ValueError("limit must be between 1 and 1000")
    if project_filter not in ("all", "unassigned"):
        raise ValueError("project_filter must be all or unassigned")
    if project_filter == "unassigned" and scope.get("project_id"):
        raise ValueError("project_filter=unassigned cannot select a project_id")
    dialect = service.db.dialect
    conditions = [listing_condition(archive), life_condition("session", life)]
    params = {"query": query, "limit": limit + 1, "user_id": user_id, "workspace_id": workspace_id}
    for key in ("user_id", "workspace_id"):
        conditions.append(f"{json_text(dialect, 's.scope', key)}=:{key}")
    project = json_text(dialect, "s.scope", "project_id")
    if project_filter == "unassigned":
        conditions.append(f"{project} IS NULL")
    elif scope.get("project_id") is not None:
        conditions.append(f"{project}=:project_id")
        params["project_id"] = text(scope["project_id"], "project_id")
    if session_id is not None:
        conditions.append("m.session_id=:session_id")
        params["session_id"] = text(session_id, "session_id")
    if cursor is not None:
        if not isinstance(cursor, str) or not cursor.isascii() or not cursor.isdecimal():
            raise ValueError("cursor must be a message sequence number")
        conditions.append("m.seq<:cursor")
        params["cursor"] = int(cursor)
    readable = _conversation_text(dialect)
    contains = "strpos" if dialect == "postgresql" else "instr"
    # Filter and bound matches before projecting excerpts; no full bodies leave SQL.
    rows = service.db.execute(f"""SELECT message_id,seq,session_id,session_title,scope,actor,kind,created_at,
        substr(readable,CASE WHEN match_position>120 THEN match_position-120 ELSE 1 END,480) AS excerpt
        FROM (SELECT m.id AS message_id,m.seq,m.session_id,{TITLE_SQL} AS session_title,
            s.scope,m.actor,m.kind,m.created_at,{readable} AS readable,
            {contains}({readable},:query) AS match_position
            FROM research_messages m JOIN research_sessions s ON s.id=m.session_id {LIST_JOIN}
            WHERE {' AND '.join(conditions)} AND {contains}({readable},:query)>0
            ORDER BY m.seq DESC LIMIT :limit) matches
        ORDER BY seq DESC""", params).fetchall()
    items = [decode(row, "scope") for row in rows[:limit]]
    return {"items": items,
            "next_cursor": str(items[-1]["seq"]) if len(rows) > limit else None}
