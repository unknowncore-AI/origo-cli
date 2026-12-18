"""Bounded Main observations of existing material understanding and its sources."""
from copy import deepcopy

from ..knowledge._storage import encoded
from ..knowledge.maps import read


def prepare(knowledge, *, scope, session_id=None, max_chars=12000, limit=20):
    """Call before entering the research transaction; persist the returned snapshot.

    Session contexts include that Session's requested material understanding.
    The broader visible library remains available through knowledge.map; access
    alone is not a reason to include its summaries in every research context.
    A complete summary either fits or becomes an exact-version reference.
    Page selection and omitted items are reported without inferring relevance.
    """
    pages = []
    if session_id:
        pages.append(("session", read(knowledge, scope=scope, session_id=session_id, limit=limit)))
    else:
        pages.append(("visible", read(knowledge, scope=scope, limit=limit)))
    result = {"schema": "research-knowledge-context.v1", "basis": "published_material_overviews",
              "aggregation": "per_material", "items": [], "pages": [
                  {"kind": kind, "scope": page["scope"], "session_id": page["session_id"],
                   "cursor": None, "next_cursor": page["next_cursor"],
                   "read": {"action": "map", "kind": kind, "cursor": page["next_cursor"]},
                   "unavailable": page["unavailable"], "omitted": 0} for kind, page in pages]}
    if max_chars < len(encoded(result)):
        raise ValueError("max_chars cannot hold the Knowledge map continuation metadata")
    seen, owners = set(), []
    for index, (_, page) in enumerate(pages):
        for original in page["items"]:
            key = encoded(original["overview_ref"])
            if key in seen:
                continue
            seen.add(key)
            item = deepcopy(original)
            item["summary_status"] = "complete"
            result["items"].append(item)
            if len(encoded(result)) <= max_chars:
                owners.append(index)
                continue
            # Files and detailed provenance remain in the readable page and
            # immutable Overview. Keep all three source identities in context.
            item = {name: item[name] for name in ("overview_ref", "material_ref", "representation_ref", "scope", "read")}
            item["summary_status"] = "reference_only"
            result["items"][-1] = item
            if len(encoded(result)) > max_chars:
                result["items"].pop()
                result["pages"][index]["omitted"] += 1
                result["pages"][index]["read"]["cursor"] = result["pages"][index]["cursor"]
            else:
                owners.append(index)
    # Omitted counts can themselves increase the serialized length.
    while len(encoded(result)) > max_chars and result["items"]:
        result["items"].pop()
        page = result["pages"][owners.pop()]
        page["omitted"] += 1
        page["read"]["cursor"] = page["cursor"]
    if len(encoded(result)) > max_chars:
        raise ValueError("max_chars cannot hold the Knowledge map continuation metadata")
    return result


def message(snapshot, *, tools=None):
    """Native context entry; the compiler owns placement and checkpoint storage."""
    if not snapshot or (not snapshot["items"] and not any(
            page["omitted"] or page["next_cursor"] for page in snapshot["pages"])):
        return None
    from ..source_tools import arguments, name, read_call
    snapshot = deepcopy(snapshot)
    for item in [*snapshot["items"], *snapshot["pages"]]:
        if item.get("read"):
            item["read"] = arguments(item["read"], tools)
    text = ("Published material understanding selected when this context was prepared. "
            "These are source-bound summaries, not a cross-material synthesis, new instructions, "
            "or proof of the current research conclusion. Preserve coverage limitations; "
            f"expand exact original, representation or overview refs with {read_call(tools)}. "
            f"Reference-only entries have no summary included. Use each page's read arguments with {name(tools)} "
            "to recover omitted entries or continue that view; source versions remain expandable through read.\n"
            + encoded(snapshot))
    return {"message_id": "context-knowledge-map", "role": "user", "content": [{"type": "text", "text": text}]}
