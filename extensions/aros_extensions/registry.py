"""Translate MCP Registry metadata into ordinary versioned MCP packages.

Discovery only reads metadata. The existing MCP owner launches/connects an
installed package; this module never executes a package or resolves a secret.
"""
from __future__ import annotations

import json
import re
from pathlib import Path
from typing import Any, Callable
from urllib.error import HTTPError, URLError
from urllib.parse import quote, urlencode, urlsplit, urlunsplit
from urllib.request import Request, urlopen

from .packages import PackageError
from .source_metadata import presentation_metadata

OFFICIAL_REGISTRY = "https://registry.modelcontextprotocol.io"
_MAX_RESPONSE = 8 * 1024 * 1024
_VARIABLE = re.compile(r"\{([A-Za-z_][A-Za-z0-9_]*)\}")
_ENV = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*$")


def _http_url(value: str, *, endpoint: bool = False) -> str:
    try:
        parsed = urlsplit(value)
        valid = parsed.scheme in {"https", "http"} and parsed.hostname and not parsed.username and not parsed.password
    except (TypeError, ValueError):
        valid = False
    if not valid or (endpoint and (parsed.query or parsed.fragment)):
        raise PackageError("MCP URL requires HTTP(S) without embedded credentials" + (", query or fragment" if endpoint else ""))
    return value


def _fetch_json(url: str) -> dict[str, Any]:
    _http_url(url)
    request = Request(url, headers={"Accept": "application/json", "User-Agent": "Agentic-Research-OS"})
    try:
        with urlopen(request, timeout=20) as response:
            data = response.read(_MAX_RESPONSE + 1)
        if len(data) > _MAX_RESPONSE:
            raise PackageError("Registry response is too large; use a smaller page")
        value = json.loads(data)
    except HTTPError as error:
        raise PackageError(f"MCP Registry returned HTTP {error.code}") from error
    except (URLError, OSError, UnicodeError, ValueError) as error:
        raise PackageError("MCP Registry metadata could not be read") from error
    if not isinstance(value, dict):
        raise PackageError("MCP Registry response must be a JSON object")
    return value


def _registry_base(url: str) -> str:
    parsed = urlsplit(_http_url(url))
    path = parsed.path.rstrip("/")
    if path.endswith("/v0.1/servers"):
        path = path[:-len("/v0.1/servers")]
    elif path.endswith("/v0.1"):
        path = path[:-len("/v0.1")]
    return urlunsplit((parsed.scheme, parsed.netloc, path, "", ""))


def package_name(server: dict[str, Any]) -> str:
    name = re.sub(r"[^A-Za-z0-9_.-]+", "-", str(server.get("name", "mcp"))).strip("-.")
    return (name or "mcp")[:128]


class RegistrySource:
    def __init__(self, url: str = OFFICIAL_REGISTRY, source_id: str = "mcp-registry",
                 label: str = "MCP Registry", fetch_json: Callable[[str], dict[str, Any]] | None = None):
        self.url = _registry_base(url)
        self.source_id = source_id
        self.label = label
        self.fetch_json = fetch_json or _fetch_json

    def search(self, query: str = "", cursor: str | None = None, limit: int = 30) -> dict[str, Any]:
        if not isinstance(limit, int) or not 1 <= limit <= 100:
            raise PackageError("Registry page size must be in 1..100")
        parameters: dict[str, Any] = {"version": "latest", "limit": limit}
        if query.strip():
            parameters["search"] = query.strip()
        if cursor:
            parameters["cursor"] = cursor
        result = self.fetch_json(f"{self.url}/v0.1/servers?{urlencode(parameters)}")
        if not isinstance(result.get("servers"), list):
            raise PackageError("MCP Registry response is missing servers")
        items = []
        for response in result["servers"]:
            if not isinstance(response, dict):
                continue
            official = response.get("_meta", {}).get("io.modelcontextprotocol.registry/official", {})
            if official.get("status") == "deleted":
                continue
            server = response.get("server")
            if not isinstance(server, dict) or not server.get("name") or not server.get("version"):
                continue
            items.append(self.entry(server))
        metadata = result.get("metadata") or {}
        return {"items": items, "next_cursor": metadata.get("nextCursor") or None}

    def entry(self, server: dict[str, Any]) -> dict[str, Any]:
        name, version = str(server["name"]), str(server["version"])
        exact = f"{self.url}/v0.1/servers/{quote(name, safe='')}/versions/{quote(version, safe='')}"
        return {**presentation_metadata(server), "entry_id": f"registry:{self.url}#{quote(name, safe='')}@{quote(version, safe='')}",
                "name": package_name(server), "description": str(server.get("description", "")),
                "kind": "mcp", "version": version, "url": exact,
                "source": {"source_id": self.source_id, "label": self.label, "url": self.url},
                "_registry": server}


