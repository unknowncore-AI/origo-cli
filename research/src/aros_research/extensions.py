"""Workspace-relative extension content; execution stays in the Rust Harness."""
from __future__ import annotations

from contextlib import closing, contextmanager
from inspect import signature
import json
import logging
from pathlib import Path, PurePosixPath
import sqlite3
from typing import TYPE_CHECKING, Any

from aros_extensions import EXTENSIONS_TOOL, ExtensionStore, PackageError, PackageUnavailable, bundled_catalog as _bundled_catalog, workspace_installation_receipt
from aros_extensions.layout import STORE_PATH, workspace_store, workspace_of_store, store_relative_path
from aros_extensions import install_bundle as _install_bundle
from aros_extensions import install_defaults as _install_defaults
from aros_extensions import handle_extension_call as _handle_extension_call
from aros_extensions.tools import action_arguments

if TYPE_CHECKING:
    from aros_protocol import ToolCall, ToolResult

__all__ = ["EXTENSIONS_TOOL", "extension_root", "extension_action", "source_action", "install", "adopt", "checkpoint", "install_bundle", "bundled_catalog", "uninstall", "discover", "catalog", "skill_context", "list_files", "read", "handle_extension_call"]

SOURCE_READ_ACTIONS = {
    "source_search": {"query", "kind", "source_id", "cursor", "limit", "environment", "refresh"},
    "source_inspect": {"url", "entry_id", "connection", "include_catalogue"},
    "source_list": set(),
}
SOURCE_WRITE_ACTIONS = {
    "source_add": {"url", "label"},
    "source_remove": {"source_id"},
    "source_install": {"entry_id", "name", "expected_revision", "configuration"},
}


def invoke_action(operation, *args, **kwargs):
    parameters = signature(operation)
    try:
        parameters.bind(*args, **kwargs)
    except TypeError as error:
        raise PackageError(str(error)) from error
    try:
        return operation(*args, **kwargs)
    except PackageError:
        raise
    except (TypeError, ValueError, KeyError) as error:
        raise RuntimeError("Extension operation failed") from error


def extension_root(workspace_root: str | Path) -> Path:
    """Resolve the registry without relocating stores used by running tasks."""
    try:
        return workspace_store(workspace_root)
    except OSError as error:
        raise PackageUnavailable("workspace extension root is unavailable") from error


@contextmanager
def _store(root: Path, *, read_only: bool = True, create_working: bool = True):
    try:
        store = ExtensionStore(root, working_root=workspace_of_store(root), read_only=read_only,
                               create_working=create_working)
    except (OSError, sqlite3.DatabaseError) as error:
        raise PackageUnavailable("workspace extension store is unavailable") from error
    with closing(store):
        try:
            yield store
        except sqlite3.DatabaseError as error:
            raise PackageUnavailable("workspace extension store is unavailable") from error


def _workspace_paths(value: dict[str, Any], *, store_root: str = STORE_PATH) -> dict[str, Any]:
    value.update(store_root=store_root, relative_to="workspace")
    if "package_path" in value:
        base = value.pop("package_path_base", "store")
        if base not in {"store", "workspace"}:
            raise PackageError("unknown package path base")
        prefix = PurePosixPath(store_root) if base == "store" else PurePosixPath()
        package = prefix / value["package_path"]
        value["package_path"] = package.as_posix()
        if "path" in value:
            value["path_relative_to"] = "package"
            value["workspace_path"] = (package / value["path"]).as_posix()
        for entry in value.get("items", []):
            entry["relative_to"] = "package"
            if entry.get("kind") != "unavailable":
                entry["workspace_path"] = (package / entry["path"]).as_posix()
    else:
        for item in value.get("items", []):
            _workspace_paths(item, store_root=store_root)
    if value.get("preview"):
        _workspace_paths(value["preview"], store_root=store_root)
    return value


