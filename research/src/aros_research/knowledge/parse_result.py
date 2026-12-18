from bisect import bisect_right
import re


_PAIR = re.compile(r"[\ud800-\udbff][\udc00-\udfff]")
_INVALID_TEXT = re.compile(r"[\x00\ud800-\udfff]")


def normalize_result(value):
    replaced = 0
    original_text = value.get("text", "")
    pair_ends = [match.end() for match in _PAIR.finditer(original_text)]

    def normalize(item):
        nonlocal replaced
        if isinstance(item, str):
            if not _INVALID_TEXT.search(item):
                return item
            item = _PAIR.sub(lambda match: chr(0x10000 + ((ord(match[0][0]) - 0xD800) << 10)
                                              + ord(match[0][1]) - 0xDC00), item)
            item, count = _INVALID_TEXT.subn("\ufffd", item)
            replaced += count
            return item
        if isinstance(item, list):
            return [normalize(child) for child in item]
        if isinstance(item, dict):
            return {normalize(key): normalize(child) for key, child in item.items()}
        return item

    result = normalize(value)
    if pair_ends:
        for unit in result.get("units", []):
            for field in ("start", "end"):
                unit[field] -= bisect_right(pair_ends, unit[field])
        if "characters" in result.get("coverage", {}):
            result["coverage"]["characters"] = len(result["text"])
    if replaced:
        if result.get("status") in {"ready", "empty"}:
            result["status"] = "partial"
        message = "Invalid Unicode or NUL characters in extracted text or metadata are shown as U+FFFD; the original source is retained."
        if result.get("error"):
            result["error"]["message"] = result["error"].get("message", "") + " " + message
        else:
            result["error"] = {"code": "invalid_unicode", "message": message}
    return result