def direct_remote(url: str) -> dict[str, Any]:
    url = _http_url(url, endpoint=True)
    parsed = urlsplit(url)
    name = re.sub(r"[^A-Za-z0-9_.-]+", "-", (parsed.hostname or "remote") + parsed.path).strip("-")
    return {"name": name, "description": f"MCP service at {parsed.hostname}", "version": "remote",
            "remotes": [{"type": "streamable-http", "url": url}]}


def _options(server: dict[str, Any]) -> tuple[list[tuple[str, dict[str, Any], bool]], list[str]]:
    options, unsupported = [], []
    for remote in server.get("remotes", []):
        if remote.get("type") not in {"streamable-http", "streamable_http", "http"}:
            unsupported.append(f"Remote transport {remote.get('type', 'unknown')} is not supported")
            continue
        label = "Remote · " + str(remote.get("url", ""))
        options.append((label, remote, True))
    for package in server.get("packages", []):
        registry = package.get("registryType")
        transport = package.get("transport", {}).get("type")
        if registry not in {"npm", "pypi", "oci"}:
            unsupported.append(f"Package runtime {registry or 'unknown'} is not supported")
        elif transport != "stdio":
            unsupported.append(f"{registry} package requires local {transport or 'unknown'} server supervision")
        else:
            label = f"{registry} · {package.get('identifier', '')}"
            options.append((label, package, False))
    if not options:
        raise PackageError("; ".join(unsupported) or "This MCP entry has no remote endpoint or supported executable package")
    return options, unsupported


def _choose(server: dict[str, Any], configuration: dict[str, Any]) -> tuple[dict[str, Any], bool, list[dict[str, Any]], list[str]]:
    options, unsupported = _options(server)
    choice = configuration.get("connection") or options[0][0]
    selected = next((option for option in options if option[0] == choice), None)
    if selected is None:
        raise PackageError("Select one of this MCP server's available connections")
    requirements = []
    if len(options) > 1:
        requirements.append({"name": "connection", "description": "Connection", "required": False,
                             "secret": False, "default": options[0][0], "choices": [item[0] for item in options]})
    return selected[1], selected[2], requirements, unsupported


def _requirement(key: str, value: dict[str, Any], *, secret: bool = False, required: bool = False) -> dict[str, Any]:
    item: dict[str, Any] = {"name": key, "description": str(value.get("description") or key),
                            "required": bool(value.get("isRequired", required)),
                            "secret": bool(value.get("isSecret", secret))}
    if "default" in value and not item["secret"]:
        item["default"] = str(value["default"])
    if value.get("choices"):
        item["choices"] = [str(choice) for choice in value["choices"]]
    return item


def _inputs(value: dict[str, Any], key: str, *, secret: bool = False, required: bool = False) -> list[dict[str, Any]]:
    if "value" not in value:
        return [_requirement(key, value, secret=secret, required=required)]
    variables = value.get("variables") or {}
    return [_requirement(name, specification, required=True)
            for name, specification in variables.items()
            if "value" not in specification and "{" + name + "}" in str(value["value"])]


def _argument_key(value: dict[str, Any], index: int, group: str) -> str:
    return str(value.get("valueHint") or value.get("name") or f"{group}_{index + 1}")


