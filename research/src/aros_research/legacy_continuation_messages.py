"""Lossless supported canonical-message conversion at an offline v08 boundary."""
from copy import deepcopy
import json
import mimetypes

from .legacy_continuation_source import digest


def tool_call(call, call_id):
    old_id = call.get("call_id") or call.get("id") or call.get("tool_call_id")
    function = call.get("function", call)
    if not old_id or not function.get("name") or "arguments" not in function:
        raise ValueError("Original tool call identity, name and arguments are required")
    arguments = function["arguments"]
    if isinstance(arguments, str):
        arguments = json.loads(arguments)
    return {"tool_call_id": call_id(old_id), "provider_call_id": old_id,
            "name": function["name"], "arguments": deepcopy(arguments)}


def content(value):
    if value is None:
        return []
    if isinstance(value, str):
        return [{"type": "text", "text": value}]
    if not isinstance(value, list):
        raise ValueError("Unsupported canonical message content; original record retained")
    result = []
    for block in value:
        kind = block.get("type")
        if kind == "text" and isinstance(block.get("text"), str):
            result.append({"type": "text", "text": block["text"]})
            continue
        if kind == "image_url":
            data = block["image_url"]
            uri = data["url"] if isinstance(data, dict) else data
            native_kind = "image"
            fallback = mimetypes.guess_type(uri.split("?", 1)[0])[0] or "image/png"
        elif kind == "file" and "file" in block:
            data = block["file"]
            uri = data.get("file_data")
            native_kind = "file"
            fallback = mimetypes.guess_type(data.get("filename", ""))[0] or "application/octet-stream"
        elif kind in {"image", "audio", "file"} and "source" in block and "uri" in block["source"]:
            result.append(deepcopy(block))
            continue
        else:
            raise ValueError(f"Unsupported canonical media block {kind!r}; original record retained")
        if not isinstance(uri, str) or not uri.startswith(("data:", "https://", "http://")):
            raise ValueError("Media needs its saved inline content or original URL, not an old mutable host path")
        media_type = uri[5:].split(";", 1)[0].split(",", 1)[0] if uri.startswith("data:") else fallback
        item = {"type": native_kind, "source": {"asset_id": "v08-media-" + digest(uri),
                "uri": uri, "media_type": media_type}}
        if native_kind == "image" and isinstance(data, dict) and data.get("detail"):
            item["detail"] = data["detail"]
        result.append(item)
    return result


def canonical(row, key, call_id):
    role = row.get("role")
    if role not in {"user", "system", "developer", "assistant", "tool"}:
        raise ValueError(f"Unsupported original message role {role!r}; original record retained")
    result = {"message_id": key, "role": role, "content": content(row.get("content"))}
    extensions = deepcopy(row.get("provider_extensions") or {})
    if "reasoning_content" in row:
        extensions["reasoning_content"] = row["reasoning_content"]
    if row.get("anthropic_content_blocks"):
        # Native Anthropic blocks include their own text/tool_use sequence.
        # Keep it once, with signatures; do not duplicate it as plain text.
        result["content"] = [{"type": "native", "provider": "anthropic", "data": deepcopy(b)}
                             for b in row["anthropic_content_blocks"]]
    if extensions:
        result["provider_extensions"] = extensions
    if row.get("tool_calls"):
        result["tool_calls"] = [tool_call(call, call_id) for call in row["tool_calls"]]
    if role == "tool":
        if not row.get("tool_call_id"):
            raise ValueError("Original tool result lacks its call identity")
        result["tool_call_id"] = call_id(row["tool_call_id"])
    return result
