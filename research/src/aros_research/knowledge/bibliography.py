"""Versioned bibliography using the existing Universe publication owner."""
from __future__ import annotations

from contextlib import contextmanager
from copy import deepcopy
import json
import re
import unicodedata
from urllib.parse import unquote, urlsplit
from uuid import uuid4

from ..database import local_path
from ._storage import encoded, identity, normalize_scope, operation_lock
from .client import UniverseConflict, UniverseNotFound
from . import bibliography_formats as formats
from . import document_merge


class BibliographyConflict(UniverseConflict):
    def __init__(self, message, *, base=None, current=None, incoming=None):
        super().__init__("conflict", message)
        self.details = {"bibliography_conflict": {"base": base, "current": current, "incoming": incoming}}


def identifiers(csl):
    result = {}
    if value := csl.get("DOI"):
        value = re.sub(r"^(?:https?://(?:dx\.)?doi\.org/|doi:\s*)", "", str(value).strip(), flags=re.I)
        value = unquote(value).lower()
        if re.match(r"^10\.\d{4,9}/\S+$", value):
            result["doi"] = value
    if value := csl.get("arXiv"):
        value = re.sub(r"^(?:https?://arxiv\.org/(?:abs|pdf)/|arxiv:\s*)", "", str(value).strip(), flags=re.I)
        value = re.sub(r"(?:v\d+)?(?:\.pdf)?$", "", value)
        if re.fullmatch(r"(?:\d{4}\.\d{4,5}|[a-z-]+(?:\.[A-Z]{2})?/\d{7})", value, re.I):
            result["arxiv"] = value.lower()
    for key, scheme in (("PMID", "pmid"), ("PMCID", "pmcid")):
        if value := csl.get(key):
            result[scheme] = str(value).strip().lower()
    if csl.get("ISBN") and csl.get("type") in {"book", "chapter"}:
        value = re.sub(r"[^0-9Xx]", "", str(csl["ISBN"]))
        # Chapters share the book's ISBN; it is not the chapter's identity.
        if csl.get("type") == "book":
            if len(value) == 10 and sum((10 - i) * (10 if ch.upper() == "X" else int(ch))
                                       for i, ch in enumerate(value)) % 11 == 0:
                value = "978" + value[:9]
                value += str((-sum(int(n) * (1 if i % 2 == 0 else 3) for i, n in enumerate(value))) % 10)
            if len(value) == 13 and value.isdigit() and sum(int(n) * (1 if i % 2 == 0 else 3)
                                                         for i, n in enumerate(value)) % 10 == 0:
                result["isbn"] = value
    if not result and csl.get("URL"):
        url = str(csl["URL"]).strip()
        parts = urlsplit(url)
        if parts.scheme in {"http", "https"} and parts.hostname:
            result["url"] = url
    if not result:
        # Exact structured content can be reused; similar titles never merge.
        result["content"] = identity({key: value for key, value in csl.items()
                                      if key not in {"id", "citation-key"}})
    return result


def _citation_key(csl):
    proposed = csl.get("citation-key") or csl.get("id")
    if (isinstance(proposed, (str, int)) and "://" not in str(proposed)
            and re.fullmatch(r"[^\s\[\];,@{},\\%#\"'()=]{1,160}", str(proposed))):
        return str(proposed)
    author = (csl.get("author") or [{}])[0]
    name = author.get("family") or author.get("literal") or "Reference"
    date = formats.date_text(csl.get("issued", {}))
    year = date[:4] if re.match(r"^\d{4}", date) else ""
    words = re.findall(r"[^\W_]+", unicodedata.normalize("NFKC", csl["title"]), flags=re.UNICODE)
    title = "".join(word[:1].upper() + word[1:] for word in words[:3])
    value = "".join(ch for ch in str(name) if ch.isalnum()) + year + title
    return value[:100] or "Reference"


def _entry(record):
    bibliography = record.get("metadata", {}).get("bibliography")
    if record.get("kind") != "reference" or not isinstance(bibliography, dict):
        raise ValueError("The selected object is not a bibliographic reference")
    return {"object": record, "citation_key": bibliography["citation_key"],
            "csl": bibliography["csl"], "attachments": bibliography.get("attachments", [])}


