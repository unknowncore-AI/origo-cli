"""Saved library changes from the task's successful Knowledge receipts."""
from copy import deepcopy

from ._storage import encoded


def _identity(ref):
    return ref.get("origin"), ref["object_id"]


def _objects(action, value):
    if action in {"library", "organize"}:
        yield from value.get("items", [value])
    elif action in {"read", "save", "reference"}:
        yield value.get("object", {})
    elif action == "collection":
        for item in value.get("items", [value]):
            yield item.get("object", {})
    elif action in {"find", "query", "history"}:
        yield from value.get("items", [])
    elif action in {"acquire", "ingest"}:
        for item in value.get("items", []) if action == "acquire" else [value]:
            yield item.get("material") or {}
            yield item.get("representation") or {}


class Contributions:
    def __init__(self):
        self.entries = {}
        self.titles = {}

    def collect(self, arguments, value):
        action = arguments.get("action")
        for record in _objects(action, value):
            if record.get("ref") and record.get("title"):
                self.titles[encoded(record["ref"])] = record["title"]
        if action == "organize" and value.get("ref") and value.get("library"):
            record = value
            entry = {"kind": "library", "ref": record["ref"],
                     **{name: record["library"][name] for name in ("labels", "state", "favorite")}}
            key = "library", _identity(record["ref"])
        elif action == "collection" and arguments.get("collection_action") == "save" and value.get("object"):
            record = value["object"]
            entry = {"kind": "collection", "ref": record["ref"], "parent_ref": value["parent_ref"]}
            if "description" in record.get("metadata", {}):
                entry["description"] = record["metadata"]["description"]
            key = "collection", _identity(record["ref"])
        elif action == "collection" and arguments.get("collection_action") == "member" and "present" in value:
            record = value
            entry = {"kind": "membership", **{name: value[name]
                     for name in ("collection_ref", "member_ref", "present")}}
            key = "membership", _identity(value["collection_ref"]), _identity(value["member_ref"])
        else:
            return
        if record.get("title"):
            entry["title"] = record["title"]
        if record.get("scope"):
            entry["scope"] = record["scope"]
        self.entries[key] = entry

    def result(self):
        entries = deepcopy(list(self.entries.values()))
        for entry in entries:
            if entry["kind"] == "membership":
                for name in ("collection", "member"):
                    title = self.titles.get(encoded(entry[name + "_ref"]))
                    if title:
                        entry[name + "_title"] = title
        return entries