def discover(workspace_root: str | Path, *, kind: str | None = None, name: str | None = None,
             offset: int = 0, limit: int = 20, environment: bool | None = None) -> dict[str, Any]:
    root = extension_root(workspace_root)
    if kind is not None and kind not in {"skill", "mcp", "plugin"}:
        raise PackageError("kind must be skill, mcp or plugin")
    ExtensionStore._page(offset, limit, 100)
    if not (root / "extensions.sqlite3").exists():
        return _workspace_paths({"items": [], "next_offset": None}, store_root=store_relative_path(root))
    with _store(root) as store:
        args = {"environment": environment} if environment is not None else {}
        return _workspace_paths(store.discover(kind=kind, name=name, offset=offset, limit=limit, **args), store_root=store_relative_path(root))


def bundled_catalog(workspace_root: str | Path | None = None, *,
                    include_descriptions: bool = False) -> dict[str, Any]:
    root = extension_root(workspace_root) if workspace_root is not None else None
    if root is not None and (root / "extensions.sqlite3").exists():
        with _store(root) as store:
            value = _bundled_catalog(store)
            for item in value["items"]:
                if item["installed"]:
                    _workspace_paths(item["installed"], store_root=store_relative_path(root))
    else:
        value = _bundled_catalog()
        if root is not None:
            for item in value["items"]:
                item["installed"] = None
    if not include_descriptions:
        for item in value["items"]:
            item.pop("descriptions", None)
    return value


def source_action(workspace_root: str | Path, arguments: dict[str, Any], *,
                  command_id: str | None = None, gateway=None,
                  run_id: str | None = None, tool_call_id: str | None = None,
                  source_workspace: str | None = None) -> dict[str, Any] | None:
    from aros_extensions.sources import ExtensionSources, SourceCacheMiss
    from .extension_actions import EXTENSIONS_TOOL as source_tool

    args = dict(arguments)
    action = args.pop("action", None)
    actions = {**SOURCE_READ_ACTIONS, **SOURCE_WRITE_ACTIONS}
    if not isinstance(action, str) or action not in actions:
        raise PackageError("Unknown extension source action")
    args = action_arguments(action, args, actions[action], source_tool["input_schema"]["properties"])
    if action in SOURCE_WRITE_ACTIONS:
        if not command_id:
            raise PackageError("Extension source changes require a command_id")
        args["operation_id"] = command_id
    root = extension_root(workspace_root)
    value = None
    if gateway is not None and action in {"source_search", "source_inspect", "source_install"}:
        if action in {"source_search", "source_inspect"} and run_id is None and (root / "extensions.sqlite3").is_file():
            try:
                with _store(root, read_only=True, create_working=False) as store:
                    owner = ExtensionSources(store, source_workspace=source_workspace, cache_only=True)
                    value = invoke_action(getattr(owner, action.removeprefix("source_")), **args)
            except SourceCacheMiss:
                pass
        if value is None:
            from .extension_execution import execute
            return execute(gateway, workspace_root, arguments, command_id=command_id,
                           run_id=run_id, tool_call_id=tool_call_id)
    else:
        with _store(root, read_only=False, create_working=action == "source_install") as store:
            owner = ExtensionSources(store, source_workspace=source_workspace)
            value = invoke_action(getattr(owner, action.removeprefix("source_")), **args)
    if action == "source_install":
        return workspace_installation_receipt(value, store_root=store_relative_path(root))
    entries = value.get("items", []) if action == "source_search" else [value.get("entry")]
    for entry in entries:
        if entry and entry.get("installed"):
            _workspace_paths(entry["installed"], store_root=store_relative_path(root))
    return value


def catalog(workspace_root: str | Path, *, kind: str | None = None,
            offset: int = 0, limit: int = 20, query: str | None = None,
            environment: bool | None = None) -> dict[str, Any]:
    root = extension_root(workspace_root)
    if kind is not None and kind not in {"skill", "mcp", "plugin"}:
        raise PackageError("kind must be skill, mcp or plugin")
    if query is not None and not isinstance(query, str):
        raise PackageError("query must be text")
    ExtensionStore._page(offset, limit, 100)
    if not (root / "extensions.sqlite3").exists():
        return _workspace_paths({"items": [], "next_offset": None}, store_root=store_relative_path(root))
    with _store(root) as store:
        args = {"environment": environment} if environment is not None else {}
        return _workspace_paths(store.catalog(kind=kind, offset=offset, limit=limit, query=query, **args), store_root=store_relative_path(root))


