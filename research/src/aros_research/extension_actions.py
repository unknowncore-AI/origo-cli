"""Main extension management uses the same versioned package and execution owners."""
from __future__ import annotations

from copy import deepcopy
import json
from pathlib import Path

from aros_extensions import PackageConflict, PackageError, PackageUnavailable
from aros_extensions.tools import ACTION_ARGUMENTS, action_arguments

from .extension_execution import ExtensionExecutionError
from . import extensions
from .extensions import _environment_locations
from .workspace_layout import model_location

EXTENSIONS_TOOL = deepcopy(extensions.EXTENSIONS_TOOL)
EXTENSIONS_TOOL["description"] = (
    extensions.EXTENSIONS_TOOL["description"] + " "
    "Find additional capabilities with bundled or source_search; inspect an entry or URL with source_inspect, "
    "then install_bundle or source_install. install accepts a workspace package; adopt registers one in place. "
    "checkpoint records local edits. discover supplies base_revision for expected_revision on replacement. "
    "Activate MCP/plugin services with their installed revision; runtime shows execution state. "
    "source_list/add/remove manage sources; disable/unregister stop new service calls, uninstall removes the installed package. "
    "Source paths use the current working directory, including ../ paths to shared research areas; secrets use credential references."
)
_ACTIONS = {
    **extensions.SOURCE_READ_ACTIONS, **extensions.SOURCE_WRITE_ACTIONS,
    "bundled": set(), "runtime": set(),
    "install_bundle": {"bundle_id", "expected_revision"},
    "install": {"source_path", "kind", "name", "expected_revision"},
    "adopt": {"kind", "name", "expected_revision"},
    "checkpoint": {"kind", "name", "expected_revision"},
    "activate": {"kind", "name", "revision"},
    "disable": {"kind", "name", "revision"},
    "unregister": {"kind", "name", "revision"},
    "uninstall": {"kind", "name", "expected_revision"},
}
_schema = EXTENSIONS_TOOL["input_schema"]
_schema["properties"]["action"]["enum"].extend(_ACTIONS)
_schema["properties"].update({
    "bundle_id": {"type": "string"},
    "source_path": {"type": "string"},
    "expected_revision": {"type": ["string", "null"]},
    "url": {"type": "string", "description": "External package, marketplace or remote MCP URL."},
    "entry_id": {"type": "string", "description": "Entry returned by source_search or source_inspect."},
    "source_id": {"type": "string"},
    "connection": {"type": "string", "description": "Reinspect requirements for the selected MCP connection."},
    "include_catalogue": {"type": "boolean", "description": "source_inspect: read the declared module catalogue before installation."},
    "cursor": {"type": ["string", "null"]},
    "refresh": {"type": "boolean", "description": "source_search: refresh subscribed catalogues, then continue with the returned cursor."},
    "label": {"type": "string"},
    "configuration": {"type": "object", "additionalProperties": {"type": "string"},
                      "description": "Values for the selected entry's requirements; secrets use credential references such as env:NAME."},
})
_schema["properties"]["query"]["description"] = "Search names/descriptions with catalog or available sources with source_search."
_schema["properties"]["environment"]["description"] = "catalog/discover/source_search: true selects research environments and their capabilities; false selects other packages."


_OPERATION_DETAILS = {
    "catalog": {"description": "Find installed methods by kind/query, including Skills inside plugins; environment=true selects research environment methods."},
    "discover": {"description": "List installed packages and research environments; kind/name selects an exact package."},
    "list_files": {"required": {"kind", "name"}, "description": "List package-relative resources, with offset/limit for further entries."},
    "read": {"required": {"kind", "name", "path"}, "description": "Read a package guide or resource using kind/name/path. Continue with next_offset and expected_token when supplied. revision selects a saved package version."},
    "bundled": {"description": "List bundled capabilities and their installed locations."},
    "runtime": {"description": "Read connected extension service state."},
    "source_search": {"description": "Search available sources with query and optional kind/environment filters; follow cursor for more results."},
    "source_inspect": {"description": "Inspect an entry_id or URL and its connection requirements.",
        "properties": {"include_catalogue": {"description": "Read the selected entry's declared module catalogue."}}},
    "source_list": {"description": "List configured extension sources."},
    "source_add": {"required": {"url"}, "description": "Add a capability source by URL with an optional label."},
    "source_remove": {"required": {"source_id"}, "description": "Remove a configured capability source."},
    "source_install": {"required": {"entry_id"}, "description": "Install an inspected entry with its configuration; use credential references for secrets."},
    "install_bundle": {"required": {"bundle_id"}, "description": "Install a selected bundled capability."},
    "install": {"required": {"source_path", "kind", "name"}, "description": "Install a workspace package; source_path is relative to the working directory."},
    "adopt": {"required": {"kind", "name"}, "description": "Register an existing workspace package in place."},
    "checkpoint": {"required": {"kind", "name"}, "description": "Record local package edits against expected_revision."},
    "activate": {"required": {"kind", "name", "revision"}, "description": "Activate the selected installed MCP or plugin revision."},
    "disable": {"required": {"kind", "name", "revision"}, "description": "Disable new service calls to the selected installed revision."},
    "unregister": {"required": {"kind", "name", "revision"}, "description": "Unregister the selected installed service revision."},
    "uninstall": {"required": {"kind", "name"}, "description": "Remove the installed package using its expected_revision."},
}
OPERATIONS = {action: {"fields": fields, **_OPERATION_DETAILS[action]}
              for action, fields in {**ACTION_ARGUMENTS, **_ACTIONS}.items()}


