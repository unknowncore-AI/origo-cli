"""Follow retained source links for one finite import contribution."""
from copy import deepcopy

from ._storage import encoded, normalize_scope


ACCOUNTS = {"representation", "representation_part", "material_overview", "material_overview_part",
            "knowledge_synthesis", "knowledge_synthesis_part", "note", "topic"}
SOURCE_CATEGORIES = {"papers", "books", "documents", "media", "data", "code", "web", "materials", "references"}


def original(record):
    return (record.get("category") in SOURCE_CATEGORIES
            and not record.get("metadata", {}).get("archive_ref")
            and record.get("kind") not in {"representation", "representation_part", "collection_member"})


def prepare_sources(document):
    """Follow the exact saved contribution back to the originals it used."""
    reference = document["ref"]
    return {"document": deepcopy(document), "source_origins": [], "_dependency_scan": {
        "direction": "out", "through": None,
        "pending": [{"ref": reference, "target_history": False, "cursor": None}], "visited": [reference]}}


def prepare(item, *, track_current=False, documents=None):
    item = deepcopy(item)
    reference = item["material"]["ref"]
    item["_dependency_scan"] = {"through": None,
        "pending": [{"ref": reference, "target_history": True, "cursor": None}],
        "visited": [reference]}
    if track_current:
        item["_dependency_scan"]["current_visited"] = [reference]
        item["_dependency_scan"]["pending"][0]["current_source"] = True
    if documents is not None:
        item["_dependency_scan"]["documents"] = deepcopy(documents)
        item["_dependency_scan"]["pending"][0]["target_history"] = False
    return item


def advance(knowledge, item, scope):
    """Read one relation page; the organization owner persists the result."""
    item = deepcopy(item)
    scan = item.get("_dependency_scan")
    if scan is None:
        return item
    node = scan["pending"][0]
    direction = scan.get("direction", "in")
    page = knowledge.universe.related(node["ref"], scope=scope, predicate="derived_from", direction=direction,
        cursor=node["cursor"], through=scan["through"], target_history=node["target_history"], limit=100)
    if page["next_cursor"] is not None and page["next_cursor"] == node["cursor"]:
        raise ValueError("Source dependency cursor did not advance")
    scan["through"] = page["source_cut"]
    endpoint = "subject" if direction == "in" else "target"
    references = {encoded(edge[endpoint]): edge[endpoint] for edge in page["items"]}
    records = (knowledge.universe.select(references.values(), scope=scope, through=scan["through"],
                                        include_history=True)["items"] if references else [])
    records = {encoded(record["ref"]): record for record in records}
    documents = [record["ref"] for record in records.values() if record["kind"] in {"note", "topic"}]
    if direction == "out":
        current = []
    elif "documents" in scan:
        targets = {encoded(ref) for ref in scan["documents"]}
        current = [record for key, record in records.items() if key in targets]
    else:
        current = (knowledge.universe.select(documents, scope=scope, through=scan["through"])["items"]
                   if documents else [])
    owner = normalize_scope(scope)
    current = {encoded(record["ref"]): record for record in current
               if normalize_scope(record["scope"]) == owner}
    affected = {encoded(record["ref"]): record for record in item.get("affected_documents", [])}
    originals = {encoded([entry["material"]["ref"]["origin"], entry["material"]["ref"]["object_id"]]): entry
                 for entry in item.get("source_origins", [])}
    visited = {encoded(reference) for reference in scan["visited"]}
    current_visited = {encoded(reference) for reference in scan.get("current_visited", [])}
    for edge in page["items"]:
        key = encoded(edge[endpoint])
        record = records.get(key)
        if record is None:
            continue
        current_source = direction == "in" and node.get("current_source", False) and (
            not node["target_history"] or edge["target"] == item["material"]["ref"])
        if direction == "out" and original(record):
            source_id = encoded([record["ref"]["origin"], record["ref"]["object_id"]])
            entry = originals.setdefault(source_id, {"material": {name: deepcopy(record[name]) for name in
                ("ref", "scope", "title", "kind", "revision")}, "source_refs": []})
            versions = entry.setdefault("versions", [entry["material"]["ref"]])
            if record["ref"] not in versions:
                versions.append(record["ref"])
            previous = node.get("document_source", record["ref"])
            if previous not in entry["source_refs"]:
                entry["source_refs"].append(previous)
            continue
        if key in current:
            entry = affected.setdefault(key, {
                **{name: record[name] for name in ("ref", "title", "kind")}, "source_refs": [],
                "read": {"action": "read", "ref": record["ref"], "scope": record["scope"]}})
            if edge["target"] not in entry["source_refs"]:
                entry["source_refs"].append(edge["target"])
            if current_source:
                entry["current_source"] = True
        interpretation = record["kind"] in ACCOUNTS or (
            record["kind"] == "material" and record.get("metadata", {}).get("collection"))
        if interpretation and (key not in visited or current_source and key not in current_visited):
            if key not in visited:
                visited.add(key)
                scan["visited"].append(record["ref"])
            if current_source:
                current_visited.add(key)
                scan["current_visited"].append(record["ref"])
            scan["pending"].append({"ref": record["ref"], "target_history": False, "cursor": None,
                **({"document_source": node.get("document_source", record["ref"])} if direction == "out" else {}),
                **({"current_source": current_source} if "current_visited" in scan else {})})
    if affected:
        item["affected_documents"] = list(affected.values())
    if direction == "out":
        item["source_origins"] = list(originals.values())
    if page["next_cursor"] is None:
        scan["pending"].pop(0)
    else:
        node["cursor"] = page["next_cursor"]
    if not scan["pending"] or "documents" in scan and any(value.get("current_source") for value in affected.values()):
        item.pop("_dependency_scan")
    return item
