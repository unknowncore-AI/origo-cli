"""Research environment descriptions reuse ordinary package and resource owners."""
from __future__ import annotations

from copy import deepcopy
import json
from pathlib import Path, PurePosixPath
from urllib.parse import quote, urlsplit


SYSTEMS = {
    "seedenv": {
        "repository": "EnvFoundry/SeedEnv",
        "catalogue_files": {"environment": "src/seedenv/data/environment.json"},
        "display_name": "SeedEnv",
        "description": "Scientific Basics and Scientific Writing: prepare and reuse research software, methods and manuscript templates.",
        "descriptions": {"zh-CN": "科研基础与科研写作：准备和复用软件、方法与文稿模板。"},
    },
    "hss-research": {
        "repository": "EnvFoundry/HSS",
        "catalogue_files": {"manifest": "plugin.json"},
        "display_name": "HSS", "distribution": "repository",
        "description": "Humanities and social sciences: research design, sources, analysis and writing.",
        "descriptions": {"zh-CN": "人文与社会科学：研究设计、资料、分析与写作。"},
    },
    "iop-lab": {
        "repository": "EnvFoundry/IOP", "prefix": "iop-v",
        "catalogue_files": {"environment": "src/ai4instruments/iop/connector/environment.json"},
        "display_name": "IOP",
        "description": "Physical instruments and laboratory experiments.",
        "descriptions": {"zh-CN": "仪器控制、实验执行、数据采集；部署本机 IOP 或连接已有实验室。"},
    },
    "optics-photonics": {
        "repository": "EnvFoundry/Optics-Photonics-AI-Lab", "prefix": "optics-v",
        "catalogue_files": {"manifest": "connect/agentic-research-os/plugin.json"},
        "display_name": "Optics-Photonics-AI-Lab",
        "description": "Optics and photonics research software and computation.",
        "descriptions": {"zh-CN": "光学与光子学计算、科学软件查找、后台仿真与结果读取。"},
    },
}


def catalogue_presentation(software):
    spec = SYSTEMS[software]
    return {"en": {"summary": spec["description"]},
            **{language: {"summary": text} for language, text in spec["descriptions"].items()}}


def software_for_url(url):
    """Recognize the publisher's current and previous catalogue entry URLs."""
    if not isinstance(url, str):
        return None
    try:
        parsed = urlsplit(url)
    except ValueError:
        return None
    if parsed.hostname not in {"github.com", "www.github.com"} or parsed.query or parsed.fragment:
        return None
    path = parsed.path.strip("/").removesuffix(".git").casefold()
    for name, spec in SYSTEMS.items():
        repository = spec["repository"].casefold()
        if path == repository or path == repository + "/tree/main/connect/agentic-research-os":
            return name
    return None


def software_identity(value):
    """Recognize retained publisher/source identity, never an installed alias."""
    locator = value.get("_locator", {})
    if locator.get("type") == "research_software" and locator.get("software") in SYSTEMS:
        return locator["software"]
    for candidate in (value.get("homepage"), value.get("url"), locator.get("repository")):
        software = software_for_url(candidate)
        if software:
            return software
        if not isinstance(candidate, str):
            continue
        try:
            parsed = urlsplit(candidate)
        except ValueError:
            continue
        if parsed.hostname not in {"github.com", "www.github.com"}:
            continue
        # A directly imported release still belongs to its publisher, even
        # though its install operation did not use the built-in catalogue.
        parts = parsed.path.strip("/").split("/")
        if len(parts) > 3 and parts[2:4] == ["releases", "download"]:
            return software_for_url("https://github.com/" + "/".join(parts[:2]))
    # Publisher archives can omit a homepage. Read their authored plugin name
    # and service declaration, not the user's installation name in a receipt.
    name = value.get("name")
    servers = value.get("mcpServers")
    if isinstance(name, str) and name in SYSTEMS and isinstance(servers, dict) and servers:
        return name
    return None


def environment_metadata(value):
    """Project a declaration; packages, execution bindings and assets stay in place.

    An optional manifest ``environment`` object groups existing
    ``execution_environments`` (id/version, optional backend_id) and ``resources``
    (kind/title, path or exact object/version ref). It has no independent runtime
    status. Paths use the same workspace URI or execution-node paths as tools.
    """
    result = {}
    declared = value.get("environment")
    if isinstance(declared, dict):
        result["environment"] = deepcopy(declared)
    software = software_identity(value)
    if software:
        result.setdefault("environment", {})
        result["display_name"] = next((value[key].strip() for key in ("display_name", "displayName", "title")
                                       if isinstance(value.get(key), str) and value[key].strip()),
                                      SYSTEMS[software]["display_name"])
        homepage = value.get("homepage")
        result["homepage"] = (homepage if isinstance(homepage, str) and homepage.strip()
                              and software_for_url(homepage) != software
                              else "https://github.com/" + SYSTEMS[software]["repository"])
        home_variable = {"seedenv": "SEEDENV_HOME", "optics-photonics": "OPTICS_HOME"}.get(software)
        if home_variable:
            servers = value.get("mcpServers", {})
            if isinstance(servers, dict):
                for server in servers.values():
                    home = server.get("env", {}).get(home_variable) if isinstance(server, dict) else None
                    resource = data_resource(home)
                    if resource:
                        add_resource(result["environment"], resource)
                        break
    return result


