"""Planning estimates only; provider usage remains the authority for billing."""
from functools import lru_cache
import json
import os
from pathlib import Path
import sys
import warnings


@lru_cache(maxsize=1)
def _encoding():
    try:
        import tiktoken
    except ModuleNotFoundError as error:
        if error.name != "tiktoken":
            raise
        warnings.warn("Install the Research dependencies in this interpreter. Without tiktoken, "
                      "UTF-8 byte estimates can exclude recent history.", RuntimeWarning)
        return None
    # The CLI normally supplies this location. The installed Python entry point
    # can also run directly, without the supervisor's environment.
    configured = os.environ.get("TIKTOKEN_CACHE_DIR")
    legacy = os.environ.get("DATA_GYM_CACHE_DIR")
    if configured or (legacy and configured is None):
        return tiktoken.get_encoding("o200k_base")
    prefix = Path(sys.prefix)
    cache = prefix.parent / "python" / "tokenizer-cache"
    if prefix.name != "venv" or not (prefix.parent / "bin" / "origo").is_file() or not cache.is_dir():
        return tiktoken.get_encoding("o200k_base")
    os.environ["TIKTOKEN_CACHE_DIR"] = legacy or str(cache)
    try:
        return tiktoken.get_encoding("o200k_base")
    finally:
        if configured is None:
            os.environ.pop("TIKTOKEN_CACHE_DIR", None)
        else:
            os.environ["TIKTOKEN_CACHE_DIR"] = configured


def text_size(text):
    encoding = _encoding()
    return len(encoding.encode_ordinary(text)) if encoding else len(text.encode("utf-8"))


def summary_counter():
    return text_size if _encoding() is not None else None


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
