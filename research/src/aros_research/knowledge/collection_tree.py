"""Retained nested collections in one finite, paged reading plan."""
from .collection_overview import _retain


def root(source):
    return {"ref": source["material_ref"], "scope": source["scope"], "path": "", "cursor": None,
            "ancestors": [source["material_ref"]]}


def scan(overview, request, manifest):
    state = manifest["collection"]
    source = state["frontier"][-1]
    page = overview.knowledge._collection_scan(source["ref"], scope=source["scope"],
                                               cursor=source["cursor"], limit=50)
    _retain(overview, request, [page, *({"ref": item["ref"], "scope": page["scope"]}
        for item in page["items"] if item["kind"] == "file" and item.get("ref"))])
    source["cursor"] = page["next_cursor"]
    if page["next_cursor"] is None:
        state["frontier"].pop()
    files = [{**item, "path": "/".join(part for part in (source["path"], item["path"]) if part),
              "_collection_ref": source["ref"], "_collection_path": item["path"],
              "_ancestors": source["ancestors"]}
             for item in page["items"] if item["kind"] == "file"]
    state["files"].extend(files)
    state["discovered_files"] += len(files)
    state["entry_count"] += len(page["items"])


def expand(overview, request, manifest, entry, member):
    """Keep a container's provenance without counting its JSON as read text."""
    state, collection = manifest["collection"], member["collection"]
    _retain(overview, request, [{"ref": collection["manifest_ref"], "scope": collection["scope"]}])
    state["frontier"].append({"ref": collection["manifest_ref"], "scope": collection["scope"],
        "path": member["path"], "cursor": None, "ancestors": [*entry["_ancestors"], collection["manifest_ref"]]})
    state["discovered_files"] -= 1
    parsing = manifest["parsing"]
    parsing["total_files"] += collection["file_count"] - 1
    parsing["unread_files"] = max(0, parsing["total_files"] - state["readable_files"])
    parsing["inventory_complete"] = False


def section(entry, member):
    collection = member["collection"]
    return {"id": f"member:{member['ordinal']}:structure", "path": member["path"],
        "material_ref": member["material_ref"], "scope": member["scope"],
        "start": 0, "end": 0, "byte_start": 0, "byte_end": 0,
        "structure": {"entry_count": collection["entry_count"], "file_count": collection["file_count"],
                      "read": {"action": "entries", "ref": collection["manifest_ref"], "scope": collection["scope"]}},
        "_container": {"path": member["path"], "material_ref": member["material_ref"],
            "manifest_ref": collection["manifest_ref"], "scope": collection["scope"],
            "parent_manifest_ref": entry["_collection_ref"], "member_path": entry["_collection_path"]}}
