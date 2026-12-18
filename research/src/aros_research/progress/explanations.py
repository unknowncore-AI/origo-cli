"""Bind authored Step narratives to this update's exact requested sources."""
from aros_research.step_explanations import _language

from .document import output_object


def select_targets(targets, fresh, *, limit=4):
    """Bind one narrative per Step to only the evidence admitted to this input."""
    result = []
    for target in targets:
        queued = set(target.get("source_ids", [target["source_id"]]))
        selected = [item for item in fresh if item.get("queue_source_id", item["id"]) in queued]
        if not selected:
            continue
        room = limit - sum(len(item["languages"]) for item in result)
        if room <= 0:
            break
        refs = [{"id": item["id"], "event_seq": item["event_seq"], **item.get("ref", {})}
                for item in selected]
        result.append({**target, "source_id": selected[0]["id"],
                       "source_ids": list(dict.fromkeys(item["id"] for item in selected)),
                       "queue_source_ids": list(dict.fromkeys(
                           item.get("queue_source_id", item["id"]) for item in selected)),
                       "through_event": max(item["event_seq"] for item in selected),
                       "evidence_refs": refs, "languages": target["languages"][:room]})
    return result


def parse(text, request):
    targets = {item["source_id"]: item for item in request.get("step_explanations", [])}
    if not targets:
        return {}
    entries = output_object(text).get("step_explanations", [])
    if not isinstance(entries, list):
        raise ValueError("Progress step_explanations must be an array")
    table = request.get("source_refs", {})
    texts, duplicates = {}, set()
    for entry in entries:
        if not isinstance(entry, dict):
            continue
        short = entry.get("source_id")
        source = table.get(short) if isinstance(short, str) else None
        target = targets.get(source["id"]) if source else None
        if target is None:
            continue
        try:
            language = _language(entry.get("language"))
        except ValueError:
            continue
        if language not in target["languages"]:
            if "auto" not in target["languages"]:
                continue
            language = "auto"
        key = (target["step_id"], language)
        if key in texts or key in duplicates:
            texts.pop(key, None)
            duplicates.add(key)
            continue
        narrative = entry.get("text")
        if isinstance(narrative, str) and narrative.strip():
            texts[key] = narrative
    return texts
