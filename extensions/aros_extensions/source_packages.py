"""Read published package layouts and preserve their reusable components."""
from __future__ import annotations

import json
from pathlib import Path
import re
import shutil

from .metadata import MAX_METADATA_BYTES
from .packages import PackageError
from .source_metadata import presentation_metadata, skill_metadata


MANIFESTS = ("plugin.json", ".claude-plugin/plugin.json", ".codex-plugin/plugin.json", "manifest.json")
MARKETS = (".agents/plugins/marketplace.json", ".claude-plugin/marketplace.json", "marketplace.json")
HOST_COMPONENTS = ("hooks", "agents", "commands", "lspServers", "workflows", "monitors", "channels", "apps", "outputStyles", "experimental")


def read_json(path):
    try:
        if path.stat().st_size > 8 * 1024 * 1024:
            raise PackageError("extension metadata exceeds 8 MiB")
        return json.loads(path.read_text(encoding="utf-8-sig"))
    except (OSError, ValueError) as error:
        raise PackageError(f"cannot read extension metadata {path.name}: {error}") from error


def child(root, relative):
    path = (root / relative).resolve()
    if not path.is_relative_to(root.resolve()):
        raise PackageError("extension component is outside its package")
    return path


def package_info(root, declaration=None):
    """Metadata only; Skill bodies are read by the ordinary package reader."""
    declaration = declaration or {}
    if (root / "SKILL.md").is_file() and not declaration.get("skills"):
        interface = root / "agents/openai.yaml"
        interface_yaml = None
        if interface.is_file():
            with interface.open("rb") as stream:
                interface_yaml = stream.read(MAX_METADATA_BYTES + 1)
        with (root / "SKILL.md").open("rb") as stream:
            value = skill_metadata(stream.read(MAX_METADATA_BYTES + 1), interface_yaml)
        declared = presentation_metadata(declaration)
        if "icon_url" in declared or "_icon_path" in declared:
            value.pop("icon_url", None)
            value.pop("_icon_path", None)
        return {**value, **declared, "kind": "skill", "name": value.get("name", root.name),
                "components": [{"kind": "skill", "path": "SKILL.md"}],
                "requirements": [], "unsupported_components": []}
    manifest = next((read_json(root / name) for name in MANIFESTS if (root / name).is_file()), {})
    manifest = plugin_manifest(manifest, declaration)
    if not manifest and not any((root / name).is_file() for name in (".mcp.json", "mcp.json")):
        return None
    skills = set()
    for relative in skill_paths(manifest):
        path = child(root, relative)
        candidates = [path] if path.name == "SKILL.md" else [path / "SKILL.md", *path.glob("*/SKILL.md")]
        for candidate in candidates:
            if candidate.is_file():
                skills.add(candidate.relative_to(root).as_posix())
    files = {name for name in (*MANIFESTS, "hooks/hooks.json", ".app.json", ".lsp.json") if (root / name).is_file()}
    documents = {name: read_json(child(root, name)) for name, required in mcp_files(manifest).items()
                 if required or child(root, name).is_file()}
    return plugin_info(root.name, manifest, skills, files, documents, declared_skills=bool(declaration.get("skills")))


def plugin_manifest(manifest, declaration=None):
    declaration = declaration or {}
    if not isinstance(manifest, dict):
        raise PackageError("plugin manifest must be an object")
    manifest = {**manifest, **{k: v for k, v in declaration.items() if k not in {"source", "strict"}}}
    source = declaration.get("source")
    if isinstance(source, dict) and source.get("source") == "local":
        source = source.get("path")
    if source in (".", "./") and "skills" in declaration:
        manifest["skill_discovery"] = "declared"
    return manifest


def skill_paths(manifest):
    paths = [] if manifest.get("skill_discovery") == "declared" else ["skills"]
    declared = manifest.get("skills", [])
    if isinstance(declared, str):
        declared = [declared]
    if isinstance(declared, dict):
        declared = list(declared.values())
    for item in declared:
        if isinstance(item, dict):
            item = item.get("path", item.get("entrypoint"))
        if isinstance(item, str):
            paths.append(item)
    return paths


def mcp_files(manifest):
    files = {".mcp.json": False, "mcp.json": False}
    declared = manifest.get("mcpServers", {})
    for value in declared if isinstance(declared, list) else [declared]:
        if isinstance(value, str) and value.endswith(".json"):
            files[value] = True
    return files


