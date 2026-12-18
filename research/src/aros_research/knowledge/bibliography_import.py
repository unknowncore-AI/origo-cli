"""Advance a frozen bibliography import through its existing item commands."""
from __future__ import annotations

import base64
from hashlib import sha256
import json

from ..database import local_path
from ..storage.sql import json_array_length
from ._storage import encoded, identity, normalize_scope, operation_lock
from . import bibliography_formats as formats
from .client import UniverseConflict


PAGE_SIZE = 50


def _cursor(key, source, offset):
    return base64.urlsafe_b64encode(encoded([key, source, offset]).encode()).decode().rstrip("=")


def _offset(cursor, key, source):
    if cursor is None:
        return 0
    try:
        saved_key, saved_source, offset = json.loads(base64.urlsafe_b64decode(cursor + "=" * (-len(cursor) % 4)))
        if saved_key != key or saved_source != source or type(offset) is not int or offset < 0:
            raise ValueError
    except (TypeError, ValueError):
        raise ValueError("Invalid cursor for this bibliography import") from None
    return offset


def _prepare(bibliography, scope, command_id, key, format, text, source_name, cursor, check):
    row = bibliography.db.execute("SELECT request_json,plan_json FROM knowledge_bibliography_commands WHERE key=:key",
                                  {"key": key}).fetchone()
    digest = sha256(text.encode("utf-8")).hexdigest() if text is not None else None
    if row:
        request = json.loads(row["request_json"])
        if (request.get("action") != "import_records" or request.get("format") != format
                or (digest is not None and digest != request["text_sha256"])
                or (source_name is not None and source_name != request["source_name"])):
            raise UniverseConflict("conflict", "This command_id was already used for different bibliographic input")
        return request, json.loads(row["plan_json"])
    if cursor is not None:
        raise ValueError("The bibliography import cursor has no saved import in this scope")
    if text is None:
        raise ValueError("text is required to start a bibliography import")
    records = formats.parse(text, format, validate=False)
    request = {"action": "import_records", "format": format, "source_name": source_name, "text_sha256": digest}
    check()
    source = bibliography.universe.publish(command_id="bibliography-import:" + key, scope=scope,
        kind="bibliography_import", title=source_name or "References." + formats.EXTENSIONS[format],
        text=text, media_type=formats.MEDIA_TYPES[format], metadata={"format": format})
    check()
    plan = {"source_ref": source["ref"], "total": len(records)}
    with bibliography.db.transaction(write=True, owner=("knowledge-bibliography-import", key)):
        bibliography._command(scope, command_id, request)
        bibliography.db.execute("UPDATE knowledge_bibliography_commands SET plan_json=:plan WHERE key=:key",
                                {"plan": encoded(plan), "key": key})
        for start in range(0, len(records), PAGE_SIZE):
            bibliography.db.executemany("""INSERT INTO knowledge_bibliography_import_items(command_key,ordinal,record_json)
                VALUES(:key,:ordinal,:record)""", ({"key": key, "ordinal": ordinal, "record": encoded(records[ordinal])}
                    for ordinal in range(start, min(start + PAGE_SIZE, len(records)))))
    return request, plan


def _processed(db, key, total):
    row = db.execute("""SELECT ordinal FROM knowledge_bibliography_import_items
        WHERE command_key=:key AND child_command_key IS NULL AND error_json IS NULL
        ORDER BY ordinal LIMIT 1""", {"key": key}).fetchone()
    return row["ordinal"] if row else total


def _status(db, key, total, processed):
    if processed < total:
        return "pending"
    receipt = db.execute("SELECT result_json FROM knowledge_bibliography_commands WHERE key=:key", {"key": key}).fetchone()
    if receipt["result_json"]:
        return json.loads(receipt["result_json"])["status"]
    conflicts = json_array_length(db.dialect, "c.result_json", "conflicts")
    issue = db.execute(f"""SELECT 1 FROM knowledge_bibliography_import_items i
        LEFT JOIN knowledge_bibliography_commands c ON c.key=i.child_command_key
        WHERE i.command_key=:key AND (i.error_json IS NOT NULL OR {conflicts}>0) LIMIT 1""", {"key": key}).fetchone()
    status = "partial" if issue else "completed"
    with db.transaction(write=True, owner=("knowledge-bibliography-import", key)):
        db.execute("UPDATE knowledge_bibliography_commands SET result_json=:result WHERE key=:key",
                   {"result": encoded({"status": status}), "key": key})
    return status


