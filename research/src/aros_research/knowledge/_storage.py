"""Acquisition-local coordination; never hold a catalog transaction during I/O."""
from __future__ import annotations

import hashlib
import json
import os
from pathlib import Path

from aros_research.storage.locks import exclusive, operation_lock
from aros_research.storage.sql import json_text


def encoded(value):
    return json.dumps(value, sort_keys=True, ensure_ascii=False, separators=(",", ":"), allow_nan=False)


def identity(value):
    return hashlib.sha256(encoded(value).encode()).hexdigest()


def normalize_scope(scope):
    if not scope.get("user_id") or not scope.get("workspace_id"):
        raise ValueError("Knowledge requires user_id and workspace_id")
    return {key: scope[key] for key in ("user_id", "workspace_id", "project_id") if scope.get(key)}


def visible_scope(owner, reader, *, exact_scope=False):
    """Match Universe's user/shared/project visibility without changing ownership."""
    owner, reader = normalize_scope(owner), normalize_scope(reader)
    if exact_scope:
        return owner == reader
    return (all(owner[key] == reader[key] for key in ("user_id", "workspace_id"))
            and (not reader.get("project_id") or owner.get("project_id") in (None, reader["project_id"])))


def atomic_json(path: Path, value):
    temporary = path.with_suffix(".tmp")
    with temporary.open("w", encoding="utf-8") as output:
        output.write(encoded(value))
        output.flush()
        os.fsync(output.fileno())
    temporary.replace(path)


def scope_filter(dialect, expression, scope, *, exact_scope=False):
    parts = [f"{json_text(dialect, expression, key)}=:{key}" for key in ("user_id", "workspace_id")]
    values = {key: scope[key] for key in ("user_id", "workspace_id")}
    if scope.get("project_id"):
        project = json_text(dialect, expression, "project_id")
        parts.append(f"{project}=:project_id" if exact_scope else f"({project} IS NULL OR {project}=:project_id)")
        values["project_id"] = scope["project_id"]
    elif exact_scope:
        parts.append(f"{json_text(dialect, expression, 'project_id')} IS NULL")
    return " AND ".join(parts), values