def plugin_info(package_name, manifest, skills, files, documents, *, declared_skills=False):
    servers, unsupported = {}, []
    for filename in (".mcp.json", "mcp.json"):
        if filename in documents:
            value = documents[filename]
            servers.update(value.get("mcpServers", value))
    declared_servers = manifest.get("mcpServers", {})
    for value in declared_servers if isinstance(declared_servers, list) else [declared_servers]:
        if isinstance(value, str):
            if value.endswith(".json"):
                value = documents[value]
                value = value.get("mcpServers", value)
            else:
                unsupported.append("MCP bundle: " + value)
                continue
        if isinstance(value, dict):
            servers.update(value)
    if "connection" in manifest:
        servers.setdefault("default", manifest["connection"])
    supported_servers = {}
    for name, config in servers.items():
        if not isinstance(config, dict):
            raise PackageError(f"MCP server {name} must be an object")
        transport = config.get("type", config.get("transport", "http" if "url" in config else "stdio"))
        if transport not in {"stdio", "http", "streamable-http", "streamable_http"}:
            unsupported.append(f"MCP {name}: {transport}")
        elif any(key in config for key in ("headersHelper",)):
            unsupported.append(f"MCP {name}: headersHelper")
        else:
            supported_servers[name] = config
    unsupported.extend(key for key in HOST_COMPONENTS if manifest.get(key))
    for relative, label in (("hooks/hooks.json", "hooks"), (".app.json", "apps"), (".lsp.json", "lspServers")):
        if relative in files and label not in unsupported:
            unsupported.append(label)
    if manifest.get("extensions"):
        unsupported.extend("extensions." + key for key in manifest["extensions"])
    requirements = sorted(set(re.findall(r"\$\{([A-Z_][A-Z0-9_]*)\}", json.dumps(supported_servers)))
                          - {"PACKAGE_ROOT", "PLUGIN_ROOT", "CLAUDE_PLUGIN_ROOT", "WORKSPACE_ROOT", "RESEARCH_PYTHON"})
    kind = "plugin" if skills or any(name in files for name in MANIFESTS[:3]) or declared_skills else "mcp"
    return {**presentation_metadata(manifest), "kind": kind, "name": manifest.get("name", package_name), "description": manifest.get("description", ""),
            "has_mcp_services": bool(supported_servers),
            "version": manifest.get("version"), "components": [*({"kind": "skill", "path": path} for path in sorted(skills)),
                *({"kind": "mcp", "name": name} for name in supported_servers)],
            "requirements": [{"name": name, "description": "Environment credential reference", "required": False, "secret": True} for name in requirements],
            "unsupported_components": unsupported, "_manifest": manifest, "_servers": supported_servers}


def materialize(root, destination, name, declaration=None, configuration=None):
    info = package_info(root, declaration)
    if info is None:
        raise PackageError("source has no Skill or plugin package")
    shutil.copytree(root, destination, ignore=shutil.ignore_patterns(".git", "__pycache__", "*.pyc", "*.pyo"))
    if info["kind"] != "skill":
        if not info["components"] and "environment" not in info:
            raise PackageError("this plugin has no reusable Skills or MCP servers")
        manifest = {**info["_manifest"], "name": name}
        # Native consumers already understand this one package manifest. Preserve
        # author files in the copied tree; only the root loading view is normalized.
        manifest["mcpServers"] = _configure_servers(info["_servers"], configuration or {})
        if info["kind"] == "plugin":
            manifest["skills"] = sorted({str(Path(item["path"]).parent) for item in info["components"] if item["kind"] == "skill"})
        target = destination / ("plugin.json" if info["kind"] == "plugin" else "manifest.json")
        target.write_text(json.dumps(manifest, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    return info


def _configure_servers(servers, configuration):
    from .registry import _secret
    servers = json.loads(json.dumps(servers).replace("${PLUGIN_ROOT}", "${PACKAGE_ROOT}"))
    for server in servers.values():
        for field in ("env", "headers"):
            for key, value in list(server.get(field, {}).items()):
                if not isinstance(value, str):
                    continue
                matches = list(re.finditer(r"\$\{([A-Z_][A-Z0-9_]*)\}", value))
                selected = [match for match in matches if match[1] in configuration]
                if not selected:
                    continue
                if len(selected) != 1 or selected[0].end() != len(value):
                    raise PackageError(f"{key} requires one credential reference at the end of its value")
                match = selected[0]
                reference = _secret(configuration[match[1]], value[:match.start()])
                if field == "env":
                    if reference["prefix"]:
                        raise PackageError("environment credentials cannot have a prefix")
                    server["env"].pop(key)
                    server.setdefault("env_refs", {})[key] = reference
                else:
                    server["headers"][key] = reference
        for key, value in list(server.get("headers", {}).items()):
            if isinstance(value, str) and "${" not in value and not value.startswith(("env:", "connection:")):
                existing = server.setdefault("static_headers", {})
                if any(name.casefold() == key.casefold() for name in existing):
                    raise PackageError(f"MCP header {key} is declared twice")
                existing[key] = value
                server["headers"].pop(key)
    return servers


def repository_packages(snapshot):
    """Discover declared marketplace entries and ordinary Skill directories."""
    root = child(snapshot["root"], snapshot.get("path", ""))
    found, paths = [], set()
    for filename in MARKETS:
        if (root / filename).is_file():
            market = read_json(root / filename)
            for item in market.get("plugins", []):
                if not isinstance(item, dict):
                    continue
                source = item.get("source")
                if isinstance(source, str) or isinstance(source, dict) and source.get("source") == "local":
                    path = source if isinstance(source, str) else source.get("path", "")
                    package = child(root, path)
                    info = package_info(package, item)
                    if info:
                        relative = package.relative_to(snapshot["root"]).as_posix()
                        found.append((info, {"path": relative, "declaration": item}))
                        paths.add(relative)
                elif isinstance(source, dict):
                    found.append(({**presentation_metadata(item), "name": item["name"], "description": item.get("description", ""), "kind": "plugin", "version": item.get("version")},
                                  {"remote_source": source, "declaration": item}))
            break
    direct = package_info(root)
    if direct:
        relative = root.relative_to(snapshot["root"]).as_posix()
        if relative not in paths:
            found.append((direct, {"path": relative}))
            paths.add(relative)
    for pattern in ("skills/*/SKILL.md", "skills/*/*/SKILL.md", "*/SKILL.md"):
        for marker in sorted(root.glob(pattern)):
            relative = marker.parent.relative_to(snapshot["root"]).as_posix()
            if relative not in paths:
                found.append((package_info(marker.parent), {"path": relative}))
                paths.add(relative)
    return found
