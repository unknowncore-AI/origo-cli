"""Read the latest available Step accounts in one database snapshot."""
from .core.store import now
from .session_metadata import LIST_JOIN, TITLE_SQL
from .step_explanations import _language
from .storage.sql import json_text


def read(service, session_id, *, language="auto"):
    language = _language(language)
    snapshot = json_text(service.db.dialect, "retained.payload", "step", "checkpoint", "workspace_snapshot", "snapshot_id")
    snapshot_root = json_text(service.db.dialect, "retained.payload", "step", "checkpoint", "workspace_snapshot", "relative_path")
    capture_root = json_text(service.db.dialect, "retained.payload", "step", "checkpoint", "workspace_capture", "relative_path")
    rows = service.store.all(f"""WITH owners AS (
        SELECT NULL AS step_id,0 AS ordinal,'initial' AS status
        UNION ALL SELECT id,ordinal,status FROM research_steps WHERE session_id=:session
    ), sources AS (
        SELECT s.version,s.step_id,s.source_event,s.created_at,
            ROW_NUMBER() OVER(PARTITION BY s.step_id ORDER BY s.source_event DESC,s.created_at DESC,s.version DESC) AS position
        FROM research_step_explanation_sources s WHERE s.session_id=:session
    ), accounts AS (
        SELECT j.id,j.step_id,j.language,j.source_version,
            ROW_NUMBER() OVER(PARTITION BY j.step_id ORDER BY
                CASE WHEN j.language=:language THEN 0 WHEN j.language LIKE :family THEN 1
                     WHEN j.language='auto' THEN 2 ELSE 3 END,
                s.source_event DESC,s.created_at DESC,j.created_at DESC,j.id DESC) AS position
        FROM research_step_explanation_jobs j JOIN sources s ON s.version=j.source_version
        WHERE j.session_id=:session AND j.state='available'
    ) SELECT {TITLE_SQL} AS title,g.goal,s.original_goal,owners.*,
        accounts.language,body.text,accounts.source_version,{snapshot} AS workspace_snapshot_id,
        {snapshot_root} AS workspace_snapshot_root,{capture_root} AS workspace_capture_root,
        current_source.version AS current_source_version
        FROM owners CROSS JOIN research_sessions s
        JOIN research_goals g ON g.session_id=s.id AND g.revision=s.goal_revision
        {LIST_JOIN}
        LEFT JOIN accounts ON COALESCE(accounts.step_id,'')=COALESCE(owners.step_id,'') AND accounts.position=1
        LEFT JOIN research_step_explanation_jobs body ON body.id=accounts.id
        LEFT JOIN research_step_explanation_sources retained ON retained.version=accounts.source_version
        LEFT JOIN sources current_source ON COALESCE(current_source.step_id,'')=COALESCE(owners.step_id,'')
            AND current_source.position=1
        WHERE s.id=:session ORDER BY owners.ordinal""",
        {"session": session_id, "language": language, "family": language.split("-", 1)[0] + "-%"})
    if not rows:
        raise KeyError(session_id)
    return {"session_id": session_id, "title": rows[0]["title"], "goal": rows[0]["goal"],
            "original_goal": rows[0]["original_goal"], "exported_at": now(),
            "steps": [{"step_id": row["step_id"], "ordinal": row["ordinal"], "status": row["status"],
                       "language": row["language"], "text": row["text"] or "",
                       "source_version": row["source_version"],
                       "current": row["source_version"] is not None and row["source_version"] == row["current_source_version"],
                       "workspace_snapshot_id": row["workspace_snapshot_id"],
                       "workspace_snapshot_root": row["workspace_snapshot_root"],
                       **({"workspace_capture_root": row["workspace_capture_root"]} if row["workspace_capture_root"] else {})}
                      for row in rows]}
