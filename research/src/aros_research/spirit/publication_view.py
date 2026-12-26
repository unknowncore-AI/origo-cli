"""Read old envelope publications without changing their native source or history."""
import json

from aros_research.context.meta_trace import output_object, result_text
from .publication import is_response


def messages(service, items, *, include_selections=False):
    from aros_research.core.decisions import annotate
    from aros_research.human_identity import attributed
    if items:
        items = [attributed(item) for item in items]
        annotate(service, items[0]["session_id"], items, include_selections=include_selections)
    candidates = {}
    for item in items:
        content = item["content"]
        if (item["kind"] not in {"response", "branch_result"}
                or not item.get("source_run_id") or not item.get("source_message_id")
                or item.get("source_tool_call_id") or item["actor"] == "human"
                or len(content) != 1 or content[0].get("type") != "text"):
            continue
        try:
            record = output_object(content[0]["text"])
        except ValueError:
            continue
        # The old fallback only leaked envelopes with an absent/empty message.
        if is_response(record) and record.get("message", "") == "":
            candidates[item["id"]] = item
    if not candidates:
        return items

    runs = {}
    run_ids = list(dict.fromkeys(item["source_run_id"] for item in candidates.values()))
    for start in range(0, len(run_ids), 500):
        params = {f"id{index}": value for index, value in enumerate(run_ids[start:start + 500])}
        names = ",".join(":" + key for key in params)
        for row in service.store.all(f"""SELECT id,session_id,actor,kind,snapshot
                FROM research_runs WHERE id IN ({names}) AND status='completed'""", params):
            snapshot = row.pop("snapshot")
            row["result"] = json.loads(snapshot).get("result") if snapshot else None
            runs[row["id"]] = row

    projected = []
    for item in items:
        run = runs.get(item["source_run_id"]) if item["id"] in candidates else None
        if (run and run["session_id"] == item["session_id"] and run["actor"] == item["actor"]
                and run["kind"] in {"core", "spirit", "dialogue", "branch"}
                and run["result"] and result_text({"result": run["result"]}) == item["content"][0]["text"]):
            # Exact source equality distinguishes a leaked final envelope from
            # JSON intentionally authored inside message or an active reply.
            item = {**item, "content": []}
        projected.append(item)
    return projected
