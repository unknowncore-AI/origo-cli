"""Incremental model text from retained source bytes or scientific JSON fields."""
import base64
import codecs


def read_window(universe, record, working, scope):
    """Return one field window; the existing index cursor owns its continuation."""
    media = record["media_type"].split(";", 1)[0].strip().lower()
    structured = record["kind"] == "knowledge_synthesis" and (media == "application/json" or media.endswith("+json"))
    field = working.get("field") or ("body" if media.startswith("text/") or "json" in media else "title")
    next_field = None
    page = None
    if field != "title" and structured:
        selected = universe.search_field(record["ref"], scope=scope,
            ordinal=working.get("field_ordinal", 0), offset=working["byte_offset"], limit=65536)
        page, next_field = selected["field"], selected["next_field"]
        field = page["pointer"] if page is not None else "title"
    elif field == "body":
        page = universe.read(record["ref"], scope=scope, offset=working["byte_offset"], limit=65536)
    if page is not None:
        raw = base64.b64decode(page["data_base64"], validate=True)
        decoder = codecs.getincrementaldecoder("utf-8")(errors="strict")
        try:
            text = decoder.decode(raw, final=page["next_offset"] is None)
            return {"field": field, "text": text, "field_complete": page["next_offset"] is None,
                    "consumed_bytes": len(raw) - len(decoder.getstate()[0]), "next_field": next_field}
        except UnicodeDecodeError:
            if structured:
                raise
            # Non-UTF-8 originals retain title discovery; parsed representations
            # supply their text. This does not mark the original as interpreted.
            working["char_offset"] = working["byte_offset"] = 0
    working["field"] = "title"
    return {"field": "title", "text": record["title"][working["char_offset"]:],
            "field_complete": True, "consumed_bytes": 0, "next_field": None}
