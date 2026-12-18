"""Discover published research systems without installing their runtimes on browse."""
from __future__ import annotations

import json
import os
from pathlib import Path, PurePosixPath
import re
import shutil
import subprocess
import sys
import tempfile
import tomllib

from .packages import PackageError
from .release_packages import archive_root, public_release
from .source_catalog import RepositoryCatalog
from .source_metadata import presentation_metadata
from .source_repositories import RepositoryCache, metadata_unavailable
from .source_packages import materialize
from .research_environments import SYSTEMS, add_resource, catalogue_presentation, data_resource, environment_metadata, iop_resource, software_for_url


def catalogue(source_id):
    return [({"name": name, "kind": "plugin", "publisher": "EnvFoundry",
              "homepage": "https://github.com/" + spec["repository"],
              "url": "https://github.com/" + spec["repository"],
              "display_name": spec["display_name"], "description": spec["description"],
              "environment": {"presentation": catalogue_presentation(name)}},
             {"type": "research_software", "software": name}) for name, spec in SYSTEMS.items() if name == source_id]


def discover(source_id, fetch_json, *, repository_cache):
    info, locator = catalogue(source_id)[0]
    spec = SYSTEMS[source_id]
    if "prefix" in spec:
        locator = resolve(locator, fetch_json, repository_cache=repository_cache, refresh=True)
    paths = spec["catalogue_files"]
    selected = RepositoryCatalog(repository_cache).files(
        {"repository": "https://github.com/" + spec["repository"], "ref": locator.get("release", "main")},
        [*paths.values(), *([] if "release" in locator else ["pyproject.toml"])], refresh=True)
    files = selected["files"]
    if "release" not in locator:
        if "pyproject.toml" not in files:
            raise PackageError("research software has no published project metadata")
        project = tomllib.loads(files["pyproject.toml"].decode("utf-8")).get("project")
        if not isinstance(project, dict) or not isinstance(project.get("version"), str) or not project["version"]:
            raise PackageError("research software project metadata has no version")
        locator = {**locator, "version": project["version"]}
    locator = {**locator, "repository": selected["repository"], "ref": selected["revision"]}
    summary = info.pop("environment")["presentation"]
    manifest = files.get(paths.get("manifest"))
    if manifest is not None:
        value = json.loads(manifest)
        if not isinstance(value, dict):
            raise PackageError("research software manifest must be an object")
        info.update(presentation_metadata(value))
        if isinstance(value.get("description"), str):
            info["description"] = value["description"]
    environment = files.get(paths.get("environment"))
    if environment is not None:
        info["environment"] = json.loads(environment)
        if not isinstance(info["environment"], dict):
            raise PackageError("research environment metadata must be an object")
    if info["description"] == spec["description"] and "presentation" not in info.get("environment", {}):
        info.setdefault("environment", {})["presentation"] = summary
    info["version"] = locator["version"]
    return [(info, locator)]


def resolve(locator, fetch_json, *, repository_cache=None, refresh=False):
    if locator.get("release") or locator.get("ref"):
        return locator
    spec = SYSTEMS[locator["software"]]
    if locator["software"] == "seedenv" or spec.get("distribution") == "repository":
        selected = RepositoryCatalog(repository_cache).files(
            {"repository": "https://github.com/" + spec["repository"], "ref": "main"},
            ["pyproject.toml"], refresh=refresh)
        if "pyproject.toml" not in selected["files"]:
            raise PackageError("research software has no published project metadata")
        project = tomllib.loads(selected["files"]["pyproject.toml"].decode("utf-8")).get("project")
        if not isinstance(project, dict) or not isinstance(project.get("version"), str) or not project["version"]:
            raise PackageError("research software project metadata has no version")
        return {**locator, "repository": selected["repository"], "ref": selected["revision"], "version": project["version"]}
    try:
        releases = fetch_json("https://api.github.com/repos/" + spec["repository"] + "/releases?per_page=30")
    except Exception as error:
        if not metadata_unavailable(error):
            raise
        releases = [public_release(spec["repository"])]
    stable = (item for item in releases if not item.get("draft") and not item.get("prerelease")
              and re.fullmatch(re.escape(spec["prefix"]) + r"[0-9]+(?:\.[0-9]+){2}", item["tag_name"]))
    release = max(stable, key=lambda item: tuple(int(part) for part in
                  item["tag_name"].removeprefix(spec["prefix"]).split(".")), default=None)
    if not release:
        raise PackageError("no published stable software release was found")
    assets = {item["name"]: {"type": "archive", "url": item["browser_download_url"],
                             **({"asset_id": item["id"]} if "id" in item else {})}
              for item in release.get("assets", [])}
    return {**locator, "release": release["tag_name"], "version": release["tag_name"].removeprefix(spec["prefix"]), "assets": assets}


