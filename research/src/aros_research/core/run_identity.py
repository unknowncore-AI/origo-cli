"""Resolve a native Run through its saved Research owner, not its current project."""
import json

from aros_research.storage.sql import json_text
from aros_research.loop_compat import metadata


def same_scope(left, right):
    return {"project_id": None, **left} == {"project_id": None, **right}


def same_owner(left, right):
    optional = dict.fromkeys(("session_id", "loop_id", "step_id"))
    return (same_scope(left["scope"], right["scope"])
            and {**optional, **metadata(left["domain"])} == {**optional, **metadata(right["domain"])})


def registered(service, session_id, spec):
    row = service.store.one("SELECT session_id,spec FROM research_runs WHERE id=:run", {"run": spec["run_id"]})
    if row is None and spec.get("domain", {}).get("kind") == "observer":
        row = service.store.one("SELECT session_id,spec FROM research_observer_runs WHERE run_id=:run", {"run": spec["run_id"]})
    if row is None or row["session_id"] != session_id:
        return False
    saved = json.loads(row["spec"])
    return same_owner(saved, spec)


def registered_scope(service, session_id, scope):
    current = json.loads(service.store.require("research_sessions", session_id)["scope"])
    if any(scope.get(key) != current.get(key) for key in ("user_id", "workspace_id")):
        return False
    scope_sql = json_text(service.db.dialect, "control_data", "spec", "scope")
    scopes = service.store.all(f"SELECT DISTINCT {scope_sql} AS scope FROM research_runs WHERE session_id=:session",
                               {"session": session_id})
    return any(same_scope(json.loads(row["scope"]), scope) for row in scopes)
