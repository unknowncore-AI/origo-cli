"""Describe installed tools without installing or modifying their shared base.

The resulting manifest is portable: all material/environment paths are relative
to the installation root or the selected writable scope. Execution validates the
manifest and owns scope binding, invocation and durable process receipts.
"""
from __future__ import annotations

import os
from pathlib import Path, PurePosixPath
from typing import Any, Mapping

from .environments import _sha256, _text, _write_json

_FIELDS = {
    "kind", "id", "version", "destination", "root", "executables",
    "path_entries", "base_environment", "writable_environment",
    "backend_id", "image_id",
}


def _relative(value: Any) -> str:
    if not isinstance(value, str) or not value or any(c in value for c in "\\:\0"):
        raise ValueError("Toolchain paths must be portable relative paths")
    path = PurePosixPath(value)
    if path.is_absolute() or ".." in path.parts:
        raise ValueError("Toolchain paths must not be absolute or contain '..'")
    return value


def _mapping(value: Any, label: str) -> dict[str, str]:
    if not isinstance(value, dict) or not all(isinstance(key, str) and key for key in value):
        raise ValueError(f"{label} must map names to relative paths")
    return {key: _relative(path) for key, path in value.items()}


def _installed(root: Path, relative: str, *, directory: bool) -> Path:
    path = root / _relative(relative)
    actual = path.resolve(strict=True)
    if not actual.is_relative_to(root) or not (actual.is_dir() if directory else actual.is_file()):
        raise ValueError("Toolchain material leaves its installation root or has the wrong kind")
    return path


def prepare_toolchain(request: Mapping[str, Any]) -> dict:
    unknown = set(request) - _FIELDS
    if unknown:
        raise ValueError(f"Unknown toolchain request fields: {', '.join(sorted(unknown))}")
    identity = {name: _text(request.get(name), name) for name in ("id", "version")}
    root = Path(_text(request.get("root"), "root")).resolve(strict=True)
    if not root.is_dir():
        raise ValueError("Toolchain root must be an installed directory")
    destination = Path(_text(request.get("destination"), "destination")).resolve()
    if destination.is_relative_to(root) or root.is_relative_to(destination):
        raise ValueError("Toolchain preparation destination must not overlap the shared installation")
    programs = _mapping(request.get("executables"), "executables")
    if not 1 <= len(programs) <= 128:
        raise ValueError("Toolchain preparation requires 1..128 executables")
    executables = {}
    for name, relative in programs.items():
        path = _installed(root, relative, directory=False)
        if os.name != "nt" and not os.access(path, os.X_OK):
            raise ValueError(f"Toolchain program {name!r} is not executable")
        if path.stat().st_size > 1024 ** 3:
            raise ValueError("A toolchain program exceeds the 1 GiB verification limit")
        executables[name] = {"path": relative, "sha256": _sha256(path)}
    paths = request.get("path_entries", [])
    if not isinstance(paths, list) or len(paths) > 64:
        raise ValueError("path_entries must contain at most 64 relative directories")
    paths = [_relative(path) for path in paths]
    base = _mapping(request.get("base_environment", {}), "base_environment")
    writable = _mapping(request.get("writable_environment", {}), "writable_environment")
    for path in [*paths, *base.values()]:
        _installed(root, path, directory=True)
    manifest = {
        "format_version": 1, "executables": executables, "path_entries": paths,
        "base_environment": base, "writable_environment": writable,
    }
    # A preparation never updates an existing version or writes into its base.
    destination.mkdir(parents=True, exist_ok=False)
    manifest_path = destination / "toolchain-manifest.json"
    _write_json(manifest_path, manifest)
    definition = {
        "kind": "toolchain", **identity, "backend_id": request.get("backend_id", "local"), "root": str(root),
        "manifest_path": str(manifest_path), "manifest_sha256": _sha256(manifest_path),
    }
    if request.get("image_id"):
        definition["image_id"] = request["image_id"]
    _write_json(destination / "environment-config.json", definition)
    return definition