def _catalog_read(item):
    package = item["ref"]
    return {"action": "read", "kind": package["kind"],
            "name": package["name"], "path": item["entrypoint"]}


def skill_context(workspace_root: str | Path, *, query: str | None = None,
                  offset: int = 0, limit: int = 20, working_directory: str = ".") -> dict[str, Any]:
    """An explicitly requested discovery page; guides are loaded by read."""
    try:
        page = catalog(workspace_root, kind="skill", query=query, offset=offset, limit=limit)
    except PackageError as error:
        return {"status": "unavailable", "message": str(error), "items": []}
    items = []
    for item in page["items"]:
        package = item["ref"]
        method = item.get("capability_name", package["name"])
        name = f"{package['name']}:{method}" if package["kind"] == "plugin" else package["name"]
        entry = {"name": name, "description": item.get("description") or "",
                 "content_status": item["content_status"]}
        if item.get("display_name") and item["display_name"] != name:
            entry["display_name"] = item["display_name"]
        if item.get("description_truncated"):
            entry["description_truncated"] = True
        if item.get("entrypoint"):
            entry["read"] = _catalog_read(item)
            from .workspace_layout import model_location
            entry["path"] = model_location(str(PurePosixPath(item["package_path"]) / item["entrypoint"]), working_directory)
        if item.get("error"):
            entry["error"] = item["error"]
        items.append(entry)
    result = {"items": items, "next_offset": page["next_offset"]}
    for field in ("issues", "issues_truncated"):
        if field in page:
            result[field] = page[field]
    if page.get("issues"):
        result["status"] = "partial"
    return result


def list_files(workspace_root: str | Path, kind: str, name: str, *,
               revision: str | None = None, path: str = "", offset: int = 0,
               limit: int = 100) -> dict[str, Any]:
    root = extension_root(workspace_root)
    with _store(root) as store:
        return _workspace_paths(store.list_files(kind, name, revision=revision, path=path,
                                                 offset=offset, limit=limit), store_root=store_relative_path(root))


def read(workspace_root: str | Path, kind: str, name: str, path: str, *,
         revision: str | None = None, offset: int = 0, limit: int = 65536,
         expected_token: str | None = None) -> dict[str, Any]:
    root = extension_root(workspace_root)
    with _store(root) as store:
        return _workspace_paths(store.read(kind, name, path, revision=revision, offset=offset,
                                           limit=limit, expected_token=expected_token), store_root=store_relative_path(root))


def install(workspace_root: str | Path, source_path: str | Path, *, kind: str, name: str,
            command_id: str, expected_revision: str | None = None) -> dict[str, Any]:
    """Install an explicitly selected workspace directory; never execute its content."""
    root = extension_root(workspace_root)
    workspace = workspace_of_store(root)
    try:
        # Do not require existence before the store can replay a durable receipt.
        source = (workspace / source_path).resolve(strict=False)
    except (OSError, RuntimeError) as error:
        raise PackageError("extension source path is unavailable") from error
    if not source.is_relative_to(workspace):
        raise PackageError("extension source directory must be inside the current workspace")
    with _store(root, read_only=False) as store:
        receipt = store.install(source, kind=kind, name=name, operation_id=command_id,
                                expected_revision=expected_revision)
    return workspace_installation_receipt(receipt, store_root=store_relative_path(extension_root(workspace_root)))


def install_bundle(workspace_root: str | Path, bundle_id: str, *, command_id: str,
                   expected_revision: str | None = None) -> dict[str, Any]:
    """Install a shipped package by ID, without exposing or accepting host paths."""
    with _store(extension_root(workspace_root), read_only=False) as store:
        receipt = _install_bundle(store, bundle_id, operation_id=command_id,
                                  expected_revision=expected_revision)
    return workspace_installation_receipt(receipt, store_root=store_relative_path(extension_root(workspace_root)))