def optics_root(cache_root, locator):
    asset_name = "Optics-Photonics-" + locator["version"] + "-ResearchOS.zip"
    if asset_name not in locator["assets"]:
        raise PackageError("the selected optics release has no ResearchOS plugin archive")
    return archive_root(cache_root, locator["assets"][asset_name])


def inspect(cache_root, locator, deployment=None, *, repository_cache=None):
    spec = SYSTEMS[locator["software"]]
    catalog = RepositoryCatalog(repository_cache or RepositoryCache(cache_root))
    selected = {"repository": "https://github.com/" + spec["repository"],
                "ref": locator.get("ref") or locator.get("release")}
    if spec.get("distribution") == "repository" or locator["software"] == "optics-photonics":
        manifest = spec["catalogue_files"]["manifest"]
        info = catalog.package({**selected, "path": str(PurePosixPath(manifest).parent)})
        if not info or info["kind"] != "plugin":
            raise PackageError("the selected research software does not contain a plugin")
        return {**info, "environment": info.get("environment", {})} if locator["software"] == "optics-photonics" else info

    def environment():
        path = spec["catalogue_files"]["environment"]
        content = catalog.files(selected, [path])["files"].get(path)
        value = json.loads(content) if content is not None else {}
        if not isinstance(value, dict):
            raise PackageError("research environment metadata must be an object")
        return value

    if locator["software"] == "seedenv":
        return {"components": ["skill", "mcp"], "unsupported_components": [], "environment": environment(),
                "requirements": [{"name": "data_home", "description": "Optional existing SeedEnv software directory. 可选：已有 SeedEnv 软件目录。",
                                  "required": False, "secret": False}]}
    deployment = deployment or "local"
    if deployment not in {"local", "existing", "remote", "ssh"}:
        raise PackageError("IOP deployment must be local, existing, remote or ssh")
    requirements = [{"name": "deployment", "description": "实验室连接方式。本地指研究执行环境，并非浏览器所在电脑。Laboratory connection; local means the research execution environment, not the browser computer.",
                     "required": True, "default": deployment, "choices": ["local", "existing", "remote", "ssh"]}]
    if deployment == "existing":
        requirements.append({"name": "iop_python", "description": "已有 IOP 的 Python 完整路径。Absolute path to its Python interpreter.", "required": True})
    elif deployment == "ssh":
        requirements.extend([
            {"name": "ssh_host", "description": "已配置的 SSH 主机或 user@host。Configured SSH host or user@host.", "required": True},
            {"name": "remote_iop", "description": "远端 IOP 程序，默认 iop。Remote executable; default iop.", "required": False},
        ])
    elif deployment == "remote":
        requirements.extend([
            {"name": "endpoint", "description": "研究执行环境可访问的 IOP 服务地址，不含 /v1。IOP service origin reachable from the research execution environment, without /v1.", "required": True},
            {"name": "IOP_TOKEN", "description": "实验室服务令牌的已有凭据引用。Existing credential reference for the laboratory service token.", "required": True, "secret": True},
            {"name": "iop_python", "description": "可选：执行环境中已有 IOP 的 Python 路径。留空准备连接客户端。Optional installed IOP Python on the execution host; otherwise prepare the client runtime.", "required": False},
        ])
    if deployment != "remote":
        requirements.append({"name": "lab_home", "description": "可选：已有实验室的数据目录。留空沿用默认目录。Optional existing laboratory data directory.", "required": False})
    connectors = [asset for filename, asset in locator.get("assets", {}).items()
                  if re.fullmatch(r"IOP-Connect-[0-9.]+\.zip", filename)]
    return {"components": ["skill", "mcp"], "unsupported_components": [], "environment": environment() if len(connectors) == 1 else {},
            "requirements": [{"secret": False, **field} for field in requirements]}


def export_seedenv(store, locator, destination, name):
    source = RepositoryCache(store.root / ".sources", workspace=store.working_root).snapshot(locator)["root"]
    with tempfile.TemporaryDirectory(prefix="seedenv-export-", dir=destination.parent) as temporary:
        generated = Path(temporary) / "plugin"
        command = [sys.executable, "-B", "-c",
                   "import sys; sys.path.insert(0, sys.argv[1]); from seedenv.hosts import export_plugin; export_plugin(sys.argv[2])",
                   str(source / "src"), str(generated)]
        try:
            result = subprocess.run(command, stdin=subprocess.DEVNULL, capture_output=True, text=True,
                                    encoding="utf-8", timeout=60, creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
                                    env={**os.environ, "PYTHONUTF8": "1", "PYTHONIOENCODING": "utf-8"})
        except (OSError, subprocess.TimeoutExpired) as error:
            raise PackageError("SeedEnv plugin export failed: " + str(error)) from error
        if result.returncode:
            raise PackageError("SeedEnv plugin export failed: " + result.stderr[-2000:])
        materialize(generated, destination, name)
        if (source / "LICENSE").is_file():
            shutil.copy2(source / "LICENSE", destination / "LICENSE")


