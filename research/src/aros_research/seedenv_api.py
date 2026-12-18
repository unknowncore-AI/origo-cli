from __future__ import annotations

import json
from contextlib import closing
import os
import sqlite3
from pathlib import Path
from urllib.parse import quote

from aros_extensions import PackageConflict, PackageError, PackageUnavailable

from .extensions import _store, extension_root


def _installation(workspace):
    root = extension_root(workspace)
    if not (root / "extensions.sqlite3").is_file():
        return None
    with _store(root, create_working=False) as store:
        offset = 0
        while True:
            page = store.discover(kind="plugin", offset=offset, limit=100)
            for item in page["items"]:
                receipt, package = store._package("plugin", item["ref"]["name"], item["base_revision"])
                if not (package / "seedenv/data/catalog.json").is_file():
                    continue
                manifest = json.loads((package / "plugin.json").read_text(encoding="utf-8"))
                if "seedenv" not in manifest.get("mcpServers", {}):
                    continue
                catalog = json.loads((package / "seedenv/data/catalog.json").read_text(encoding="utf-8"))
                home = manifest.get("mcpServers", {}).get("seedenv", {}).get("env", {}).get(
                    "SEEDENV_HOME", "${WORKSPACE_ROOT}/System/software/seedenv")
                home = Path(home.replace("${WORKSPACE_ROOT}", str(workspace)))
                if not home.is_absolute():
                    home = Path(workspace) / home
                return {"name": receipt["name"], "revision": receipt["revision"],
                        "path": str(package), "home": str(home), "catalog": catalog}
            offset = page.get("next_offset")
            if offset is None:
                return None


def _software(home, catalog):
    database = Path(home) / "state.sqlite3"
    if not database.is_file():
        return []
    components = {entry["id"]: entry for entry in catalog.get("components", [])}
    with closing(sqlite3.connect(database.resolve().as_uri() + "?mode=ro", uri=True, timeout=5)) as db:
        db.row_factory = sqlite3.Row
        rows = db.execute("SELECT component,command,managed,location,prepared_at FROM installations ORDER BY component").fetchall()
    return [{"component": row["component"], "title": components.get(row["component"], {}).get("title", row["component"]),
             "command": json.loads(row["command"]), "managed": bool(row["managed"]),
             "location": row["location"], "prepared_at": row["prepared_at"]} for row in rows]


def _location(workspace, value):
    if not isinstance(value, str) or not Path(value).is_absolute():
        return value
    path = Path(os.path.abspath(value))
    try:
        relative = path.relative_to(Path(workspace).absolute()).as_posix()
    except ValueError:
        return value
    return "workspace:///" + quote(relative, safe="/")


def _result_locations(workspace, view):
    result = view.get("result")
    if not isinstance(result, dict):
        return view
    result = dict(result)
    storage = result.get("storage")
    if isinstance(storage, dict) and "root" in storage:
        result["storage"] = {**storage, "root": _location(workspace, storage["root"])}
    for field in ("actions", "ready", "pending"):
        if isinstance(result.get(field), list):
            result[field] = [{**entry, "location": _location(workspace, entry["location"])}
                             if isinstance(entry, dict) and "location" in entry else entry for entry in result[field]]
    return {**view, "result": result}


def dispatch(app, workspace, method, query, payload, command_id):
    from .api import ApiError

    if method == "GET" and query.get("execution_id"):
        return _result_locations(workspace, app.gateway.seedenv_result(query["execution_id"][0]))
    try:
        installed = _installation(workspace)
        if method == "GET":
            result = {"installed": installed is not None, "home": "System/software/seedenv",
                      **app.gateway.seedenv_result()}
            if installed:
                result.update(package={key: installed[key] for key in ("name", "revision")},
                              catalog=installed["catalog"], home=_location(workspace, installed["home"]))
                try:
                    result["software"] = [{**item, "location": _location(workspace, item["location"])}
                                          for item in _software(installed["home"], installed["catalog"])]
                except (sqlite3.Error, OSError, ValueError) as error:
                    result["software_error"] = str(error)
            return _result_locations(workspace, result)
        if method != "POST":
            raise ApiError(405, "method_not_allowed", "SeedEnv supports GET and POST")
        if set(payload) - {"action", "selections", "options"}:
            raise ApiError(400, "invalid_request", "Unknown SeedEnv preparation fields")
        if not installed:
            raise ApiError(409, "environment_not_installed", "Install SeedEnv before preparing research software")
        if not command_id:
            raise ApiError(400, "invalid_request", "SeedEnv preparation needs a command_id")
        return _result_locations(workspace, app.gateway.seedenv_preparation({**payload, "command_id": command_id,
            "package": installed["path"], "package_revision": installed["revision"], "home": installed["home"]}))
    except ApiError:
        raise
    except PackageConflict as error:
        raise ApiError(409, "conflict", str(error)) from error
    except PackageUnavailable as error:
        raise ApiError(502, "extension_source_failed", str(error)) from error
    except (PackageError, ValueError) as error:
        raise ApiError(400, "invalid_request", str(error)) from error
