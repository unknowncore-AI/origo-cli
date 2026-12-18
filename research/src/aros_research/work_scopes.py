"""Read admission owners without loading task inputs, outputs, or histories."""
from __future__ import annotations

import json
from collections import defaultdict

from .storage.sql import json_text

SESSION_WORK = {
    "session", "control", "memory", "dialogue_capture", "spirit_memory_admit",
    "spirit_memory_files", "history_capture", "history_admit", "history_files", "progress_admit",
}
RUN_WORK = {"main_tools", "support_tools", "run_statistics"}
RELATED_WORK = {
    "context": ("research_context_requests", "id"),
    "copilot": ("research_observer_copilot_messages", "id"),
    "progress_job": ("research_progress_jobs", "id"),
    "spirit_memory": ("research_spirit_memory_jobs", "id"),
    "trace_export": ("research_outbox", "command_id"),
    "explanation": ("research_step_explanation_jobs", "id"),
}
RESEARCH_WORK = SESSION_WORK | RUN_WORK | RELATED_WORK.keys() | {
    "explanation", "purge", "group_control", "notification_projection", "notification_delivery",
}


def read_scopes(db, items, *, source, identity, scope):
    """One bounded query per batch, including when several work kinds share an owner."""
    by_id = defaultdict(list)
    for key, ident in items:
        by_id[ident].append(key)
    result = {}
    identities = list(by_id)
    for offset in range(0, len(identities), 256):
        values = {f"id{i}": ident for i, ident in enumerate(identities[offset:offset + 256])}
        selected = ",".join(":" + name for name in values)
        rows = db.execute(f"SELECT {identity} AS id,{scope} AS scope FROM {source} "
                          f"WHERE {identity} IN ({selected})", values).fetchall()
        for row in rows:
            if row["scope"] is not None:
                owner = json.loads(row["scope"])
                result.update((key, owner) for key in by_id[row["id"]])
    return result


def research_scopes(service, items):
    if not items:
        return {}
    db = service.db
    grouped = defaultdict(list)
    scopes = {}
    for key in items:
        kind, ident = key
        if kind in SESSION_WORK:
            grouped["sessions"].append((key, ident))
        elif kind in RUN_WORK:
            grouped["runs"].append((key, ident))
        elif kind == "explanation":
            request = json.loads(ident)
            owner = ("explanation", request["job_id"]) if request.get("job_id") else ("sessions", request["session_id"])
            grouped[owner[0]].append((key, owner[1]))
        elif kind == "notification_projection":
            scopes[key] = {"user_id": ident}
        else:
            grouped[kind].append((key, ident))
    native = json_text(db.dialect, "r.control_data", "spec", "scope")
    queries = {
        "sessions": ("research_sessions s", "s.id", "s.scope"),
        "runs": ("research_runs r JOIN research_sessions s ON s.id=r.session_id", "r.id",
                 f"COALESCE({native},s.scope)"),
        "purge": ("research_purges p", "p.command_id", "p.scope"),
    }
    for kind, (table, identity) in RELATED_WORK.items():
        observer = kind in {"copilot", "progress_job"}
        run_table = "research_observer_runs" if observer else "research_runs"
        run_id = "run_id" if observer else "id"
        frozen = json_text(db.dialect, "r.spec", "scope") if observer else native
        queries[kind] = (f"{table} j JOIN research_sessions s ON s.id=j.session_id "
                         f"LEFT JOIN {run_table} r ON r.{run_id}=j.run_id", f"j.{identity}",
                         f"COALESCE({frozen},s.scope)")
    for kind, (source, identity, scope) in queries.items():
        scopes.update(read_scopes(db, grouped[kind], source=source, identity=identity, scope=scope))
    # These records store user/workspace columns rather than a scope document.
    for kind, source, identity, fields in (
        ("group_control", "research_group_controls c JOIN research_groups g ON g.id=c.group_id", "c.id",
         ("g.user_id", "g.workspace_id", "g.project_id")),
        ("notification_delivery", "research_notification_deliveries n", "n.id",
         ("n.recipient_user_id", "NULL", "NULL")),
    ):
        keys = list(dict(grouped[kind]))
        for offset in range(0, len(keys), 256):
            batch = keys[offset:offset + 256]
            values = {f"id{i}": key[1] for i, key in enumerate(batch)}
            selected = ",".join(":" + name for name in values)
            rows = db.execute(f"SELECT {identity} AS id,{fields[0]} AS user_id,"
                              f"{fields[1]} AS workspace_id,{fields[2]} AS project_id "
                              f"FROM {source} WHERE {identity} IN ({selected})", values).fetchall()
            scopes.update(((kind, row["id"]), {field: row[field] for field in
                           ("user_id", "workspace_id", "project_id")}) for row in rows)
    return scopes


def domain_scopes(service, items, table, identity):
    from .ttcs._runs import transaction
    with transaction(service.path) as db:
        return read_scopes(db, ((key, key[1]) for key in items), source=table, identity=identity,
                           scope=json_text(db.dialect, "request", "scope"))
