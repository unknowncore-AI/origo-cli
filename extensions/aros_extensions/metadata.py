"""Read package metadata without loading Markdown bodies or package resources."""
from __future__ import annotations

import json

import yaml

from .source_metadata import presentation_metadata


MAX_METADATA_BYTES = 65536


def read_metadata(stream, filename, *, include_skills=False):
    """Return only descriptive fields; malformed metadata never hides the package."""
    try:
        if filename.endswith(".json"):
            raw = stream.read(MAX_METADATA_BYTES + 1)
            if len(raw) > MAX_METADATA_BYTES:
                return {"metadata_status": "too_large"}
            value = json.loads(raw)
        elif filename.endswith(".md"):
            first = stream.readline(MAX_METADATA_BYTES + 1)
            if first.removeprefix(b"\xef\xbb\xbf").rstrip(b"\r\n") != b"---":
                return {"metadata_status": "missing"}
            remaining = MAX_METADATA_BYTES - len(first)
            header = []
            while True:
                line = stream.readline(remaining + 1)
                if len(line) > remaining:
                    return {"metadata_status": "too_large"}
                if not line:
                    return {"metadata_status": "invalid"}
                if line.rstrip(b"\r\n") in {b"---", b"..."}:
                    break
                header.append(line)
                remaining -= len(line)
            value = yaml.safe_load(b"".join(header).decode("utf-8"))
        else:
            return {"metadata_status": "missing"}
    except (ValueError, UnicodeError, RecursionError, yaml.YAMLError):
        return {"metadata_status": "invalid"}
    if value is None:
        value = {}
    if not isinstance(value, dict):
        return {"metadata_status": "invalid"}
    fields = {}
    invalid = False
    for source, target in (("name", "display_name"), ("description", "description")):
        text = value.get(source)
        if isinstance(text, str) and text.strip():
            fields[target] = text.strip()
        elif text is not None and not isinstance(text, str):
            invalid = True
    localized = value.get("descriptions")
    if isinstance(localized, dict):
        texts = {language: text.strip() for language, text in localized.items()
                 if isinstance(language, str) and 0 < len(language) <= 16 and isinstance(text, str) and 0 < len(text.strip()) <= 1024}
        if texts:
            fields["descriptions"] = dict(list(texts.items())[:8])
    elif localized is not None:
        invalid = True
    if filename.endswith(".json"):
        fields.update({key: field for key, field in presentation_metadata(value).items() if not key.startswith("_")})
        servers = value.get("mcpServers", {})
        if isinstance(servers, dict):
            fields["has_mcp_services"] = bool(servers) or "connection" in value
    described = any(key != "has_mcp_services" for key in fields)
    result = {**fields, "metadata_status": "invalid" if invalid else "available" if described else "missing"}
    if include_skills:
        sources, errors = [], []

        def declaration(item):
            if isinstance(item, str) and item.strip():
                sources.append(item.strip())
            elif isinstance(item, dict):
                paths = [item[key] for key in ("path", "entrypoint") if key in item]
                if paths and all(isinstance(path, str) and path.strip() for path in paths) and len(set(paths)) == 1:
                    sources.append(paths[0].strip())
                else:
                    errors.append("a Skill declaration requires one package-relative path or entrypoint")
            else:
                errors.append("a Skill declaration must be a path or an object with a path")

        declared = value.get("skills")
        if declared is None:
            pass
        elif isinstance(declared, (str, list)):
            for item in declared if isinstance(declared, list) else [declared]:
                declaration(item)
        elif isinstance(declared, dict):
            if "path" in declared or "entrypoint" in declared:
                declaration(declared)
            else:
                for item in declared.values():
                    declaration(item)
        else:
            errors.append("plugin skills must be a path, declaration list or named declaration map")
        result["_skill_sources"] = sources
        result["_skill_sources_only"] = value.get("skill_discovery") == "declared"
        result["_skill_declaration_errors"] = errors
    return result
