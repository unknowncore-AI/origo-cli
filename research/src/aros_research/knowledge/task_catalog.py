"""Exact result directories over the existing immutable task events."""
import json

from ..storage.sql import json_array_length, json_text
from ._storage import identity


SECTIONS = ("materials", "syntheses", "documents", "references", "organization")
PAGE_SIZE = 20


class KnowledgeResultError(RuntimeError):
    pass


def supported(spec):
    from ..source_tools import available
    if available(spec):
        return True
    for tool in spec.get("tools", []):
        if tool.get("name") == "knowledge":
            fields = tool.get("input_schema", {}).get("properties", {})
            return ("result" in fields.get("action", {}).get("enum", [])
                    and {"source_run_id", "section"} <= fields.keys())
    return False


def for_model(value, spec):
    """Keep saved contributions intact; offer only a frozen Run's callable sections."""
    from ..source_tools import available, arguments
    if not isinstance(value, dict):
        raise KnowledgeResultError("Knowledge result must be an object")
    catalog = value.get("catalog")
    if catalog is not None and not isinstance(catalog, dict):
        raise KnowledgeResultError("Knowledge catalog must be an object or null")
    if available(spec):
        if not catalog:
            return value
        sections = dict(catalog)
        read = catalog.get("read")
        if read is not None:
            if not isinstance(read, dict):
                raise KnowledgeResultError("Knowledge catalog read handle must be an object")
            sections = {}
            for section in SECTIONS:
                if section not in catalog and not isinstance(value.get(section), list):
                    continue
                total = len(value.get(section, []))
                details = catalog.get(section, {"total": total, "next_offset": PAGE_SIZE if total > PAGE_SIZE else None})
                if not isinstance(details, dict):
                    raise KnowledgeResultError("Knowledge catalog section must be an object")
                sections[section] = {**details, "read": arguments({**read, "section": section}, spec)}
        for section, details in sections.items():
            if isinstance(details, dict) and details.get("total") == 0:
                sections[section] = {key: item for key, item in details.items() if key != "read"}
        result = {**value, "catalog": sections}
        organization = sections.get("organization")
        if isinstance(organization, dict) and organization.get("read"):
            sections["organization"] = {key: item for key, item in organization.items() if key != "next_offset"}
            sections["organization"]["read"] = {**organization["read"], "offset": 0}
            if isinstance(result.get("organization"), list):
                result.pop("organization")
        return result
    result = value
    has_catalog = supported(spec)
    if not has_catalog and value.get("catalog"):
        result = {key: item for key, item in result.items() if key != "catalog"}
    fields = next((tool.get("input_schema", {}).get("properties", {})
                   for tool in spec.get("tools", []) if tool.get("name") == "knowledge"), {})
    section = fields.get("section", {})
    if not has_catalog or ("enum" in section and "organization" not in section["enum"]):
        result = {key: item for key, item in result.items() if key != "organization" or not isinstance(item, list)}
        if result.get("catalog"):
            result["catalog"] = {key: item for key, item in result["catalog"].items() if key != "organization"}
    return result


def describe(tasks, task_id, native_task_id, value):
    if not value.get("run_id"):
        return None
    event = identity([task_id, "result", native_task_id])
    if tasks.db.execute("SELECT 1 FROM knowledge_task_events WHERE event_id=:id AND kind='result'",
                        {"id": event}).fetchone() is None:
        return None
    return {"read": {"action": "result", "task_id": task_id, "source_run_id": value["run_id"]}}


def page_columns(dialect, payload, *, limit_parameter=":limit"):
    """Project the same bounded directories from task events and saved deliveries."""
    if dialect == "postgresql":
        fields = ",".join(f"'{section}'" for section in SECTIONS)
        body = f"CAST(CAST({payload} AS jsonb)-ARRAY[{fields}] AS TEXT)"
    else:
        paths = ",".join(f"'$.{section}'" for section in SECTIONS)
        body = f"json_remove({payload},{paths})"
    columns = [f"{body} AS body"]
    for section in SECTIONS:
        total = json_array_length(dialect, payload, section)
        if dialect == "postgresql":
            entries = f"jsonb_array_elements(CAST({payload} AS jsonb)->'{section}') WITH ORDINALITY AS item(value,position)"
            page = f"SELECT item.value FROM {entries} ORDER BY item.position LIMIT {limit_parameter}"
            items = f"SELECT CAST(COALESCE(jsonb_agg(page.value),'[]'::jsonb) AS TEXT) FROM ({page}) page"
        else:
            page = f"SELECT item.value FROM json_each({payload},'$.{section}') item ORDER BY item.key LIMIT {limit_parameter}"
            items = f"SELECT json_group_array(json(page.value)) FROM ({page}) page"
        columns.extend([f"COALESCE({total},0) AS {section}_total", f"({items}) AS {section}_items"])
    return columns


