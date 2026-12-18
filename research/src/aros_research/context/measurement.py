"""Planning estimates only; provider usage remains the authority for billing."""
from functools import lru_cache
import json


@lru_cache(maxsize=1)
def _encoding():
    try:
        import tiktoken
    except ImportError:
        return None
    return tiktoken.get_encoding("o200k_base")


def text_size(text):
    encoding = _encoding()
    return len(encoding.encode(text, disallowed_special=())) if encoding else len(text.encode("utf-8"))


def measure(value):
    native = False

    def content_view(block):
        nonlocal native
        kind = block.get("type")
        if isinstance(kind, str) and kind in {"image", "audio", "file", "native"}:
            native = True
            return {"type": kind, "capacity": "unknown",
                    **({"transcript": block["transcript"]} if "transcript" in block else {})}
        return block

    view = {**value, "messages": [
        {**{key: item for key, item in message.items() if key not in {"content", "message_id"}},
         "content": [content_view(block) for block in message.get("content", [])]}
        for message in value.get("messages", [])]}
    text = json.dumps(view, ensure_ascii=False, sort_keys=True, separators=(",", ":"))
    return {"tokens": text_size(text), "measure": "estimated" if _encoding() else "utf8_byte_estimate",
            "text_bytes": len(text.encode("utf-8")), "native_tokens": None if native else 0}


def needs_initial_refresh(spec, *, messages=None, measurement=None):
    from .capacity import input_limit
    finalization = spec.get("finalization") or {}
    policy = None if finalization.get("close_at_working_target") else spec.get("context_policy")
    limit, _ = input_limit(spec["model"], policy)
    if limit is None:
        return False
    if measurement is None:
        measurement = measure({"messages": spec["messages"] if messages is None else messages,
                               "tools": spec.get("tools", [])})
    return measurement.get("tokens") is not None and measurement["tokens"] >= limit
