from .lifecycle import listing_condition
from .storage.sql import json_array_length, json_text


def research_statistics(service, user_id=None):
    fields = json_text(service.db.dialect, "s.scope", "user_id")
    session_filter = listing_condition("session")
    project_filter = listing_condition("project", identifier="p.id")
    if user_id is not None:
        session_filter += f" AND {fields}=:user"
        project_filter += " AND p.user_id=:user"
    inherited = json_array_length(service.db.dialect, "h.payload", "steps")
    row = service.store.one(f"""WITH sessions AS (
        SELECT s.id FROM research_sessions s WHERE {session_filter}
    ) SELECT
        (SELECT COUNT(*) FROM research_projects p WHERE {project_filter}) AS projects,
        (SELECT COUNT(*) FROM sessions) AS sessions,
        (SELECT COUNT(*) FROM research_steps t JOIN sessions s ON s.id=t.session_id) AS steps,
        (SELECT COALESCE(SUM({inherited}),0) FROM research_inherited_context h
         JOIN sessions s ON s.id=h.session_id) AS inherited_steps""",
        {"user": user_id} if user_id is not None else {})
    return {key: int(value) for key, value in row.items()}
