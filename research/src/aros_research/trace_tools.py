"""Session tool history over native calls and Research's saved Run ownership."""
from __future__ import annotations

import json


def statistics(service, session_id, *, name=None):
    session = service.store.one("SELECT scope FROM research_sessions WHERE id=:session", {"session": session_id})
    if session is None:
        raise KeyError(session_id)
    value = service.gateway.tool_statistics(json.loads(session["scope"]), session_id,
                                            name=name, exclude_observers=True)
    owners = {row["id"] for row in service.store.all("SELECT id FROM research_runs WHERE session_id=:session",
                                                    {"session": session_id})}
    result = {"total": 0, "errors": 0, "statuses": {}}
    for run_id, counts in value["runs"].items():
        if run_id not in owners:
            continue
        result["total"] += counts["total"]
        # Error results also belong to their original status, usually completed.
        result["errors"] += counts["errors"]
        for status, count in counts["statuses"].items():
            result["statuses"][status] = result["statuses"].get(status, 0) + count
    return result


def page(service, session_id, *, name=None, before=None, limit=20):
    session = service.store.one("SELECT scope FROM research_sessions WHERE id=:session", {"session": session_id})
    if session is None:
        raise KeyError(session_id)
    scope = json.loads(session["scope"])
    # Project moves retain the owner/workspace and frozen Runs. Authorize the
    # current project at the route, then keep this Session's historical calls.
    value = service.gateway.tool_history(scope, session_id, name=name, before=before,
                                         limit=limit, exclude_observers=True)
    identifiers = {item["run_id"] for item in value["items"]}
    parameters = {f"run_{index}": identifier for index, identifier in enumerate(sorted(identifiers))}
    rows = service.store.all(f"""SELECT id,actor,kind,step_id FROM research_runs
        WHERE session_id=:session AND id IN ({','.join(':' + key for key in parameters)})""",
        {**parameters, "session": session_id}) if parameters else []
    owners = {row["id"]: row for row in rows}
    # Native domain metadata does not replace the Research owner's association.
    # Preserve its native cursor even if a page includes an unregistered Run.
    return {**value, "items": [dict(item, **{key: owners[item["run_id"]][key]
        for key in ("actor", "kind", "step_id")}) for item in value["items"] if item["run_id"] in owners]}


def read(service, session_id, run_id, tool_call_id):
    service.store.require("research_sessions", session_id)
    owner = service.store.one("SELECT session_id FROM research_runs WHERE id=:run", {"run": run_id})
    if owner is None or owner["session_id"] != session_id:
        raise KeyError(run_id)
    return service.gateway.read_tool_call(run_id, tool_call_id)