def projected_tool(tool, actions=None):
    from .tool_projection import project
    return project(tool, OPERATIONS, actions)


def _runtime_view(value):
    return {field: value[field] for field in ("kind", "name", "revision", "state", "server_ids", "errors")}


def _source_entry(value, working_directory):
    result = {key: deepcopy(value[key]) for key in (
        "entry_id", "source_id", "kind", "name", "display_name", "description", "version",
        "homepage", "url", "environment",
    ) if key in value}
    _environment_locations(result.get("environment"), working_directory)
    if isinstance(value.get("installed"), dict):
        result["installed"] = {key: deepcopy(item) for key, item in value["installed"].items()
                               if key in {"ref", "base_revision", "bundle_version", "path", "relative_to"}}
        _installation_location(result["installed"], working_directory)
    return result


def _source_tool_view(value, working_directory):
    result = deepcopy(value)
    _environment_locations(result.get("environment"), working_directory)
    if isinstance(value.get("items"), list):
        result["items"] = [_source_entry(item, working_directory) for item in value["items"]]
    if isinstance(value.get("entry"), dict):
        result["entry"] = _source_entry(value["entry"], working_directory)
        if "environment" in result:
            result["entry"].pop("environment", None)
    return result


def _installation_location(value, working_directory):
    if value.get("relative_to") == "workspace" and isinstance(value.get("path"), str):
        value["path"] = model_location(value["path"], working_directory)
        value["relative_to"] = "working_directory"


def handle_extension_call(run, call, gateway):
    spec = run["spec"]
    directory = spec.get("working_directory", ".")
    args = call.get("arguments")
    if (not isinstance(args, dict) or not isinstance(args.get("action"), str)
            or args.get("action") not in _ACTIONS):
        return extensions.handle_extension_call(spec["workspace_root"], call, run_id=spec["run_id"],
            working_directory=directory, declared_fields=_schema["properties"])
    args = dict(args)
    action = args.pop("action")
    key = f"{spec['run_id']}:{call['tool_call_id']}"
    error = False
    try:
        if call.get("name") != "extensions":
            raise PackageError("expected an extensions tool call")
        args = action_arguments(action, args, _ACTIONS[action], _schema["properties"])
        workspace = Path(spec["workspace_root"]).resolve()
        if action in extensions.SOURCE_READ_ACTIONS or action in extensions.SOURCE_WRITE_ACTIONS:
            value = extensions.invoke_action(extensions.source_action, workspace, call["arguments"], command_id=key,
                                             gateway=gateway, run_id=spec["run_id"],
                                             tool_call_id=call["tool_call_id"])
            if value is None:
                return None
            if action in {"source_search", "source_inspect"}:
                value = _source_tool_view(value, directory)
        elif action == "bundled":
            value = extensions.bundled_catalog(workspace)
            for item in value["items"]:
                if installed := item.get("installed"):
                    item["installed"] = {"name": installed["ref"]["name"],
                                         "version": installed["bundle_version"],
                                         "revision": installed["base_revision"]}
        elif action == "runtime":
            value = {"items": [_runtime_view(item) for item in gateway.extension_runtime()]}
        elif action == "install_bundle":
            value = extensions.invoke_action(extensions.install_bundle, workspace, command_id=key, **args)
        elif action in {"adopt", "checkpoint"}:
            operation = extensions.adopt if action == "adopt" else extensions.checkpoint
            value = extensions.invoke_action(operation, workspace, command_id=key, **args)
        elif action == "install":
            source = args.pop("source_path", None)
            if not isinstance(source, str) or not source:
                raise PackageError("Installation requires source_path")
            from .knowledge_access import source_path
            try:
                path = source_path(source, workspace, directory, gateway=gateway)
            except ValueError as exc:
                raise PackageError(str(exc)) from exc
            value = extensions.invoke_action(extensions.install, workspace, path, command_id=key, **args)
        elif action == "uninstall":
            value = extensions.invoke_action(extensions.uninstall, workspace, gateway=gateway, command_id=key, **args)
        else:
            value = _runtime_view(extensions.invoke_action(gateway.control_extension, action, command_id=key, **args))
        if action in {"install", "install_bundle", "source_install", "adopt", "checkpoint"}:
            value = {field: value[field] for field in ("kind", "name", "revision", "path", "relative_to")}
            _installation_location(value, directory)
    except ExtensionExecutionError as exc:
        error, value = True, {"error": exc.error["code"], "message": str(exc), "details": exc.error["details"]}
    except PackageConflict as exc:
        error, value = True, {"error": "conflict", "message": str(exc)}
    except PackageUnavailable as exc:
        error, value = True, {"error": "extension_source_failed", "message": str(exc)}
    except PackageError as exc:
        error, value = True, {"error": "invalid_request", "message": str(exc)}
    except (TypeError, ValueError, KeyError) as exc:
        raise RuntimeError("Extension operation failed") from exc
    return {"tool_call_id": call["tool_call_id"], "is_error": error,
            "content": [{"type": "text", "text": json.dumps(value, ensure_ascii=False)}]}