def data_resource(home, *, workspace_root=None, ssh_host=None):
    if not isinstance(home, str) or not home.strip():
        return None
    if ssh_host:
        return {"kind": "data", "uri": "ssh://" + ssh_host + "/" + quote(home.lstrip("/"), safe="/~")}
    if home == "${WORKSPACE_ROOT}":
        home = "workspace:///"
    elif home.startswith("${WORKSPACE_ROOT}/"):
        home = "workspace:///" + home.removeprefix("${WORKSPACE_ROOT}/")
    elif workspace_root and Path(home).is_absolute():
        try:
            home = "workspace:///" + Path(home).relative_to(workspace_root).as_posix()
        except ValueError:
            pass
    return {"kind": "data", "path": home}


def iop_resource(profile, *, workspace_root=None):
    if profile.get("mode") == "remote":
        endpoint = profile.get("endpoint")
        return {"kind": "service", "uri": endpoint} if isinstance(endpoint, str) and endpoint else None
    return data_resource(profile.get("home"), workspace_root=workspace_root,
                         ssh_host=profile.get("host") if profile.get("mode") == "ssh" else None)


def add_resource(environment, resource):
    resources = environment.setdefault("resources", [])
    if not isinstance(resources, list):
        return
    for existing in resources:
        if existing == resource:
            return
        if (isinstance(existing, dict) and isinstance(resource, dict)
                and existing.get("kind") == resource.get("kind") and existing.get("scope") == resource.get("scope")
                and any(resource.get(key) and existing.get(key) == resource[key] for key in ("path", "uri"))):
            return
    resources.append(resource)


def installed_metadata(value, root, *, software=None, workspace_root=None):
    """Old installations expose their actual lab without rewriting their package."""
    result = environment_metadata(value)
    software = software or software_identity(value)
    environment = result.get("environment")
    if environment is not None and workspace_root:
        package_location = data_resource(str(root), workspace_root=workspace_root)["path"]
        resources = environment.get("resources", [])
        if isinstance(resources, list):
            environment["resources"] = []
            for resource in resources:
                relative = resource.get("package_path") if isinstance(resource, dict) else None
                if isinstance(relative, str) and relative:
                    resource.pop("path", None)
                    part = PurePosixPath(relative)
                    if not (part.is_absolute() or ".." in part.parts or "\\" in relative or ":" in relative):
                        path = (root / relative).resolve()
                        if path.is_relative_to(root.resolve()) and path.exists():
                            resource["path"] = data_resource(str(path), workspace_root=workspace_root)["path"]
                elif isinstance(resource, dict) and isinstance(resource.get("path"), str) and resource["path"].strip():
                    path = resource["path"]
                    for prefix in ("${PACKAGE_ROOT}", "${PLUGIN_ROOT}", "${CLAUDE_PLUGIN_ROOT}"):
                        if path == prefix or path.startswith(prefix + "/"):
                            path = str(root / path[len(prefix):].lstrip("/"))
                            break
                    resource = {**resource, "path": data_resource(path, workspace_root=workspace_root)["path"]}
                add_resource(environment, resource)
            package_resources = any(isinstance(resource, dict) and (
                "package_path" in resource or isinstance(resource.get("path"), str) and (
                    resource["path"] == package_location or resource["path"].startswith(package_location + "/")))
                for resource in environment["resources"])
        else:
            package_resources = False
    else:
        package_resources = False
    if software and environment is not None and workspace_root and not package_resources:
        try:
            manifest_path = root / "plugin.json"
            manifest = json.loads(manifest_path.read_text(encoding="utf-8")) if manifest_path.stat().st_size <= 65536 else {}
            if not isinstance(manifest, dict):
                manifest = {}
            declared = manifest.get("skills", [])
            if isinstance(declared, str):
                declared = [declared]
            if isinstance(declared, dict):
                declared = list(declared.values())
            for value in declared if isinstance(declared, list) else []:
                relative = value if isinstance(value, str) else value.get("path", "") if isinstance(value, dict) else ""
                path = (root / relative).resolve()
                if relative and path.is_relative_to(root.resolve()) and path.exists():
                    resource = data_resource(str(path), workspace_root=workspace_root)
                    add_resource(environment, {**resource, "kind": "skills", "title": PurePosixPath(relative).name or "Skills"})
            if manifest_path.is_file():
                add_resource(environment, {**data_resource(str(manifest_path), workspace_root=workspace_root),
                                          "kind": "configuration", "title": "MCP / Plugin"})
        except (OSError, ValueError, TypeError):
            pass
    if software != "iop-lab" or environment is None:
        return result
    profile_path = root / "connection.json"
    if profile_path.is_file():
        try:
            profile = json.loads(profile_path.read_text(encoding="utf-8"))
        except (OSError, ValueError):
            return result
        if isinstance(profile, dict):
            resource = iop_resource(profile, workspace_root=workspace_root)
            if resource:
                add_resource(result["environment"], resource)
    return result
