"""One extension API for the user's space and existing Session entry points."""
from __future__ import annotations

from . import extensions


def _arguments(action, arguments):
    from aros_extensions import PackageError
    from .extension_actions import EXTENSIONS_TOOL, OPERATIONS

    if not isinstance(action, str):
        raise PackageError("action must be a string")
    fields = (OPERATIONS["install"]["fields"] | {"configuration"} if action == "upload_install"
              else OPERATIONS.get(action, {}).get("fields", set()))
    unexpected = arguments.keys() - fields
    if unexpected:
        raise PackageError("Unexpected extension arguments: " + ", ".join(sorted(unexpected)))
    kinds = {str: "string", int: "integer", bool: "boolean", dict: "object", list: "array", type(None): "null"}
    properties = EXTENSIONS_TOOL["input_schema"]["properties"]
    for name, value in arguments.items():
        expected = properties[name]["type"]
        expected = [expected] if isinstance(expected, str) else expected
        if kinds.get(type(value)) not in expected:
            raise PackageError(f"{name} must be {' or '.join(expected)}")
    return arguments


def dispatch(app, workspace, method, query, payload, command_id):
    from .api import ApiError
    from aros_extensions import PackageConflict, PackageUnavailable

    try:
        if method == "GET":
            action = query.get("action", ["discover"])[0]
            if action == "bundled":
                include_descriptions = query.get("include_descriptions", ["false"])[0]
                if include_descriptions not in {"true", "false"}:
                    raise ApiError(400, "invalid_request", "include_descriptions must be true or false")
                return extensions.bundled_catalog(workspace, include_descriptions=include_descriptions == "true")
            if action == "runtime":
                return {"items": app.gateway.extension_runtime()}
            if action == "upload_inspect":
                from .extension_uploads import inspect
                return inspect(workspace, source_path=query.get("source_path", [""])[0])
            if action in extensions.SOURCE_READ_ACTIONS:
                args = {key: values[0] for key, values in query.items() if key != "action"}
                if "limit" in args:
                    args["limit"] = int(args["limit"])
                for key in ("environment", "refresh", "include_catalogue"):
                    if key in args:
                        if args[key] not in {"true", "false"}:
                            raise ApiError(400, "invalid_request", f"{key} must be true or false")
                        args[key] = args[key] == "true"
                return extensions.invoke_action(extensions.source_action, workspace,
                                                {"action": action, **args}, gateway=app.gateway)
            if action not in {"discover", "catalog", "list_files", "read"}:
                raise ApiError(400, "invalid_request", "Unknown extension content operation")
            args = {key: values[0] for key, values in query.items() if key != "action"}
            for key in ("offset", "limit"):
                if key in args:
                    args[key] = int(args[key])
            if "environment" in args:
                if args["environment"] not in {"true", "false"}:
                    raise ApiError(400, "invalid_request", "environment must be true or false")
                args["environment"] = args["environment"] == "true"
            return extensions.extension_action(workspace, {"action": action, **args})

        if method != "POST":
            raise ApiError(405, "method_not_allowed", "Extensions support GET and POST")
        args = dict(payload)
        action = args.pop("action", None)
        args = _arguments(action, args)
        if command_id is not None and not isinstance(command_id, str):
            raise ApiError(400, "invalid_request", "command_id must be a string")
        if action in {"activate", "disable", "unregister"}:
            if set(args) != {"kind", "name", "revision"}:
                raise ApiError(400, "invalid_request", "Extension execution needs kind, name and revision")
            return extensions.invoke_action(app.gateway.control_extension, action, command_id=command_id, **args)
        if not command_id:
            raise ApiError(400, "invalid_request", "Extension installation or removal needs a command_id")
        if action in extensions.SOURCE_WRITE_ACTIONS:
            return extensions.invoke_action(extensions.source_action, workspace, {"action": action, **args},
                                            command_id=command_id, gateway=app.gateway)
        if action == "uninstall":
            return extensions.invoke_action(extensions.uninstall, workspace, gateway=app.gateway, command_id=command_id, **args)
        if action == "install_bundle":
            return extensions.invoke_action(extensions.install_bundle, workspace, command_id=command_id, **args)
        if action == "install":
            return extensions.invoke_action(extensions.install, workspace, command_id=command_id, **args)
        if action == "upload_install":
            from .extension_uploads import install
            return extensions.invoke_action(install, workspace, command_id=command_id, **args)
        if action in {"adopt", "checkpoint"}:
            operation = extensions.adopt if action == "adopt" else extensions.checkpoint
            return extensions.invoke_action(operation, workspace, command_id=command_id, **args)
        raise ApiError(400, "invalid_request", "Unknown extension management operation")
    except PackageConflict as exc:
        raise ApiError(409, "conflict", str(exc)) from exc
    except PackageUnavailable as exc:
        raise ApiError(502, "extension_source_failed", str(exc)) from exc
    except TypeError as exc:
        raise RuntimeError("Extension operation failed") from exc