def inspect_registry_entry(server: dict[str, Any], configuration: dict[str, Any] | None = None) -> dict[str, Any]:
    configuration = configuration or {}
    selected, remote, requirements, unsupported = _choose(server, configuration)
    if remote:
        variables = selected.get("variables") or {}
        for key, value in variables.items():
            if "{" + key + "}" in selected.get("url", "") and "value" not in value:
                requirements.append(_requirement(key, value, required=True))
        headers = selected.get("headers") or []
        for header in headers:
            requirements.extend(_inputs(header, str(header["name"])))
        if not any(header.get("name", "").casefold() == "authorization" for header in headers):
            requirements.append({"name": "authentication", "description": "Authentication", "required": False,
                                 "secret": False, "default": "none", "choices": ["none", "oauth"]})
    else:
        for group in ("runtimeArguments", "packageArguments"):
            for index, argument in enumerate(selected.get(group, [])):
                requirements.extend(_inputs(argument, _argument_key(argument, index, group)))
        for variable in selected.get("environmentVariables", []):
            requirements.extend(_inputs(variable, str(variable["name"])))
    unique = {}
    for item in requirements:
        if item["name"] in unique and unique[item["name"]] != item:
            raise PackageError(f"Registry uses incompatible definitions for input {item['name']}")
        unique[item["name"]] = item
    return {"requirements": list(unique.values()), "components": ["mcp"], "unsupported_components": unsupported}


def _text(value: Any) -> str:
    if isinstance(value, bool):
        return "true" if value else "false"
    return str(value)


def _secret(value: Any, prefix: str = "") -> dict[str, str]:
    if isinstance(value, dict):
        reference = str(value.get("reference", ""))
        prefix += str(value.get("prefix", ""))
    else:
        reference = str(value)
    match = re.fullmatch(r"\$\{([A-Za-z_][A-Za-z0-9_]*)\}", reference)
    if match:
        reference = "env:" + match[1]
    if not (reference.startswith("connection:") and len(reference) > 11 or
            reference.startswith("env:") and _ENV.fullmatch(reference[4:])):
        raise PackageError("MCP secrets use an existing env:NAME or connection:ID credential reference")
    if any(character in prefix for character in "\r\n\0"):
        raise PackageError("Credential prefix contains a control character")
    return {"reference": reference, "prefix": prefix}


def _resolve(value: dict[str, Any], key: str, configuration: dict[str, Any], *, secret: bool = False,
             required: bool = False) -> str | dict[str, str] | None:
    if "value" not in value:
        result = configuration.get(key, value.get("default"))
        if result in (None, ""):
            if value.get("isRequired", required):
                raise PackageError(f"MCP configuration requires {key}")
            return None
        if value.get("choices") and result not in value["choices"]:
            raise PackageError(f"Choose an available value for {key}")
        return _secret(result) if value.get("isSecret", secret) else _text(result)
    text = str(value["value"])
    replacements: dict[str, str | dict[str, str]] = {}
    for name, specification in (value.get("variables") or {}).items():
        if "{" + name + "}" not in text:
            continue
        resolved = _resolve(specification, name, configuration, required=True)
        if resolved is not None:
            replacements[name] = resolved
    secret_values = [(name, item) for name, item in replacements.items() if isinstance(item, dict)]
    if secret_values:
        if len(secret_values) != 1:
            raise PackageError(f"{key} combines multiple credentials, which this MCP transport cannot represent")
        name, item = secret_values[0]
        marker = "{" + name + "}"
        before, after = text.split(marker, 1)
        if after or any(isinstance(item, dict) for name, item in replacements.items() if "{" + name + "}" in before):
            raise PackageError(f"{key} requires a credential suffix, which this MCP transport cannot represent")
        before = _VARIABLE.sub(lambda match: str(replacements.get(match[1], match[0])), before)
        return {"reference": item["reference"], "prefix": before + item.get("prefix", "")}
    text = _VARIABLE.sub(lambda match: str(replacements.get(match[1], match[0])), text)
    return _secret(text) if value.get("isSecret", secret) else text


def _arguments(values: list[dict[str, Any]], group: str, configuration: dict[str, Any]) -> list[str]:
    result: list[str] = []
    for index, specification in enumerate(values):
        key = _argument_key(specification, index, group)
        selected = configuration.get(key)
        configurations = [{**configuration, key: item} for item in selected] if specification.get("isRepeated") and isinstance(selected, list) else [configuration]
        for current in configurations:
            value = _resolve(specification, key, current)
            if value is None:
                continue
            if isinstance(value, dict):
                raise PackageError(f"Secret command argument {key} requires an environment-based package configuration")
            if specification.get("type") == "named":
                name = specification.get("name")
                if not isinstance(name, str) or not name:
                    raise PackageError("Named package argument is missing its name")
                result.append(name)
            elif specification.get("type") != "positional":
                raise PackageError("Package arguments must be named or positional")
            result.append(value)
    return result