def prepare_defaults(workspace_root: str | Path, gateway=None) -> None:
    """Synchronize bundled content and retain each native contribution's activation choice."""
    connection = Path(workspace_root) / "System/connections/research-sources.json"
    connection.parent.mkdir(parents=True, exist_ok=True)
    try:
        with connection.open("x", encoding="utf-8") as stream:
            json.dump({"version": 1,
                       "crossref": {"base_url": "https://api.crossref.org"},
                       "arxiv": {"base_url": "https://export.arxiv.org/api/query"},
                       "user_agent": "ResearchSources/1.0"}, stream, indent=2)
            stream.write("\n")
    except FileExistsError:
        pass  # User changes remain the source configuration.
    with _store(extension_root(workspace_root), read_only=False) as store:
        defaults = [item for item in _install_defaults(store) if item["kind"] in {"mcp", "plugin"}]
    if gateway is None or not defaults:
        return
    from .client import HarnessError
    logger = logging.getLogger(__name__)
    try:
        states = {(item["kind"], item["name"], item["revision"]): item for item in gateway.extension_runtime()}
    except (HarnessError, OSError) as error:
        logger.warning("Default extension activation unavailable: %s", error)
        return
    for package in defaults:
        reference = {key: package[key] for key in ("kind", "name", "revision")}
        prior = states.get(tuple(reference.values()))
        if prior and prior["state"] not in {"failed", "partial", "activating"}:
            continue
        if prior is None:
            prior = next((states[(package["kind"], package["name"], revision)]
                          for revision in package["activation_revisions"]
                          if (package["kind"], package["name"], revision) in states), None)
            if prior is None and not package["activate_default"]:
                continue  # An installed optional package has not been enabled.
        try:
            action = {"disabled": "disable", "unregistered": "unregister"}.get(
                prior["state"] if prior else None, "activate")
            state = gateway.control_extension(action, **reference)
            if action == "activate" and state["state"] not in {"active", "activating"}:
                logger.warning("Default extension %s is %s: %s", package["name"], state["state"], state["errors"])
        except (HarnessError, OSError) as error:
            logger.warning("Default extension %s could not activate: %s", package["name"], error)


def adopt(workspace_root: str | Path, *, kind: str, name: str, command_id: str,
          expected_revision: str | None = None) -> dict[str, Any]:
    """Register one explicitly named existing package; never scan other packages."""
    with _store(extension_root(workspace_root), read_only=False) as store:
        receipt = store.adopt(kind=kind, name=name, operation_id=command_id, expected_revision=expected_revision)
    return workspace_installation_receipt(receipt, store_root=store_relative_path(extension_root(workspace_root)))


def checkpoint(workspace_root: str | Path, *, kind: str, name: str, command_id: str,
               expected_revision: str) -> dict[str, Any]:
    """Retain local package edits while keeping existing fixed versions readable."""
    with _store(extension_root(workspace_root), read_only=False) as store:
        receipt = store.checkpoint(kind=kind, name=name, operation_id=command_id, expected_revision=expected_revision)
    return workspace_installation_receipt(receipt, store_root=store_relative_path(extension_root(workspace_root)))


def extension_action(workspace_root: str | Path, arguments: dict[str, Any]) -> dict[str, Any]:
    """API entry point for the same catalog and content actions as the tool."""
    if not isinstance(arguments, dict):
        raise PackageError("arguments must be an object")
    args = dict(arguments)
    action = args.pop("action", None)
    operations = {"discover": discover, "catalog": catalog, "list_files": list_files, "read": read}
    if not isinstance(action, str) or action not in operations:
        raise PackageError("action must be discover, catalog, list_files or read")
    return invoke_action(operations[action], workspace_root, **args)


