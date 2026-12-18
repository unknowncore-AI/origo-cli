import json

from aros_research.run_projection import spec_control_projection, snapshot_control_projection
from aros_research.storage.sql import json_bool, json_int, json_text


def snapshot_projection(snapshot):
    if snapshot is None:
        return None
    calls = {}
    if snapshot.get("status") == "waiting" and snapshot.get("waiting_reason") == "external_tools":
        from aros_research.external_tools import pending_tools
        calls = {call["tool_call_id"]: call["name"] for call in pending_tools(snapshot)}
    result = snapshot.get("result") or {}
    return {**snapshot_control_projection(snapshot),
            "pending_tool_calls": json.dumps(calls, ensure_ascii=True, separators=(",", ":")),
            "has_content": bool(result.get("content") or any(
                message.get("role") == "assistant" and message.get("content")
                for message in snapshot.get("messages", []))),
            "has_assets": bool(result.get("assets")),
            "result_usage": result.get("usage", {})}


def observations_projection(observations):
    values = list(observations.get("usage", {}).values())
    usage = {key: sum(item[key] for item in values)
             for key in ("input_tokens", "output_tokens", "total_tokens")
             if values and all(type(item.get(key)) is int for item in values)}
    tools = observations.get("tools", {})
    return {"cancelled_before_create": bool(observations.get("cancelled_before_create")),
            "rejected_before_create": bool(observations.get("rejected_before_create")),
            "tool_errors": json.dumps(observations.get("tool_errors", {}), ensure_ascii=True, separators=(",", ":")),
            "input_receipts": {key: {"status": value["status"],
                "receipt": json.dumps(value, ensure_ascii=True, separators=(",", ":"))}
                for key, value in observations.get("input_receipts", {}).items()},
            "has_tools": bool(tools), "has_assets": any(tool.get("assets") for tool in tools.values()),
            "has_usage": bool(values), "usage": usage}


def control_projection(spec, snapshot=None, observations=None):
    return {"spec": spec_control_projection(spec), "snapshot": snapshot_projection(snapshot),
            "observations": observations_projection(observations or {})}


def pending_projection(dialect, *, control="control_data", cursor="cursor"):
    status = json_text(dialect, control, "snapshot", "status")
    through = json_int(dialect, control, "snapshot", "last_event_seq")
    pending = f"({status} IS NULL OR {status} NOT IN ('completed','cancelled','failed') OR {cursor} < {through})"
    return f"({pending} AND NOT {uncreated_projection(dialect, control=control)})"


def cancelled_projection(dialect, *, control="control_data"):
    status = json_text(dialect, control, "snapshot", "status")
    cancelled = json_bool(dialect, control, "observations", "cancelled_before_create")
    return f"({status} IS NULL AND {cancelled})"


def rejected_projection(dialect, *, control="control_data"):
    status = json_text(dialect, control, "snapshot", "status")
    rejected = f"COALESCE({json_bool(dialect, control, 'observations', 'rejected_before_create')},FALSE)"
    return f"({status} IS NULL AND {rejected})"


def uncreated_projection(dialect, *, control="control_data"):
    return f"({cancelled_projection(dialect, control=control)} OR {rejected_projection(dialect, control=control)})"
