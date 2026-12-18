"""Readable task names from the original request, without a second title store."""
import json


def first_input(dialect, spec):
    if dialect == "postgresql":
        return f"""(SELECT block.value->>'text'
            FROM jsonb_array_elements(CAST({spec} AS jsonb)->'messages')
                WITH ORDINALITY AS message(value,position),
                jsonb_array_elements(message.value->'content') WITH ORDINALITY AS block(value,position)
            WHERE message.value->>'role'='user' AND block.value->>'type'='text'
                AND length(trim(block.value->>'text'))>0
            ORDER BY message.position,block.position LIMIT 1)"""
    return f"""(SELECT json_extract(block.value,'$.text')
        FROM json_each({spec},'$.messages') AS message,
            json_each(message.value,'$.content') AS block
        WHERE json_extract(message.value,'$.role')='user' AND json_extract(block.value,'$.type')='text'
            AND length(trim(json_extract(block.value,'$.text')))>0
        ORDER BY CAST(message.key AS INTEGER),CAST(block.key AS INTEGER) LIMIT 1)"""


def title(text):
    if not isinstance(text, str):
        return None
    try:
        request = json.loads(text)
    except ValueError:
        request = text
    if isinstance(request, dict):
        request = request.get("question") or request.get("title")
    if not isinstance(request, str) or not request.strip():
        return None
    value = " ".join(request.split())
    return value if len(value) <= 160 else value[:157].rstrip() + "..."
