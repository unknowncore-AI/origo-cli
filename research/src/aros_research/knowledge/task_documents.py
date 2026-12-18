"""Document contributions from actual Knowledge tool receipts, not author prose."""
import posixpath

from ._storage import encoded


def workspace_path(spec, path):
    return posixpath.normpath(posixpath.join(spec.get("working_directory", "."), path))


def reference(value):
    if not isinstance(value, dict):
        return None
    value = value.get("ref", value)
    names = ("origin", "object_id", "version_id")
    if isinstance(value, dict) and all(isinstance(value.get(name), str) and value[name] for name in names):
        return {name: value[name] for name in names}
    return None


def collect(documents, links, saved, action, value, spec):
    if action in {"save", "read"}:
        record = value.get("object") or {}
        ref = reference(record)
        if record.get("kind") in {"note", "topic"} and ref:
            file = record.get("file") or {}
            path = value.get("path") if action == "save" else file.get("path")
            if path and (action == "save" or file.get("relative_to") == "working_directory"):
                path = workspace_path(spec, path)
            key = encoded(ref)
            if action == "save":
                saved[encoded([ref["origin"], ref["object_id"]])] = key
            previous = documents.get(key, {})
            sources = {encoded(source): source for source in previous.get("source_refs", [])}
            for item in record.get("sources", []):
                source = reference(item)
                if source:
                    sources[encoded(source)] = source
            documents[key] = {**previous, "ref": ref, "title": record.get("title", ""), "kind": record["kind"],
                              "source_refs": list(sources.values()), **({"path": path} if path else {})}
    for relation in value.get("items", []) if action == "related" else value.get("relations", []) if action == "save" else []:
        subject, target = reference(relation.get("subject")), reference(relation.get("target"))
        if subject and target:
            links.setdefault(encoded(subject), {})[encoded(target)] = target


def linked(documents, links, saved):
    result = []
    for key, document in documents.items():
        ref = document["ref"]
        authored = saved.get(encoded([ref["origin"], ref["object_id"]]))
        # Return this task's last successful save as its contribution. Earlier
        # reads stay in the native history; they do not add superseded links to
        # organization coverage. Read-only comparisons retain each exact ref.
        if authored is not None and key != authored:
            continue
        sources = {encoded(ref): ref for ref in document["source_refs"]}
        sources.update(links.get(key, {}))
        document["source_refs"] = list(sources.values())
        result.append(document)
    return result