def _body(csl, citation_key):
    lines = ["# " + csl["title"], "", "Citation key: " + citation_key]
    for field, label in (("author", "Authors"), ("editor", "Editors")):
        if csl.get(field):
            lines.append(label + ": " + "; ".join(formats.name_text(name) for name in csl[field]))
    if csl.get("issued"):
        lines.append("Published: " + formats.date_text(csl["issued"]))
    for field, label in (("container-title", "Publication"), ("publisher", "Publisher"),
                         ("volume", "Volume"), ("issue", "Issue"), ("page", "Pages"),
                         ("DOI", "DOI"), ("arXiv", "arXiv"), ("ISBN", "ISBN"),
                         ("PMID", "PMID"), ("PMCID", "PMCID"), ("URL", "URL"), ("keyword", "Keywords")):
        if csl.get(field):
            lines.append(label + ": " + str(csl[field]))
    if csl.get("abstract"):
        lines.extend(["", "## Abstract", "", csl["abstract"]])
    if csl.get("note"):
        lines.extend(["", "## Notes", "", csl["note"]])
    return "\n".join(lines) + "\n"


def _unique_refs(refs):
    return list({encoded(ref): ref for ref in refs}.values())


class KnowledgeBibliography:
    def __init__(self, knowledge):
        self.knowledge = knowledge
        self.db = knowledge.db
        self.universe = knowledge.universe

    @contextmanager
    def _lock(self, scope):
        key = encoded(normalize_scope(scope))
        directory = local_path(self.knowledge.state_path).with_suffix(".bibliography")
        with operation_lock(self.knowledge.state_path, directory / (identity(key) + ".lock"),
                            "knowledge-bibliography", key) as check:
            yield check

    def read(self, ref, *, scope):
        return _entry(self.universe.read(ref, scope=scope, limit=1)["object"])

    def read_many(self, refs, *, scope, reference_scope=None):
        refs = list(refs)
        groups, entries = {}, {}
        for ref in refs:
            actual = reference_scope(ref) if reference_scope else scope
            group = groups.setdefault(encoded(actual), {"scope": actual, "refs": {}})
            group["refs"][encoded(ref)] = ref
        for group in groups.values():
            selected = list(group["refs"].values())
            for offset in range(0, len(selected), 100):
                batch = selected[offset:offset + 100]
                page = self.universe.request({"op": "read_batch", "scope": group["scope"], "refs": batch, "limit": 1})
                for ref, value in zip(batch, page["items"]):
                    entries[encoded(ref)] = _entry(value["object"])
        return [entries[encoded(ref)] for ref in refs]

    def styles(self):
        from .citations import styles
        return styles(self.universe)

    def render(self, scope, request, *, reference_scope=None):
        from .citations import render
        return render(self.knowledge, scope, request, reference_scope=reference_scope)

    def _latest(self, object_id, scope, origin=None):
        try:
            rows = self.universe.history(object_id, scope=scope, origin=origin, limit=1)["items"]
        except UniverseNotFound:
            return None
        return _entry(rows[0]) if rows else None

    def _command(self, scope, command_id, request):
        if not isinstance(command_id, str) or not command_id.strip():
            raise ValueError("command_id is required")
        key = identity([normalize_scope(scope), command_id])
        row = self.db.execute("SELECT * FROM knowledge_bibliography_commands WHERE key=:key", {"key": key}).fetchone()
        if row and json.loads(row["request_json"]) != request:
            raise UniverseConflict("conflict", "This command_id was already used for different bibliographic input")
        if row is None:
            self.db.execute("""INSERT INTO knowledge_bibliography_commands(key,request_json)
                VALUES(:key,:request)""", {"key": key, "request": encoded(request)})
        return key, row

    def _existing(self, scope, keys):
        matches = set()
        for scheme, value in keys.items():
            row = self.db.execute("""SELECT item_key FROM knowledge_bibliography_identifiers
                WHERE scope_key=:scope AND scheme=:scheme AND value=:value""",
                {"scope": encoded(scope), "scheme": scheme, "value": value}).fetchone()
            if row:
                matches.add(row["item_key"])
        if len(matches) > 1:
            raise UniverseConflict("conflict", "These identifiers refer to different saved references; choose the intended entry")
        return self.db.execute("SELECT * FROM knowledge_bibliography_items WHERE key=:key",
                               {"key": next(iter(matches))}).fetchone() if matches else None

    def _allocate(self, scope, csl, *, current=None, keys=None):
        keys = keys or identifiers(csl)
        row = self._existing(scope, keys)
        if current is not None:
            object_id = current["object"]["ref"]["object_id"]
            if row and row["object_id"] != object_id:
                raise BibliographyConflict("This identifier already belongs to another reference", current=current, incoming=csl)
            key = identity([scope, object_id])
            binding = self.db.execute("SELECT * FROM knowledge_bibliography_items WHERE key=:key", {"key": key}).fetchone()
            citation_key = binding["citation_key"] if binding else current["citation_key"]
        elif row:
            object_id, key, citation_key = row["object_id"], row["key"], row["citation_key"]
            ref = json.loads(row["ref_json"]) if row["ref_json"] else {}
            current = self._latest(object_id, scope, ref.get("origin"))
        else:
            object_id = "reference_" + uuid4().hex
            key = identity([scope, object_id])
            proposed = _citation_key(csl)
            citation_key, suffix = proposed, 1
            while self.db.execute("""SELECT key FROM knowledge_bibliography_items
                    WHERE scope_key=:scope AND citation_key=:citation""",
                    {"scope": encoded(scope), "citation": citation_key}).fetchone():
                suffix += 1
                citation_key = proposed + str(suffix)
        with self.db.transaction(write=True, owner=("knowledge-bibliography", encoded(scope))):
            self.db.execute("""INSERT INTO knowledge_bibliography_items(key,scope_key,object_id,citation_key)
                VALUES(:key,:scope,:object_id,:citation) ON CONFLICT(key) DO NOTHING""",
                {"key": key, "scope": encoded(scope), "object_id": object_id, "citation": citation_key})
            for scheme, value in keys.items():
                self.db.execute("""INSERT INTO knowledge_bibliography_identifiers(key,scope_key,scheme,value,item_key)
                    VALUES(:key,:scope,:scheme,:value,:item) ON CONFLICT(key) DO NOTHING""",
                    {"key": identity([scope, scheme, value]), "scope": encoded(scope),
                     "scheme": scheme, "value": value, "item": key})
        return {"item_key": key, "object_id": object_id, "citation_key": citation_key, "current": current}

    def _relations(self, current, scope):
        if not current:
            return []
        cursor, items = None, []
        while True:
            page = self.universe.related(current["object"]["ref"], scope=scope, cursor=cursor, limit=100)
            items.extend({key: row[key] for key in ("predicate", "target", "conditions", "sources") if key in row}
                         for row in page["items"])
            cursor = page["next_cursor"]
            if not cursor:
                return items

    def _publish(self, *, scope, command_key, allocation, csl, attachments, sources, imports, check,
                 result_details=None, reference_scope=None):
        current = allocation["current"]
        for ref in attachments:
            self.universe.read(ref, scope=reference_scope(ref) if reference_scope else scope, limit=1)
        record = current["object"] if current else {}
        metadata = deepcopy(record.get("metadata", {}))
        metadata.update({"material_type": "book" if csl["type"] == "book" else "paper",
            "bibliography": {"citation_key": allocation["citation_key"], "csl": csl,
                "identifiers": identifiers(csl), "attachments": attachments, "imports": imports}})
        relations = [row for row in self._relations(current, scope) if row["predicate"] != "has_attachment"]
        relations.extend({"predicate": "has_attachment", "target": ref} for ref in attachments)
        relations.extend({"predicate": "derived_from", "target": ref} for ref in sources
                         if not any(row["predicate"] == "derived_from" and row["target"] == ref for row in relations))
        plan = {"object_id": allocation["object_id"], "expected_version": record.get("ref", {}).get("version_id"),
            "kind": "reference", "title": csl["title"], "text": _body(csl, allocation["citation_key"]),
            "media_type": "text/markdown; charset=utf-8", "metadata": metadata,
            "sources": _unique_refs(sources + attachments), "relations": relations}
        self.db.execute("UPDATE knowledge_bibliography_commands SET plan_json=:plan WHERE key=:key",
                        {"key": command_key, "plan": encoded(plan)})
        check()
        published = self.universe.publish(command_id="bibliography:" + command_key, scope=scope, **plan)
        check()
        self._record_result(command_key, allocation["item_key"], published, result_details)
        return _entry(published)

    def _record_result(self, command_key, item_key, record, details=None):
        with self.db.transaction(write=True, owner=("knowledge-bibliography", item_key)):
            self.db.execute("UPDATE knowledge_bibliography_items SET ref_json=:ref WHERE key=:key",
                            {"ref": encoded(record["ref"]), "key": item_key})
            self.db.execute("UPDATE knowledge_bibliography_commands SET result_json=:result,plan_json=NULL WHERE key=:key",
                            {"key": command_key, "result": encoded({"ref": record["ref"], **(details or {})})})
            self.db.execute("""DELETE FROM knowledge_bibliography_identifiers WHERE item_key=:key
                AND scheme IN ('doi','arxiv','pmid','pmcid','isbn','url')""", {"key": item_key})
            scope = normalize_scope(record["scope"])
            for scheme, value in identifiers(record["metadata"]["bibliography"]["csl"]).items():
                self.db.execute("""INSERT INTO knowledge_bibliography_identifiers(key,scope_key,scheme,value,item_key)
                    VALUES(:key,:scope,:scheme,:value,:item) ON CONFLICT(key) DO NOTHING""",
                    {"key": identity([scope, scheme, value]), "scope": encoded(scope),
                     "scheme": scheme, "value": value, "item": item_key})

    def save(self, *, scope, command_id, csl, base_ref=None, attachments=None, reference_scope=None):
        scope, csl = normalize_scope(scope), formats.normalize_csl(csl)
        request = {"action": "save", "csl": csl, "base_ref": base_ref, "attachments": attachments}
        with self._lock(scope) as check:
            with self.db.transaction(write=True, owner=("knowledge-bibliography", encoded(scope))):
                command_key, row = self._command(scope, command_id, request)
            if row and row["result_json"]:
                return self.read(json.loads(row["result_json"])["ref"], scope=scope)
            replay = self.universe.publication_receipt("bibliography:" + command_key, scope=scope)
            if replay:
                self._record_result(command_key, identity([scope, replay["ref"]["object_id"]]), replay)
                return _entry(replay)
            base = self.read(base_ref, scope=scope) if base_ref else None
            current = self._latest(base_ref["object_id"], scope, base_ref["origin"]) if base_ref else None
            if current and normalize_scope(current["object"]["scope"]) != scope:
                raise ValueError("Edit a reference in its existing owner scope")
            if base and current:
                try:
                    csl = document_merge.metadata(base["csl"], current["csl"], csl)
                    if attachments is not None:
                        attachments = document_merge.value(base["attachments"], current["attachments"], attachments)
                except document_merge.MergeConflict as error:
                    raise BibliographyConflict(str(error), base=base, current=current, incoming=csl) from error
            allocation = self._allocate(scope, csl, current=current)
            current = allocation["current"]
            if base is None and current is not None:
                if csl != current["csl"]:
                    raise BibliographyConflict("This reference already exists; use its version to edit it", current=current, incoming=csl)
                self._record_result(command_key, allocation["item_key"], current["object"])
                return current
            previous = current["object"]["metadata"]["bibliography"] if current else {}
            return self._publish(scope=scope, command_key=command_key, allocation=allocation, csl=csl,
                attachments=attachments if attachments is not None else previous.get("attachments", []),
                sources=list(current["object"].get("sources", [])) if current else [],
                imports=previous.get("imports", []), check=check, reference_scope=reference_scope)

    def import_records(self, *, scope, command_id, format, text=None, source_name=None,
                       cursor=None, limit=None):
        from .bibliography_import import import_records
        return import_records(self, scope=scope, command_id=command_id, format=format, text=text,
                              source_name=source_name, cursor=cursor, limit=limit)

    def _import_record(self, *, scope, command_id, record, source, source_name, format,
                       external_identity=None, source_version=None, source_deleted=False):
        csl = formats.normalize_csl(record["csl"])
        request = {"action": "import", "record": record, "source": source, "source_name": source_name,
                   "format": format, "external_identity": external_identity, "source_version": source_version,
                   "source_deleted": source_deleted}
        with self._lock(scope) as check:
            with self.db.transaction(write=True, owner=("knowledge-bibliography", encoded(scope))):
                command_key, row = self._command(scope, command_id, request)
            if row and row["result_json"]:
                value = json.loads(row["result_json"])
                return self.read(value["ref"], scope=scope), value.get("created", False), value.get("conflicts", [])
            replay = self.universe.publication_receipt("bibliography:" + command_key, scope=scope)
            if replay:
                imported_source = next((item for item in replay["metadata"]["bibliography"].get("imports", [])
                    if item["ref"] == source and item.get("source_key") == record.get("source_key")), {})
                created, conflicts = replay["revision"] == 1, imported_source.get("conflicts", [])
                self._record_result(command_key, identity([scope, replay["ref"]["object_id"]]), replay,
                                    {"created": created, "conflicts": conflicts})
                return _entry(replay), created, conflicts
            keys = identifiers(csl)
            if external_identity:
                keys["external"] = external_identity
            allocation = self._allocate(scope, csl, keys=keys)
            current, incoming = allocation["current"], deepcopy(csl)
            previous = current["object"]["metadata"]["bibliography"] if current else {}
            namespace = external_identity or (format + ":" + source_name if source_name else encoded(source))
            imports = previous.get("imports", [])
            prior = next((entry for entry in imports if entry["namespace"] == namespace
                          and entry.get("source_key") == record.get("source_key")), None)
            conflicts = []
            if (current and prior and prior.get("version") == source_version and prior["csl"] == incoming
                    and prior.get("fields", {}) == record.get("fields", {})
                    and bool(prior.get("deleted")) == source_deleted):
                self._record_result(command_key, allocation["item_key"], current["object"])
                return current, False, []
            if current:
                csl = deepcopy(current["csl"])
                for key, value in incoming.items():
                    if key in {"id", "citation-key"}:
                        continue
                    if key not in csl or csl[key] == value:
                        csl[key] = value
                    elif prior and prior["csl"].get(key) == csl[key]:
                        csl[key] = value
                    elif prior and prior["csl"].get(key) != value:
                        conflicts.append(f"{key}: the saved edit was retained; imported value is available in source metadata")
            imported_source = {"namespace": namespace, "source_key": record.get("source_key", ""),
                "format": format, "ref": source, "csl": incoming, "fields": record.get("fields", {})}
            if source_version is not None:
                imported_source["version"] = source_version
            if source_deleted:
                imported_source["deleted"] = True
            if conflicts:
                imported_source["conflicts"] = conflicts
            imports = [entry for entry in imports if not (entry["namespace"] == namespace
                       and entry.get("source_key") == record.get("source_key"))] + [imported_source]
            sources = _unique_refs([entry["ref"] for entry in imports])
            entry = self._publish(scope=scope, command_key=command_key, allocation=allocation, csl=csl,
                attachments=previous.get("attachments", []), sources=sources, imports=imports, check=check,
                result_details={"created": current is None, "conflicts": conflicts})
            return entry, current is None, conflicts

    def export(self, refs, *, scope, format, reference_scope=None):
        return formats.render(self.read_many(refs, scope=scope, reference_scope=reference_scope), format)

    def sync_zotero(self, **options):
        from .bibliography_zotero import sync
        return sync(self, **options)

    def list_zotero(self, *, scope, cursor=None, limit=50):
        from .bibliography_zotero import connections
        return connections(self, scope=scope, cursor=cursor, limit=limit)

    def zotero_connection(self, *, scope, library_type, library_id, collection_key=None):
        from .bibliography_zotero import connection
        return connection(self, scope=scope, library_type=library_type, library_id=library_id,
                          collection_key=collection_key)