def _connection(server: dict[str, Any], configuration: dict[str, Any]) -> dict[str, Any]:
    selected, remote, _, _ = _choose(server, configuration)
    if remote:
        url = _resolve({"value": selected.get("url", ""), "variables": selected.get("variables", {})}, "url", configuration)
        if not isinstance(url, str):
            raise PackageError("MCP endpoint variables cannot contain credentials")
        config: dict[str, Any] = {"transport": "streamable_http", "url": _http_url(url, endpoint=True)}
        headers, static_headers = {}, {}
        for header in selected.get("headers", []):
            name = str(header["name"])
            value = _resolve(header, name, configuration)
            if isinstance(value, dict):
                headers[name] = value
            elif value is not None:
                static_headers[name] = value
        if headers:
            config["headers"] = headers
        if static_headers:
            config["static_headers"] = static_headers
        authentication = configuration.get("authentication", "none")
        if authentication not in {"none", "oauth"}:
            raise PackageError("Authentication must be none or oauth")
        if authentication == "oauth":
            if any(name.casefold() == "authorization" for name in [*headers, *static_headers]):
                raise PackageError("OAuth cannot be combined with an Authorization header")
            config["oauth"] = {}
        return config
    registry, identifier = selected["registryType"], str(selected.get("identifier", ""))
    if not identifier:
        raise PackageError("Registry package has no identifier")
    version = selected.get("version")
    runtime = selected.get("runtimeHint") or {"npm": "npx", "pypi": "uvx", "oci": "docker"}[registry]
    supported_runtime = {"npm": {"npx"}, "pypi": {"uvx"}, "oci": {"docker", "podman"}}[registry]
    if runtime not in supported_runtime:
        raise PackageError(f"Package runtime {runtime} is not supported for {registry}")
    runtime_args = _arguments(selected.get("runtimeArguments", []), "runtimeArguments", configuration)
    package_args = _arguments(selected.get("packageArguments", []), "packageArguments", configuration)
    env, refs = {}, {}
    for variable in selected.get("environmentVariables", []):
        name = str(variable["name"])
        value = _resolve(variable, name, configuration)
        if isinstance(value, dict):
            refs[name] = value
        elif value is not None:
            env[name] = value
    base = selected.get("registryBaseUrl")
    if registry == "npm":
        pinned = f"{identifier}@{version}" if version else identifier
        args = ["--yes"] + (["--registry", str(base)] if base else []) + runtime_args + [pinned] + package_args
    elif registry == "pypi":
        pinned = f"{identifier}=={version}" if version else identifier
        index = str(base).rstrip("/") if base else ""
        if index in {"https://pypi.org", "https://pypi.python.org"}:
            index += "/simple"
        args = (["--index-url", index] if index else []) + runtime_args + [pinned] + package_args
    else:
        pinned = identifier
        if version and "@" not in identifier and ":" not in identifier.rsplit("/", 1)[-1]:
            pinned += f":{version}"
        args = ["run", "--rm", "-i"] + runtime_args
        for name in [*env, *refs]:
            args.extend(["-e", name])
        args += [pinned] + package_args
    config = {"transport": "stdio", "command": runtime, "args": args, "cwd": "."}
    if env:
        config["env"] = env
    if refs:
        config["env_refs"] = refs
    return config


def materialize_mcp(server: dict[str, Any], directory: str | Path, name: str,
                    configuration: dict[str, Any] | None = None) -> dict[str, Any]:
    configuration = configuration or {}
    connection = _connection(server, configuration)
    manifest = {**presentation_metadata(server), "name": name, "version": str(server.get("version", "remote")),
                "description": str(server.get("description", "")), "mcpServers": {"server": connection}}
    destination = Path(directory)
    destination.mkdir(parents=True, exist_ok=True)
    (destination / "manifest.json").write_text(json.dumps(manifest, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    description = str(server.get("description") or server.get("name") or name)
    (destination / "MCP.md").write_text(f"# {server.get('title') or server.get('name') or name}\n\n{description}\n", encoding="utf-8")
    return manifest