def install(store, locator, destination, name, configuration):
    configuration = configuration or {}
    if locator["software"] == "seedenv":
        export_seedenv(store, locator, destination, name)
    elif SYSTEMS[locator["software"]].get("distribution") == "repository":
        source = RepositoryCache(store.root / ".sources", workspace=store.working_root).snapshot(locator)["root"]
        materialize(source, destination, name, configuration=configuration)
    elif locator["software"] == "optics-photonics":
        materialize(optics_root(store.root / ".sources", locator), destination, name, configuration=configuration)
    else:
        from .iop_deployment import prepare_plugin
        prepare_plugin(store, locator, destination, name, configuration)
    manifest_path = destination / "plugin.json"
    manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
    home_variable = {"seedenv": "SEEDENV_HOME", "optics-photonics": "OPTICS_HOME"}.get(locator["software"])
    if home_variable:
        data_home = configuration.get("data_home") or (
            "${WORKSPACE_ROOT}/System/software/seedenv" if locator["software"] == "seedenv"
            else "${WORKSPACE_ROOT}/System/state/optics-photonics/" + name)
        if not Path(data_home).is_absolute() and not data_home.startswith("${"):
            data_home = "${WORKSPACE_ROOT}/" + Path(data_home).as_posix()
    for server in manifest.get("mcpServers", {}).values():
        environment = server.setdefault("env", {})
        if home_variable:
            environment[home_variable] = data_home
        environment.setdefault("PYTHONUTF8", "1")
        environment.setdefault("PYTHONIOENCODING", "utf-8")
    spec = SYSTEMS[locator["software"]]
    metadata = environment_metadata({**manifest, "_locator": {"type": "research_software", "software": locator["software"]}})
    manifest.update({key: metadata[key] for key in ("display_name", "homepage")})
    if not isinstance(manifest.get("description"), str) or not manifest["description"].strip():
        manifest["description"] = spec["description"]
        manifest.setdefault("descriptions", dict(spec["descriptions"]))
        manifest.setdefault("environment", {}).setdefault("presentation", catalogue_presentation(locator["software"]))
    environment = manifest.setdefault("environment", {})
    if home_variable:
        resource = data_resource(data_home, workspace_root=store.working_root)
    elif locator["software"] == "iop-lab":
        profile = json.loads((destination / "connection.json").read_text(encoding="utf-8"))
        resource = iop_resource(profile, workspace_root=store.working_root)
    else:
        resource = None
    if resource:
        add_resource(environment, resource)
    manifest_path.write_text(json.dumps(manifest, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")


def configuration_defaults(store, locator, installed):
    """Upgrading a connector must retain its laboratory rather than switch hosts."""
    if not installed:
        return {}
    root = store._package("plugin", installed["ref"]["name"], None)[1]
    home_variable = {"seedenv": "SEEDENV_HOME", "optics-photonics": "OPTICS_HOME"}.get(locator["software"])
    if home_variable:
        manifest = json.loads((root / "plugin.json").read_text(encoding="utf-8"))
        for server in manifest.get("mcpServers", {}).values():
            home = server.get("env", {}).get(home_variable)
            if home:
                return {"data_home": home}
        return {}
    if locator["software"] != "iop-lab":
        return {}
    if not (root / "connection.json").is_file():
        # A generic repository plugin may only declare `iop mcp` on PATH.
        # Ask for its actual installation instead of silently creating a new lab.
        return {"deployment": "existing"}
    profile = json.loads((root / "connection.json").read_text(encoding="utf-8"))
    if profile["mode"] == "ssh":
        return {"deployment": "ssh", "ssh_host": profile["host"],
                "remote_iop": profile["remote_iop"], "lab_home": profile.get("home", "")}
    if profile["mode"] == "remote":
        variable = profile["credential"]["env"]
        manifest = json.loads((root / "plugin.json").read_text(encoding="utf-8"))
        reference = next((server["env_refs"][variable]["reference"]
                          for server in manifest.get("mcpServers", {}).values()
                          if variable in server.get("env_refs", {})), "env:" + variable)
        return {"deployment": "remote", "endpoint": profile["endpoint"],
                "iop_python": profile["python"], "IOP_TOKEN": reference}
    if profile["mode"] != "local":
        raise PackageError("keep this laboratory's existing connection configuration; automatic upgrade supports local, remote and SSH profiles")
    from .iop_deployment import process_path
    managed = process_path(profile["python"]).is_relative_to(process_path(store.working_root) / "System/software/iop")
    return {"deployment": "local" if managed else "existing", "iop_python": profile["python"],
            "lab_home": profile.get("home", "")}