def page_value(row, limit=PAGE_SIZE):
    result = json.loads(row["body"])
    result.setdefault("catalog", {})
    for section in SECTIONS:
        if section == "organization" and not row[f"{section}_total"]:
            continue
        result[section] = json.loads(row[f"{section}_items"])
        total = row[f"{section}_total"]
        result["catalog"][section] = {"total": total, "next_offset": limit if total > limit else None}
    return result


def first_page(tasks, task_id, native_task_id, limit=PAGE_SIZE):
    """Read one saved contribution without transferring its complete directories."""
    event = identity([task_id, "result", native_task_id])
    columns = page_columns(tasks.db.dialect, "e.payload_json")
    payload = "CAST(payload_json AS jsonb)" if tasks.db.dialect == "postgresql" else "payload_json"
    materialized = "MATERIALIZED " if tasks.db.dialect == "postgresql" else ""
    row = tasks.db.execute(f"""WITH e AS {materialized}(
        SELECT {payload} AS payload_json FROM knowledge_task_events WHERE event_id=:id AND kind='result')
        SELECT {','.join(columns)} FROM e""", {"id": event, "limit": limit}).fetchone()
    if row is None:
        return None
    result = page_value(row, limit)
    if not result.get("run_id"):
        return None
    result["catalog"]["read"] = {"action": "result", "task_id": task_id, "source_run_id": result["run_id"]}
    return result


def read(tasks, task_id, *, scope, source_run_id, section, session_id=None, offset=0, limit=PAGE_SIZE):
    if not tasks.has(task_id, scope=scope, session_id=session_id):
        raise KeyError(task_id)
    if section not in SECTIONS:
        raise ValueError("Result section must be materials, syntheses, documents, references or organization")
    if type(offset) is not int or offset < 0 or type(limit) is not int or not 1 <= limit <= 100:
        raise ValueError("Use a nonnegative offset and limit between 1 and 100")
    if not isinstance(source_run_id, str) or not source_run_id:
        raise ValueError("Result reading requires its source_run_id")
    native = tasks.db.execute("SELECT task_id FROM knowledge_tasks WHERE run_id=:run",
                              {"run": source_run_id}).fetchone()
    if native is None:
        raise KeyError(source_run_id)
    event = identity([task_id, "result", native["task_id"]])
    total = json_array_length(tasks.db.dialect, "payload_json", section)
    run = json_text(tasks.db.dialect, "payload_json", "run_id")
    row = tasks.db.execute(f"""SELECT COALESCE({total},0) AS total FROM knowledge_task_events
        WHERE event_id=:id AND kind='result' AND {run}=:run""", {"id": event, "run": source_run_id}).fetchone()
    if row is None:
        raise KeyError(source_run_id)
    if tasks.db.dialect == "postgresql":
        entries = f"jsonb_array_elements(CAST(e.payload_json AS jsonb)->'{section}') WITH ORDINALITY AS item(value,position)"
        position, value = "item.position-1", "CAST(item.value AS TEXT)"
    else:
        entries = f"json_each(e.payload_json,'$.{section}') AS item"
        position, value = "item.key", "item.value"
    rows = tasks.db.execute(f"""SELECT {value} AS value FROM knowledge_task_events e,{entries}
        WHERE e.event_id=:id AND {position}>=:offset ORDER BY {position} LIMIT :limit""",
        {"id": event, "offset": offset, "limit": limit}).fetchall()
    items = [json.loads(item["value"]) for item in rows]
    end = offset + len(items)
    return {"task_id": task_id, "run_id": source_run_id, "section": section, "total": row["total"],
            "items": items, "next_offset": end if end < row["total"] else None}
