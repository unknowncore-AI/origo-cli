"""Explicit authored outputs, separate from the complete native asset ledger."""
from copy import deepcopy
import json
import posixpath
from urllib.parse import unquote, urlsplit

from .storage.sql import json_text


OPERATION = "message_outputs"
PREFIX = "message-outputs:"


def capture_matches(command, run_id):
    """Legacy snapshots without a Run-specific command retain their original scope."""
    return (not run_id or not isinstance(command, str) or not command.startswith("step-files:")
            or command == "step-files:" + run_id)


def visible_files(result, command, run_id):
    if not result or capture_matches(command, run_id):
        return result
    # Keep the authored citation. Never turn a mismatched archive into a live file.
    return {**result, "files": [f for f in result.get("files", []) if f.get("mode") != "snapshot"]}


def authored(run, record, *, checkpoint=None):
    """Keep declarations unchanged; source context is not proof of file existence."""
    artifacts = record.get("artifacts")
    if not isinstance(artifacts, list):
        return None
    spec = (run.get("snapshot") or {}).get("spec") or run["spec"]
    if isinstance(spec, str):
        spec = json.loads(spec)
    saved = checkpoint or {}
    snapshot = saved.get("workspace_snapshot") if run["kind"] == "core" else None
    result = {
        "artifacts": deepcopy(artifacts),
        "source_run_id": run["id"],
        "working_directory": spec.get("working_directory", "."),
        "files": [],
    }
    for index, artifact in enumerate(artifacts):
        path = _file_path(artifact, result["working_directory"])
        if path in (None, "."):
            continue
        snapshot_path = _snapshot_path(path, saved, snapshot)
        result["files"].append({"artifact_index": index, "path": path,
            "mode": "snapshot" if snapshot_path is not None else "current",
            "snapshot_id": snapshot["snapshot_id"] if snapshot_path is not None else None,
            "snapshot_path": snapshot_path})
    return result


def _path(value):
    if not isinstance(value, str) or not value or "\\" in value or "\x00" in value:
        return None
    if value.startswith("/"):
        return None
    try:
        if urlsplit(value).scheme:
            return None
    except ValueError:
        return None
    normalized = posixpath.normpath(value)
    return None if normalized == ".." or normalized.startswith("../") else normalized


def _workspace_uri(value):
    if not isinstance(value, str) or not value.startswith("workspace:///"):
        return None
    try:
        uri = urlsplit(value)
        if uri.query or uri.fragment:
            return None
        return _path(unquote(uri.path[1:], errors="strict"))
    except (UnicodeError, ValueError):
        return None


def _file_path(artifact, cwd):
    if not isinstance(artifact, dict):
        return None
    path = _workspace_uri(artifact.get("uri"))
    if path is not None:
        return path
    file = artifact.get("file")
    if isinstance(file, dict):
        if file.get("relative_to") == "working_directory":
            return _file_path({"path": file.get("path"), "uri": file.get("uri")}, cwd)
        # Retained Knowledge file bindings use user-root-relative paths.
        return _workspace_uri(file.get("uri")) or _path(file.get("path"))
    path = artifact.get("path", artifact.get("uri"))
    if not isinstance(path, str) or not path:
        return None
    explicit = _workspace_uri(path)
    if explicit is not None:
        return explicit
    try:
        if path.startswith("/") or urlsplit(path).scheme:
            return None
        return _path(posixpath.join(cwd, path))
    except ValueError:
        return None


def _snapshot_path(path, checkpoint, snapshot):
    if not snapshot or not snapshot.get("snapshot_id"):
        return None
    # Prefer the saved requested root: the Host's relative_path may canonicalize
    # a workspace alias. Both names refer to this existing capture, not live I/O.
    roots = ((checkpoint.get("workspace_capture") or {}).get("relative_path"), snapshot.get("relative_path"))
    for root in roots:
        root = _path(root)
        if root is not None:
            relative = _path(posixpath.relpath(path, root))
            if relative is not None:
                return relative
    return None


def associate(service, message_id, outputs):
    """Persist alongside publication, including reuse of an earlier active reply."""
    if outputs is not None:
        service.store.remember(PREFIX + message_id, OPERATION,
            {"message_id": message_id, "source_run_id": outputs["source_run_id"]}, outputs)


def reuse_association(service, message_id, outputs):
    saved = service.store.one("SELECT result FROM research_commands WHERE id=:id AND operation=:operation",
        {"id": PREFIX + message_id, "operation": OPERATION})
    if saved is None:
        associate(service, message_id, outputs)
        return True
    if outputs is None or not outputs["artifacts"]:
        return True
    original = json.loads(saved["result"])
    return (original["artifacts"] == outputs["artifacts"]
            and [file["path"] for file in original["files"]] == [file["path"] for file in outputs["files"]])


def messages(service, items):
    """Batch primary-key lookups, never parse native histories on a page read."""
    saved = {}
    for start in range(0, len(items), 500):
        params = {f"id{index}": PREFIX + item["id"] for index, item in enumerate(items[start:start + 500])}
        placeholders = ",".join(":" + key for key in params)
        for row in service.store.all(
                f"SELECT id,result FROM research_commands WHERE operation=:operation AND id IN ({placeholders})",
                {"operation": OPERATION, **params}):
            saved[row["id"]] = json.loads(row["result"])
    # Only messages with archived files need the capture identity. Read one
    # scalar per Run and leave the original publications untouched.
    runs = list({entry["source_run_id"] for entry in saved.values()
                 if entry and entry.get("source_run_id")
                 and any(f.get("mode") == "snapshot" for f in entry.get("files", []))})
    captures = {}
    for start in range(0, len(runs), 500):
        params = {f"r{i}": run for i, run in enumerate(runs[start:start + 500])}
        keys = ",".join(":" + key for key in params)
        command = json_text(service.db.dialect, "s.checkpoint", "workspace_capture", "command_id")
        rows = service.store.all(f"""SELECT r.id, {command} AS capture FROM research_runs r
            JOIN research_steps s ON s.id=r.step_id AND s.run_id=r.id WHERE r.id IN ({keys})""", params)
        captures.update((row["id"], row["capture"]) for row in rows)
    for key, entry in saved.items():
        run = entry and entry.get("source_run_id")
        if run in captures:
            saved[key] = visible_files(entry, captures[run], run)
    return [{**item, "outputs": saved.get(PREFIX + item["id"])} for item in items]


def step(item):
    checkpoint = item.get("checkpoint") or {}
    command = (checkpoint.get("workspace_capture") or {}).get("command_id")
    run = item.get("run_id")
    result = visible_files(checkpoint.get("outputs"), command, run)
    if not capture_matches(command, run):
        item = {**item, "checkpoint": {**checkpoint, "outputs": result, "workspace_snapshot": None}}
    return {**item, "outputs": deepcopy(result)}
