"""Bind authored Markdown links to exact visible Knowledge versions at save time."""
import json
from pathlib import PurePosixPath
import posixpath
import re

from .client import UniverseNotFound
from .markdown_links import links


def _vault_link(relation):
    conditions = relation.get("conditions", {})
    link = conditions.get("vault_link") if isinstance(conditions, dict) else None
    return link if isinstance(link, dict) else {}


def _binding(relation):
    link = _vault_link(relation)
    if not isinstance(link.get("source"), str):
        return None
    return relation["predicate"], link["source"], link.get("anchor", "")


def _names(record):
    profile = record.get("metadata", {}).get("document_profile", {})
    aliases = profile.get("aliases", []) if isinstance(profile, dict) else []
    return {name.strip().casefold() for name in [record["title"], *aliases] if isinstance(name, str)}


def _path_target(link):
    target = link.target.strip()
    suffix = PurePosixPath(target).suffix.lower()
    return "/" in target or "\\" in target or suffix in {".md", ".markdown"} or bool(suffix and not link.wiki)


def _paths(target, source_path, kind):
    directory = posixpath.dirname(source_path) if source_path else (
        "Knowledge/notes" if kind == "note" else "Universe/topics")
    direct = target.replace("\\", "/").lstrip("/")
    relative = posixpath.normpath(posixpath.join(directory, direct))
    return {direct, relative, direct + ".md", relative + ".md"}


def unresolved_keys(text, relations, kind, source_path):
    retained = {_binding(relation) for relation in relations}
    result = set()
    for link in links(text):
        target = link.target.strip()
        key = "embeds" if link.embedded else "references", link.target, link.anchor
        if not target or key in retained:
            continue
        if _path_target(link):
            result.update(("path", path) for path in _paths(target, source_path, kind))
        elif re.search(r"\w", target, re.UNICODE):
            result.add(("name", target.casefold()))
    return result


def symbols(record, path):
    return {("path", path), *(("name", name) for name in _names(record) if name)}


class _Resolver:
    def __init__(self, documents, scope, kind, source_path):
        self.documents, self.scope, self.kind = documents, scope, kind
        self.source_path = source_path
        self.cache = {}

    def resolve(self, link):
        target = link.target.strip()
        if not target:
            return None  # A same-document heading needs no cross-document relation.
        if target not in self.cache:
            if _path_target(link):
                self.cache[target] = self._path(target)
            elif re.search(r"\w", target, re.UNICODE):
                page = self.documents.knowledge.query(target, scope=self.scope, limit=50,
                    mode="keyword", include_content=False)
                matches = [item["ref"] for item in page["items"] if target.casefold() in _names(item)]
                # A truncated candidate set cannot establish uniqueness.
                self.cache[target] = matches[0] if len(matches) == 1 and not page.get("next_cursor") else None
            else:
                self.cache[target] = None
        return self.cache[target]

    def _path(self, target):
        root = str(self.documents.knowledge._workspace_root())
        candidates = _paths(target, self.source_path, self.kind)
        found = {}
        for path in candidates:
            row = self.documents.db.execute("""SELECT key FROM knowledge_document_files
                WHERE root=:root AND path=:path LIMIT 1""", {"root": root, "path": path}).fetchone()
            if row is None:
                continue
            origin, object_id = json.loads(row["key"])
            try:
                page = self.documents.universe.history(object_id, origin=origin, scope=self.scope, limit=1)
            except UniverseNotFound:
                continue
            if page["items"]:
                ref = page["items"][0]["ref"]
                found[(origin, object_id)] = ref
        visible = self.documents.universe.select(list(found.values()), scope=self.scope)["items"] if found else []
        return visible[0]["ref"] if len(visible) == 1 else None


def relations(documents, plan, scope, source_path=None, source_ref=None):
    authored = links(plan["text"])
    wanted = {("embeds" if link.embedded else "references", link.target, link.anchor) for link in authored}
    imported = {key for item in plan["relations"]
                if (key := _binding(item)) is not None and _vault_link(item).get("vault_id")}
    result, retained = [], set()
    for relation in plan["relations"]:
        key = _binding(relation)
        if key in imported and not _vault_link(relation).get("vault_id"):
            continue  # A vault's explicit path resolution replaces an earlier name-only binding.
        if key is None or key in wanted:
            result.append(relation)
            if key is not None:
                retained.add(key)
    resolver = _Resolver(documents, scope, plan["kind"], source_path)
    for link in authored:
        predicate = "embeds" if link.embedded else "references"
        key = predicate, link.target, link.anchor
        if key in retained:
            continue  # Explicit selections and earlier bindings retain their exact version.
        target = resolver.resolve(link)
        if target is None or source_ref and all(target[key] == source_ref[key] for key in ("origin", "object_id")):
            continue
        result.append({"predicate": predicate, "target": target,
                       "conditions": {"vault_link": {"source": link.target, "anchor": link.anchor}},
                       "sources": []})
        retained.add(key)
    return result