def _item(bibliography, scope, command_id, key, request, plan, row, check):
    if row["error_json"]:
        return None, False, [json.loads(row["error_json"])["message"]]
    if row["child_command_key"]:
        receipt = json.loads(row["receipt_json"])
        return bibliography.read(receipt["ref"], scope=scope), receipt.get("created", False), receipt.get("conflicts", [])
    item_command = command_id + ":item:" + str(row["ordinal"])
    check()
    try:
        record = json.loads(row["record_json"])
        if record.get("error"):
            raise ValueError(record["error"])
        # Existing file-import commands froze normalized CSL; Zotero keeps its own input shape.
        record = {**record, "csl": formats.normalize_csl(record["csl"])}
        result = bibliography._import_record(scope=scope, command_id=item_command, record=record,
            source=plan["source_ref"], source_name=request["source_name"], format=request["format"])
    except (UniverseConflict, ValueError) as error:
        check()
        with bibliography.db.transaction(write=True, owner=("knowledge-bibliography-import", key)):
            bibliography.db.execute("""UPDATE knowledge_bibliography_import_items SET error_json=:error
                WHERE command_key=:key AND ordinal=:ordinal""",
                {"key": key, "ordinal": row["ordinal"], "error": encoded({"message": str(error)})})
        return None, False, [str(error)]
    check()
    with bibliography.db.transaction(write=True, owner=("knowledge-bibliography-import", key)):
        bibliography.db.execute("""UPDATE knowledge_bibliography_import_items SET child_command_key=:child
            WHERE command_key=:key AND ordinal=:ordinal""",
            {"key": key, "ordinal": row["ordinal"], "child": identity([scope, item_command])})
    return result


def import_records(bibliography, *, scope, command_id, format, text=None, source_name=None, cursor=None, limit=None):
    scope = normalize_scope(scope)
    if not isinstance(command_id, str) or not command_id.strip():
        raise ValueError("command_id is required")
    if format not in formats.MEDIA_TYPES:
        raise ValueError("Unknown bibliography format")
    if text is not None and not isinstance(text, str):
        raise ValueError("text must be a string")
    if limit is not None and (type(limit) is not int or not 1 <= limit <= PAGE_SIZE):
        raise ValueError("Bibliography import page limit must be between 1 and 50")
    key = identity([scope, command_id])
    directory = local_path(bibliography.knowledge.state_path).with_suffix(".bibliography")
    with operation_lock(bibliography.knowledge.state_path, directory / (key + ".import.lock"),
                        "knowledge-bibliography-import", key) as check:
        request, plan = _prepare(bibliography, scope, command_id, key, format, text, source_name, cursor, check)
        total, source = plan["total"], plan["source_ref"]
        start = _offset(cursor, key, source)
        processed = _processed(bibliography.db, key, total)
        if start > processed:
            raise ValueError("Bibliography import cursor skips unprocessed records")
        end = min(total, start + (limit or PAGE_SIZE)) if limit is not None or cursor is not None else total
        items, issues, imported, reused = [], [], 0, 0
        for batch in range(start, end, PAGE_SIZE):
            rows = bibliography.db.execute("""SELECT i.ordinal,i.record_json,i.child_command_key,i.error_json,
                c.result_json AS receipt_json FROM knowledge_bibliography_import_items i
                LEFT JOIN knowledge_bibliography_commands c ON c.key=i.child_command_key
                WHERE i.command_key=:key AND i.ordinal>=:start AND i.ordinal<:end ORDER BY i.ordinal LIMIT :limit""",
                {"key": key, "start": batch, "end": end, "limit": PAGE_SIZE}).fetchall()
            for row in rows:
                entry, created, conflicts = _item(bibliography, scope, command_id, key, request, plan, row, check)
                if entry is not None:
                    items.append(entry)
                    imported += int(created)
                    reused += int(not created)
                issues.extend({"index": row["ordinal"], "message": message} for message in conflicts)
        processed = _processed(bibliography.db, key, total)
        return {"source_ref": source, "items": items, "imported": imported, "reused": reused, "issues": issues,
                "status": _status(bibliography.db, key, total, processed), "total": total, "processed": processed,
                "next_cursor": _cursor(key, source, end) if end < total else None}