def uninstall(workspace_root: str | Path, *, kind: str, name: str,
              command_id: str, expected_revision: str, gateway) -> dict[str, Any]:
    # Removing the installed entry stops new execution at the Rust registry.
    # Old task receipts and immutable package versions remain available.
    with _store(extension_root(workspace_root), read_only=False) as store:
        receipt = store.uninstall(kind=kind, name=name, operation_id=command_id, expected_revision=expected_revision)
    if kind in {"plugin", "mcp"}:
        for package in gateway.extension_runtime():
            if package["kind"] == kind and package["name"] == name and package["state"] != "unregistered":
                gateway.control_extension("unregister", kind=kind, name=name, revision=package["revision"])
    for field in ("version_path", "preserved_working_copy"):
        if receipt.get(field):
            receipt[field] = (PurePosixPath(store_relative_path(extension_root(workspace_root))) / receipt[field]).as_posix()
    return {**receipt, "store_root": store_relative_path(extension_root(workspace_root)), "relative_to": "workspace"}


def _read_view(value: dict[str, Any], working_directory: str = ".") -> dict[str, Any]:
    """One exact source, its content and continuation; management stays in discover."""
    result = {key: value[key] for key in (
        "ref", "path", "offset", "size_bytes", "next_offset", "text", "data_base64",
    ) if key in value}
    if value.get("workspace_path"):
        from .workspace_layout import model_location
        result["file_path"] = model_location(value["workspace_path"], working_directory)
    # A selected archive is immutable, so its ref and offset are sufficient.
    if value.get("next_offset") is not None and value["ref"].get("revision") is None:
        result["token"] = value["token"]
    return result


def _environment_locations(environment, working_directory):
    """Local resource paths use the same cwd as file, Shell and Python calls."""
    from .workspace_layout import model_location
    if not isinstance(environment, dict):
        return
    for resource in environment.get("resources", []):
        path = resource.get("path")
        if isinstance(path, str) and path.startswith("workspace:///"):
            resource["path"] = model_location(path, working_directory)


def _tool_view(action: str, value: dict[str, Any], working_directory: str = ".") -> dict[str, Any]:
    from .workspace_layout import model_location
    if action == "read":
        return _read_view(value, working_directory)
    if action == "list_files":
        result = {key: value[key] for key in ("ref", "package_path", "path", "next_offset") if key in value}
        if "package_path" in result:
            result["package_path"] = model_location(result["package_path"], working_directory)
        result["items"] = [{key: item[key] for key in ("path", "kind", "size_bytes", "target", "error") if key in item}
                           for item in value["items"]]
        return result
    result = {key: value[key] for key in ("next_offset", "issues", "issues_truncated") if key in value}
    items = []
    for item in value["items"]:
        entry = {key: item[key] for key in (
            "ref", "capability_kind", "capability_name", "display_name", "description", "description_truncated",
            "entrypoint", "entrypoints", "content_status", "error",
        ) if key in item}
        if action == "catalog" and item.get("entrypoint"):
            entry["read"] = _catalog_read(item)
        if action == "discover":
            for key in ("base_revision", "bundle_version", "environment", "has_mcp_services"):
                if item.get(key) is not None:
                    entry[key] = item[key]
            _environment_locations(entry.get("environment"), working_directory)
            if item.get("preview"):
                entry["preview"] = _read_view(item["preview"], working_directory)
        items.append(entry)
    result["items"] = items
    return result


def handle_extension_call(workspace_root: str | Path, call: ToolCall, *, run_id: str | None = None,
                          working_directory: str = ".", declared_fields=None) -> ToolResult:
    """Return a complete ToolResult, with visible workspace paths and the original call ID."""
    try:
        root = extension_root(workspace_root)
    except PackageError as error:
        return {"tool_call_id": call["tool_call_id"], "is_error": True,
                "content": [{"type": "text", "text": json.dumps({
                    "error": "store_unavailable" if isinstance(error, PackageUnavailable) else "invalid_request",
                    "message": str(error),
                })}]}
    result = _handle_extension_call(root, call, working_root=workspace_of_store(root), run_id=run_id,
                                    declared_fields=declared_fields)
    if not result["is_error"]:
        block = result["content"][0]
        value = _workspace_paths(json.loads(block["text"]), store_root=store_relative_path(root))
        value = _tool_view(call["arguments"]["action"], value, working_directory)
        block["text"] = json.dumps(value, ensure_ascii=False)
    return result
