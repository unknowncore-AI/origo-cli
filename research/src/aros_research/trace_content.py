"""Readable provider text without copying opaque protocol fields into trace."""
import json


def _text(value):
    return value if isinstance(value, str) else ""


def _native(block):
    data = block.get("data")
    if not isinstance(data, dict):
        return "", ""
    provider = block.get("provider")
    if provider == "anthropic":
        if data.get("type") == "thinking":
            return "", _text(data.get("thinking"))
        if data.get("type") == "text":
            return _text(data.get("text")), ""
    elif provider == "openai_responses":
        if data.get("type") == "reasoning":
            reasoning = [_text(part.get("text")) for part in data.get("content") or []
                         if part.get("type") == "reasoning_text"]
            summary = [_text(part.get("text")) for part in data.get("summary") or []
                       if part.get("type") == "summary_text"]
            if any(summary):
                reasoning.append("## Provider reasoning summary\n\n" + "\n\n".join(filter(None, summary)))
            return "", "\n\n".join(filter(None, reasoning))
        if data.get("type") in {"output_text", "text"}:
            return _text(data.get("text")), ""
        if data.get("type") == "refusal":
            return _text(data.get("refusal")), ""
    elif provider == "gemini":
        text = _text(data.get("text"))
        return ("", text) if data.get("thought") is True else (text, "")
    elif provider == "bedrock_converse":
        reasoning = data.get("reasoningContent", {}).get("reasoningText", {})
        return _text(data.get("text")), _text(reasoning.get("text"))
    return "", ""


def blocks_text(blocks):
    parts = []
    for block in blocks or []:
        if block.get("type") == "text":
            parts.append(_text(block.get("text")))
        elif block.get("type") in {"image", "audio", "file"}:
            uri = (block.get("source") or {}).get("uri")
            if uri:
                parts.append(f"[{block['type']}]({uri})")
            parts.append(_text(block.get("transcript")))
        elif block.get("type") == "native":
            parts.append(_native(block)[0])
    return "\n\n".join(filter(None, parts))


def message_reasoning(message):
    extensions = message.get("provider_extensions") or {}
    parts = [_text(extensions.get(key)) for key in ("reasoning_content", "reasoning", "thinking")]
    for block in message.get("content") or []:
        if block.get("type") == "native":
            parts.append(_native(block)[1])
    return "\n\n".join(filter(None, parts))


def event_payload(data):
    payload = data.get("data")
    if isinstance(payload, str):
        try:
            payload = json.loads(payload)
        except ValueError:
            return {}
    return payload if isinstance(payload, dict) else {}


def reasoning_delta(data):
    """Keep supplied plaintext even when an attempt disconnects before a reply."""
    payload = event_payload(data)
    choices = payload.get("choices") or []
    if choices:
        message = choices[0].get("delta") or choices[0].get("message") or {}
        return message_reasoning({"provider_extensions": message})
    delta = payload.get("delta") or {}
    if isinstance(delta, dict):
        if delta.get("type") == "thinking_delta":
            return _text(delta.get("thinking"))
        if isinstance(delta.get("reasoningContent"), dict):
            return _text(delta["reasoningContent"].get("text"))
    if payload.get("type") in {"response.reasoning_text.delta", "response.reasoning_summary_text.delta"}:
        return _text(delta)
    if payload.get("type") == "content_block_start":
        return _native({"provider": "anthropic", "data": payload.get("content_block")})[1]
    if data.get("provider") == "ollama":
        return _text((payload.get("message") or {}).get("thinking"))
    if data.get("provider") == "gemini":
        candidates = payload.get("candidates") or []
        parts = (candidates[0].get("content") or {}).get("parts", []) if candidates else []
        return "".join(_text(part.get("text")) for part in parts if part.get("thought") is True)
    return ""


def input_text(messages, version):
    lines = [f"# Context {version}", ""]
    tools = {}
    for ordinal, message in enumerate(messages, 1):
        role = message.get("role", "message").title()
        if message.get("tool_call_id") in tools:
            role += " · " + tools[message["tool_call_id"]]
        lines.extend([f"## {ordinal}. {role}", ""])
        reasoning = message_reasoning(message)
        if reasoning:
            lines.extend(["### Provider reasoning", "", reasoning, ""])
        text = blocks_text(message.get("content"))
        if text:
            lines.extend([text, ""])
        for call in message.get("tool_calls") or []:
            tools[call["tool_call_id"]] = call["name"]
            lines.extend([f"### {call['name']}", "", "```json",
                          json.dumps(call["arguments"], ensure_ascii=False, indent=2), "```", ""])
    return "\n".join(lines)
