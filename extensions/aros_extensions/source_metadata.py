"""Optional upstream presentation metadata, without fetching or inventing assets."""
from __future__ import annotations

from io import BytesIO
from urllib.parse import urlsplit

import yaml

from .research_environments import environment_metadata


def _text(*values):
    return next((value.strip() for value in values if isinstance(value, str) and value.strip()), None)


def _name(value):
    return value.get("name") if isinstance(value, dict) else value


def _icon(value):
    text = _text(value)
    if text is None:
        return {}
    try:
        parsed = urlsplit(text)
        if parsed.scheme in {"https", "http"} and parsed.hostname and not parsed.username and not parsed.password:
            return {"icon_url": text}
        if not parsed.scheme and not parsed.netloc and parsed.path and not parsed.path.startswith("/"):
            return {"_icon_path": text}
    except ValueError:
        pass
    return {}


def presentation_metadata(value: dict, *, interface: dict | None = None) -> dict:
    """Keep declared display fields; relative icons still need an exact source root."""
    value = value if isinstance(value, dict) else {}
    interface = interface if isinstance(interface, dict) else {}
    fields = {
        "display_name": _text(value.get("display_name"), value.get("displayName"), value.get("title"),
                              interface.get("display_name")),
        "publisher": _text(_name(value.get("publisher")), _name(value.get("author"))),
        "homepage": _text(value.get("homepage"), value.get("websiteUrl")),
        "_category": _text(value.get("category"), value.get("_category")),
    }
    result = {key: field for key, field in fields.items() if field is not None}
    icons = value.get("icons")
    candidates = [value.get("icon_url"), value.get("icon")]
    if isinstance(icons, list):
        candidates.extend(item.get("src") for item in icons if isinstance(item, dict))
    candidates.append(value.get("_icon_path"))
    candidates.extend((interface.get("icon_small"), interface.get("icon_large")))
    for candidate in candidates:
        icon = _icon(candidate)
        if icon:
            result.update(icon)
            break
    result.update(environment_metadata(value))
    return result


def skill_metadata(skill_md: bytes, interface_yaml: bytes | None = None) -> dict:
    """Read a Skill's metadata bytes; no package directory or Markdown body is needed."""
    from .metadata import MAX_METADATA_BYTES, read_metadata

    metadata = read_metadata(BytesIO(skill_md), "SKILL.md")
    interface = {}
    if interface_yaml is not None and len(interface_yaml) <= MAX_METADATA_BYTES:
        try:
            value = yaml.safe_load(interface_yaml)
            if isinstance(value, dict) and isinstance(value.get("interface"), dict):
                interface = value["interface"]
        except (ValueError, UnicodeError, RecursionError, yaml.YAMLError):
            pass
    result = presentation_metadata({}, interface=interface)
    if "display_name" in metadata:
        result["name"] = metadata["display_name"]
    result["description"] = _text(metadata.get("description"), interface.get("short_description")) or ""
    return result
