"""Read-only extension actions for the existing Main external-tools bridge."""
from __future__ import annotations

import json
from pathlib import Path
import sqlite3
from typing import TYPE_CHECKING

from .packages import ExtensionStore, PackageConflict, PackageError, _identity

if TYPE_CHECKING:
    from aros_protocol import ToolCall, ToolResult, ToolSpec

READ_PAGE_BYTES = 8192
MAX_READ_PAGE_BYTES = 32768


EXTENSIONS_TOOL: ToolSpec = {
    "name": "extensions",
    "description": (
        "Find installed methods with catalog(kind=skill, query=keywords), including Skills inside plugins. "
        "Read a guide with the catalog's read arguments, or kind/name from ref and path from entrypoint. "
        "Follow its package-relative resources. "
        "Use the returned file location to locate same-package scripts while keeping the research working directory. "
        "discover(environment=true) lists installed research environments with their methods, services and resources; "
        "catalog(environment=true, kind=skill) finds their methods. discover shows package details and previews; list_files lists resources. "
        "The first Skill/plugin read selects a complete package version for this Run; later reads keep it. "
        "An explicit revision selects another version for that read. "
        "Continue at next_offset; pass token as expected_token when supplied. "
        "Execute scripts with the execution tools, and connected services with mcp."
    ),
    "input_schema": {
        "type": "object",
        "properties": {
            "action": {"type": "string", "enum": ["catalog", "discover", "list_files", "read"]},
            "kind": {"type": "string", "enum": ["skill", "mcp", "plugin"]},
            "environment": {"type": "boolean",
                            "description": "catalog/discover: true selects research environments and their capabilities; false selects other packages."},
            "query": {"type": ["string", "null"],
                      "description": "Catalog only: match all words against installed names and descriptions, then paginate."},
            "name": {"type": "string", "description": "Exact installed package name; discover accepts kind and name together."},
            "path": {"type": "string", "description": "Package-relative POSIX path; required for read."},
            "revision": {"type": ["string", "null"]},
            "ref": {"type": "object",
                    "description": "list_files/read: a package ref as returned by this tool or supplied in context; it carries kind, name and revision."},
            "offset": {"type": "integer", "minimum": 0},
            "limit": {"type": "integer", "minimum": 1,
                      "description": f"Up to 100 catalog entries or packages, 1000 directory entries. File reads default to {READ_PAGE_BYTES} bytes, at most {MAX_READ_PAGE_BYTES} bytes per page."},
            "expected_token": {"type": ["string", "null"]},
        },
        "required": ["action"], "additionalProperties": False,
    },
}

ACTION_ARGUMENTS = {
    "catalog": {"kind", "offset", "limit", "query", "environment"},
    "discover": {"kind", "name", "offset", "limit", "environment"},
    "list_files": {"kind", "name", "revision", "ref", "path", "offset", "limit"},
    "read": {"kind", "name", "revision", "ref", "path", "offset", "limit", "expected_token"},
}


def action_arguments(action, arguments, accepted, declared):
    args = {key: value for key, value in arguments.items()
            if key in accepted or key not in declared or (value is not None and value != "")}
    unsupported = set(args) - accepted
    if unsupported:
        raise PackageError(f"unsupported arguments for extensions {action}: {', '.join(sorted(unsupported))}")
    return args


def handle_extension_call(root: str | Path, call: ToolCall, *,
                          working_root: str | Path | None = None, run_id: str | None = None,
                          declared_fields=None) -> ToolResult:
    """Use an application-resolved root; never take a root or scope from model arguments."""
    error = False
    try:
        if call.get("name") != EXTENSIONS_TOOL["name"]:
            raise PackageError("expected an extensions tool call")
        if not isinstance(call.get("arguments"), dict):
            raise PackageError("arguments must be an object")
        args = dict(call["arguments"])
        action = args.pop("action", None)
        if not isinstance(action, str) or action not in ACTION_ARGUMENTS:
            raise PackageError("action must be catalog, discover, list_files or read")
        args = action_arguments(action, args, ACTION_ARGUMENTS[action],
                                EXTENSIONS_TOOL["input_schema"]["properties"] if declared_fields is None else declared_fields)
        if "ref" in args:
            ref = args.pop("ref")
            if not isinstance(ref, dict) or not ref.keys() <= {"kind", "name", "revision"}:
                raise PackageError("ref must be a package ref: kind, name and revision")
            for key, value in ref.items():
                if args.setdefault(key, value) != value:
                    raise PackageError(f"{key} differs from ref")
        required = set() if action in {"catalog", "discover"} else {"kind", "name"}
        if action == "read":
            required.add("path")
        if not required <= args.keys():
            raise PackageError("missing required arguments: " + ", ".join(sorted(required - args.keys())))
        if "environment" in args and not isinstance(args["environment"], bool):
            raise PackageError("environment must be a boolean")
        for key in args.keys() - {"offset", "limit", "environment"}:
            if key in {"revision", "expected_token", "query"} and args[key] is None:
                continue
            if not isinstance(args[key], str):
                raise PackageError(f"{key} must be a string")
        if "kind" in args and args["kind"] not in {"skill", "mcp", "plugin"}:
            raise PackageError("kind must be skill, mcp or plugin")
        if "name" in args:
            if "kind" not in args:
                raise PackageError("Exact package discovery requires kind")
            _identity(args["kind"], args["name"])
        if action == "read" and type(args.get("limit", READ_PAGE_BYTES)) is int:
            # Frozen callers may still request the older, larger page size.
            # Return a smaller page with its ordinary continuation instead.
            args["limit"] = min(args.get("limit", READ_PAGE_BYTES), MAX_READ_PAGE_BYTES)
        maximum = {"catalog": 100, "discover": 100, "list_files": 1000, "read": MAX_READ_PAGE_BYTES}[action]
        ExtensionStore._page(args.get("offset", 0), args.get("limit", 1), maximum)
        root = Path(root)
        if action in {"catalog", "discover"} and not (root / "extensions.sqlite3").exists():
            value = {"items": [], "next_offset": None}
        else:
            selected = run_id is not None and action in {"read", "list_files"} and args.get("kind") in {"skill", "plugin"}
            if selected and not (root / "extensions.sqlite3").exists():
                raise PackageError("package or revision is not installed")
            store = ExtensionStore(root, working_root=working_root, read_only=not selected, create_working=False)
            try:
                operation = {"catalog": store.catalog, "discover": store.discover,
                             "list_files": store.list_files, "read": store.read}[action]
                value = operation(**args, **({"run_id": run_id} if selected else {}))
            finally:
                store.close()
        pages = [value] if action == "read" else [item.get("preview") for item in value.get("items", [])]
        for page in pages:
            if page is not None and isinstance(page.get("text"), str):
                page.pop("data_base64", None)
    except PackageConflict as exc:
        error, value = True, {"error": "conflict", "message": str(exc)}
    except PackageError as exc:
        error, value = True, {"error": "invalid_request", "message": str(exc)}
    except (OSError, sqlite3.DatabaseError):
        error, value = True, {"error": "store_unavailable", "message": "Extension store is unavailable"}
    return {"tool_call_id": call["tool_call_id"], "is_error": error,
            "content": [{"type": "text", "text": json.dumps(value, ensure_ascii=False)}]}
