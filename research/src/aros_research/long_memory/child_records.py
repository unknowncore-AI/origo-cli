"""Batch saved child metadata without loading task bodies or native traces."""
import json

from ..storage.sql import json_text


def _ids(items):
    values = {"id" + str(i): ident for i, ident in enumerate(items)}
    return ",".join(":" + name for name in values), values


def receipts(research, works):
    if not works:
        return {}
    dialect = research.db.dialect
    names, values = _ids(work["id"] for work in works)
    rows = research.store.all(f"""SELECT r.id,r.work_id,r.source_version,r.delivered_at,r.observed_at,
        {json_text(dialect, 'r.result', 'result_ref')} AS result_ref,
        {json_text(dialect, 'r.result', 'integration', 'branch_id')} AS integration
        FROM research_support_results r WHERE r.work_id IN ({names}) AND r.id=(
            SELECT newest.id FROM research_support_results newest WHERE newest.work_id=r.work_id
            ORDER BY newest.created_at DESC,newest.id DESC LIMIT 1)""", values)
    saved = {row["id"]: {**row, "result": {
        "result_ref": json.loads(row["result_ref"]) if row["result_ref"] else None,
        "integration": {"branch_id": row["integration"]} if row["integration"] else None,
        "branches": [], "runs": []}} for row in rows}
    if not saved:
        return {}
    names, values = _ids(saved)
    for array, fields in (("branches", ("branch_id",)), ("runs", ("branch_id", "run_id", "trace_ref"))):
        source = (f"jsonb_array_elements(CAST(r.result AS jsonb)->'{array}')"
                  if dialect == "postgresql" else f"json_each(r.result,'$.{array}')")
        projection = ",".join(f"{json_text(dialect, 'item.value', key)} AS {key}" for key in fields)
        for row in research.store.all(f"""SELECT r.id,{projection}
                FROM research_support_results r CROSS JOIN {source} item WHERE r.id IN ({names})""", values):
            value = {key: row[key] for key in fields}
            if value.get("trace_ref"):
                value["trace_ref"] = json.loads(value["trace_ref"])
            saved[row["id"]]["result"][array].append(value)
    return {row["work_id"]: row for row in saved.values()}
