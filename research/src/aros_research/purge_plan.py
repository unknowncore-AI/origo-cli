"""Resolve owned execution and file locations before removing their records."""
import json
from pathlib import PurePosixPath

from .core.store import encode


def reserved_forks(service, *, project_scope=None, session_ids=None):
    """Destinations already accepted by the historical-fork owner, not created yet."""
    from .storage.sql import json_text
    fields = {key: json_text(service.db.dialect, "s.checkpoint", "session_config", "scope", key)
              for key in ("user_id", "workspace_id", "project_id")}
    source_step = json_text(service.db.dialect, "f.request", "step_id")
    conditions = ["f.state!='completed'", "NOT EXISTS(SELECT 1 FROM research_sessions d WHERE d.id=f.session_id)"]
    values = {}
    if project_scope is not None:
        conditions.extend(fields[key] + "=:" + key for key in fields)
        values.update(project_scope)
    if session_ids is not None:
        if not session_ids:
            return []
        values.update({f"sid{i}": sid for i, sid in enumerate(session_ids)})
        conditions.append("f.session_id IN (" + ",".join(":" + key for key in values if key.startswith("sid")) + ")")
    result = []
    for row in service.store.all(f"""SELECT f.session_id,f.request,s.checkpoint FROM research_forks f
            JOIN research_steps s ON s.id={source_step} WHERE {' AND '.join(conditions)} ORDER BY f.session_id""", values):
        request, checkpoint = json.loads(row["request"]), json.loads(row["checkpoint"])
        config = checkpoint["session_config"]
        cwd = request.get("_resolved_working_directory") or request.get("_resolved_target_directory") or request.get("target_directory")
        if cwd is None:
            cwd = "Sessions/" + row["session_id"]
        result.append({"id": row["session_id"], "scope": encode(config["scope"]),
                       "workspace_root": config["workspace_root"], "working_directory": cwd,
                       "session_directory": request.get("_resolved_session_directory")})
    return result


def selected_sessions(service, session_ids):
    sessions, missing = [], []
    for sid in session_ids:
        row = service.store.one("SELECT * FROM research_sessions WHERE id=:id", {"id": sid})
        if row is None:
            missing.append(sid)
        else:
            sessions.append(row)
    sessions.extend(reserved_forks(service, session_ids=missing))
    if {row["id"] for row in sessions} != set(session_ids):
        raise KeyError("A selected research destination no longer has its owning record")
    return sorted(sessions, key=lambda row: row["id"])


def files(service, sessions):
    selected = {session["id"] for session in sessions}
    others = [row for row in service.store.all(
        "SELECT id,working_directory,session_directory FROM research_sessions ORDER BY id")
        if row["id"] not in selected]
    paths = []
    for session in sessions:
        canonical = "Sessions/" + session["id"]
        root = session["session_directory"]
        # Custom workspaces stay where their owners placed them. Even a custom
        # Session uses the standard location for its default support files.
        references = [row["id"] for row in others if any(
            path and PurePosixPath(path).is_relative_to(canonical)
            for path in (row["working_directory"], row["session_directory"]))]
        paths.append({"session_id": session["id"], "path": canonical,
                      "disposition": "retain" if references else "remove",
                      "reason": "referenced_by:" + ",".join(references) if references else "managed_session"})
        external = root or session["working_directory"]
        if external and not PurePosixPath(external).is_relative_to(canonical):
            paths.append({"session_id": session["id"], "path": external,
                          "disposition": "retain", "reason": "external_workspace"})
    return paths


def batches(sessions, runs):
    groups = {}
    for session in sessions:
        scope = json.loads(session["scope"])
        key = (encode(scope), session["id"])
        groups[key] = {"scope": scope, "session_id": session["id"], "run_ids": []}
    for run in runs:
        key = (encode(run["scope"]), run.get("session_id"))
        batch = groups.setdefault(key, {"scope": run["scope"], "session_id": run.get("session_id"), "run_ids": []})
        if run["run_id"] not in batch["run_ids"]:
            batch["run_ids"].append(run["run_id"])
    return [{**value, "run_ids": sorted(value["run_ids"])} for _, value in sorted(
        groups.items(), key=lambda item: (item[0][0], item[0][1] or ""))]


def build(application, service, session_ids, project_id=None):
    from . import purge_records, purge_support
    sessions = selected_sessions(service, session_ids)
    records = purge_records.plan(service, session_ids, project_id=project_id)
    support = purge_support.plan(application, sessions, seed_runs=records["runs"])
    return {"session_ids": list(session_ids), "records": records, "support": support,
            "batches": batches(sessions, [*records["runs"], *support["runs"]]),
            "paths": files(service, sessions), "snapshot_ids": records["snapshot_ids"],
            "snapshots": records["snapshots"],
            "retained_snapshot_ids": records["retained_snapshot_ids"]}
