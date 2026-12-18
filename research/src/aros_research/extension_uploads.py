"""Import uploaded package trees through the existing extension installation owner."""
from __future__ import annotations

import json
from pathlib import Path
import tempfile

from aros_extensions import PackageError, workspace_installation_receipt
from aros_extensions.layout import store_relative_path, workspace_of_store
from aros_extensions.source_packages import materialize, package_info
from aros_extensions.sources import _name

from .extensions import _store, extension_root


def _source(workspace: Path, source_path: str):
    if not isinstance(source_path, str) or not source_path:
        raise PackageError("Choose an uploaded package directory")
    source = (workspace / source_path).resolve()
    if not source.is_relative_to(workspace) or not source.is_dir():
        raise PackageError("Uploaded package directory is unavailable in this research space")
    while True:
        info = package_info(source)
        if info is not None:
            return source, info
        children = list(source.iterdir())
        if len(children) != 1 or not children[0].is_dir():
            raise PackageError("Include SKILL.md, a plugin manifest or an MCP configuration in the uploaded package")
        source = children[0].resolve()
        if not source.is_relative_to(workspace):
            raise PackageError("Uploaded package directory is outside this research space")


def inspect(workspace_root, *, source_path: str):
    root = extension_root(workspace_root)
    workspace = workspace_of_store(root).resolve()
    source, info = _source(workspace, source_path)
    result = {"source_path": source.relative_to(workspace).as_posix(),
              "kind": info["kind"], "name": _name("package" if info["name"] == "contents" else info["name"]),
              "components": sorted({item["kind"] for item in info["components"]}),
              "requirements": info["requirements"],
              "unsupported_components": info["unsupported_components"]}
    for key in ("display_name", "description", "environment"):
        if key in info:
            result[key] = info[key]
    if (root / "extensions.sqlite3").is_file():
        with _store(root) as store:
            installed = store.discover(kind=result["kind"], name=result["name"], limit=1)["items"]
            if installed:
                from .extensions import _workspace_paths
                result["installed"] = _workspace_paths(installed[0], store_root=store_relative_path(root))
    return result


def install(workspace_root, *, source_path: str, kind: str, name: str,
            command_id: str, expected_revision: str | None = None, configuration: dict | None = None):
    root = extension_root(workspace_root)
    workspace = workspace_of_store(root).resolve()
    if not isinstance(source_path, str) or not source_path:
        raise PackageError("Choose an uploaded package directory")
    source = (workspace / source_path).resolve()
    if not source.is_relative_to(workspace):
        raise PackageError("Uploaded package directory is outside this research space")
    identity = "upload:" + json.dumps({"path": source.relative_to(workspace).as_posix(),
                                       "configuration": configuration or {}}, sort_keys=True, ensure_ascii=False)
    with _store(root, read_only=False) as store:
        # ExtensionStore owns command replay and conflicts. Its receipt is usable
        # even after the temporary upload has been cleared or the service restarted.
        prior = store.db.execute("SELECT 1 FROM operations WHERE operation_id=?", (command_id,)).fetchone()
        if prior:
            receipt = store.install(source, kind=kind, name=name, operation_id=command_id,
                                    expected_revision=expected_revision, source_identity=identity)
        else:
            source, info = _source(workspace, source_path)
            if info["kind"] != kind:
                raise PackageError("Uploaded package type differs from the selected installation")
            with tempfile.TemporaryDirectory(prefix="import-", dir=root / ".staging") as temporary:
                staged = Path(temporary) / "package"
                materialize(source, staged, name, configuration=configuration)
                receipt = store.install(staged, kind=kind, name=name, operation_id=command_id,
                                        expected_revision=expected_revision, source_identity=identity)
    return workspace_installation_receipt(receipt, store_root=store_relative_path(root))
