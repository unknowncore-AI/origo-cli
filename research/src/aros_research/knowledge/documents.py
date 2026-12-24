"""Shared note/topic editing over Universe versions and a stable Markdown file."""
from contextlib import contextmanager
import hashlib
from itertools import count
import json
from pathlib import Path, PurePosixPath, PureWindowsPath
from uuid import uuid4

from ..database import local_path
from ..client import HarnessError
from ..workspace_layout import tool_location
from ._storage import encoded, identity, json_text, normalize_scope, operation_lock
from .client import UniverseConflict
from . import document_merge as merge
from . import citation_settings, document_links, document_profile
from .layout import _safe_name, filename


class DocumentConflict(UniverseConflict):
    def __init__(self, message, *, base, current, incoming_text, working_text):
        super().__init__("conflict", message)
        self.details = {"document_conflict": {"base": base, "current": current,
            "incoming_text": incoming_text, "working_text": working_text}}


def _object_key(ref):
    return encoded([ref["origin"], ref["object_id"]])


def _session_directory(research, spec, session_id):
    if not session_id or research is None:
        return None
    session = research.store.one("SELECT workspace_root,working_directory,scope FROM research_sessions WHERE id=:id",
                                 {"id": session_id})
    if (session and session["workspace_root"] == spec.get("workspace_root")
            and normalize_scope(json.loads(session["scope"])) == normalize_scope(spec["scope"])):
        return session["working_directory"]


def _save_location(research, spec):
    session_id = spec.get("domain", {}).get("session_id")
    directory = _session_directory(research, spec, session_id)
    working = spec.get("working_directory")
    for path in (directory, working):
        if (not path or "\\" in path or "://" in path or PureWindowsPath(path).drive or PurePosixPath(path).is_absolute()
                or ".." in PurePosixPath(path).parts):
            return None
    location = {"session_id": session_id, "working_directory": tool_location(working)}
    if directory != working:
        location["session_working_directory"] = tool_location(directory)
    return location


@contextmanager
def document_lock(state_path, key):
    directory = local_path(state_path).with_suffix(".documents")
    with operation_lock(state_path, directory / (identity(key) + ".lock"),
                        "knowledge-document", key) as check:
        yield check


def document_path_taken(db, root, path):
    params = {"root": root, "path": path}
    return (db.execute("SELECT 1 FROM knowledge_document_files WHERE root=:root AND path=:path LIMIT 1", params).fetchone()
            or db.execute("SELECT 1 FROM knowledge_document_commands WHERE root=:root AND path=:path LIMIT 1", params).fetchone()) is not None


def _relations(document):
    return [{name: relation[name] for name in ("predicate", "target", "conditions", "sources")
             if name in relation} for relation in document["relations"]]


def _authored_relations(existing):
    return citation_settings.authored_relations(document_profile.authored_relations(existing))


def _incoming_metadata(request, base=None):
    return citation_settings.incoming_metadata(request, base,
        metadata=document_profile.incoming_metadata(request, base))


def _source_links(plan):
    relations = list(plan["relations"])
    for source in plan["sources"]:
        if not isinstance(source, dict):
            continue
        ref = source.get("ref", source)
        if isinstance(ref, dict) and {"origin", "object_id", "version_id"} <= ref.keys() and not any(
                item["target"] == ref and item["predicate"] == "derived_from" for item in relations):
            relations.append({"predicate": "derived_from", "target": ref})
    return {**plan, "relations": relations}


class KnowledgeDocuments:
    def __init__(self, knowledge, *, reference_scope=None):
        self.knowledge = knowledge
        self.db = knowledge.db
        self.universe = knowledge.universe
        self.gateway = knowledge.gateway
        self.reference_scope = reference_scope

    def _lock(self, key):
        return document_lock(self.knowledge.state_path, key)

    def _binding(self, ref):
        return self.db.execute("SELECT * FROM knowledge_document_files WHERE key=:key",
                               {"key": _object_key(ref)}).fetchone()

    def saved_from(self, research, spec, record):
        reader = spec.get("domain", {}).get("session_id")
        if not reader or normalize_scope(record["scope"]) != normalize_scope(spec["scope"]):
            return None
        source = json_text(self.db.dialect, "c.request_json", "saved_from")
        row = self.db.execute(f"""SELECT {source} FROM knowledge_document_files f
            JOIN knowledge_document_commands c ON c.root=f.root AND c.path=f.path
            WHERE f.key=:key AND f.root=:root AND c.result_ref_json=:ref AND c.complete=1""",
            {"key": _object_key(record["ref"]), "root": spec.get("workspace_root"), "ref": encoded(record["ref"])}).fetchone()
        if row and row[0]:
            location = json.loads(row[0])
            directory = _session_directory(research, spec, location["session_id"])
            saved = location.get("session_working_directory", location["working_directory"])
            if (directory and tool_location(directory) == saved
                    and (reader == location["session_id"] or _session_directory(research, spec, reader))):
                return location

    def read(self, ref, *, scope):
        page = self.universe.read(ref, scope=scope)
        record = page["object"]
        if record["kind"] not in {"note", "topic"}:
            raise ValueError("Editable knowledge documents are notes or topics")
        body = self.universe.read_bytes(ref, scope=scope, first_page=page).decode("utf-8")
        relations, cursor = [], None
        while True:
            page = self.universe.related(ref, scope=scope, cursor=cursor, limit=100)
            relations.extend(page["items"])
            cursor = page["next_cursor"]
            if not cursor:
                break
        binding = self._binding(ref)
        from .document_files import view as file_sync
        observed = file_sync(binding)
        return {"object": record, "text": body, "path": binding["path"] if binding else "",
                "relations": relations, "profile": document_profile.read(record["metadata"]),
                "citations": citation_settings.read(record["metadata"]),
                **({"file_sync": observed} if observed else {})}

    def _latest_ref(self, ref, scope):
        return self.universe.history(ref["object_id"], origin=ref["origin"], scope=scope, limit=1)["items"][0]["ref"]

    def _latest(self, ref, scope):
        return self.read(self._latest_ref(ref, scope), scope=scope)

    def _file(self, path):
        try:
            return self.gateway.read_text(path)
        except HarnessError as error:
            if error.status != 404:
                raise
        except FileNotFoundError:
            pass
        return None

    def _path_available(self, root, path):
        if self._adoption_taken(root, path):
            return False
        if callable(getattr(self.gateway, "observe_files", None)):
            observed = self.gateway.observe_files([path])["items"][0]
            if observed["state"] == "error":
                raise OSError(observed["message"])
            return observed["state"] == "missing"
        return self._file(path) is None

    @staticmethod
    def _requested_path(path, kind, root):
        if not isinstance(path, str) or not path:
            raise ValueError("A document path must be a nonempty workspace-relative Markdown path")
        relative = PurePosixPath(path)
        area = ("Knowledge", "notes") if kind == "note" else ("Universe", "topics")
        if (relative.is_absolute() or ".." in relative.parts or "\\" in path
                or relative.parts[:2] != area or len(relative.parts) < 3
                or relative.suffix.lower() not in {".md", ".markdown"}
                or not (Path(root) / relative).resolve().is_relative_to(Path(root).resolve())):
            raise ValueError(f"Save {kind} Markdown within {'/'.join(area)}, including its subject subdirectories")
        return relative.as_posix()

    def _path(self, title, kind, root):
        directory = "Knowledge/notes" if kind == "note" else "Universe/topics"
        name = _safe_name(title)
        if not name.lower().endswith(".md"):
            name += ".md"
        stem = PurePosixPath(filename({"title": name, "kind": kind, "media_type": "text/markdown"})).stem
        for number in count(1):
            suffix = "" if number == 1 else f" ({number})"
            path = f"{directory}/{stem}{suffix}.md"
            if self._path_available(root, path):
                return path

    @staticmethod
    def _conflict(message, request, base, current, working):
        return DocumentConflict(message, base=base, current=current,
                                incoming_text=request["text"], working_text=working)

    def _plan(self, request, scope, *, path=None):
        base_ref = request.get("base_ref")
        if base_ref is None:
            return {"object_id": "document_" + uuid4().hex, "expected_version": None,
                "kind": request["kind"], "title": request["title"], "text": request["text"],
                "metadata": _incoming_metadata(request) or {}, "sources": request.get("sources", []),
                "relations": request.get("relations", []), "working_text": None}
        base = self.read(base_ref, scope=scope)
        current = self._latest(base_ref, scope)
        for document in (base, current):
            if normalize_scope(document["object"]["scope"]) != scope:
                raise ValueError("Save a document in its existing owner scope")
            if document["object"]["kind"] != request["kind"]:
                raise ValueError("A document revision retains its original kind")
        binding = self._binding(base_ref)
        path = path or current["path"]
        working = self._file(path) if path else None
        try:
            if "working_text" in request:
                if request["working_text"] != working:
                    raise merge.MergeConflict("The working file changed again; review the latest text")
                local = current["text"]
            elif binding and working is not None:
                file_ref = json.loads(binding["file_ref_json"]) if binding["file_ref_json"] else None
                original = self.universe.read_bytes(file_ref, scope=scope).decode("utf-8") if file_ref else ""
                local = merge.text(original, current["text"], working)
            else:
                local = current["text"]
            body = merge.text(base["text"], local, request["text"])
            title = merge.value(base["object"]["title"], current["object"]["title"], request["title"])
            attributes = {}
            incoming_metadata = _incoming_metadata(request, base["object"]["metadata"])
            for name in ("metadata", "sources", "relations"):
                before = _authored_relations(_relations(base)) if name == "relations" else base["object"][name]
                now = _authored_relations(_relations(current)) if name == "relations" else current["object"][name]
                if name == "metadata" and incoming_metadata is not None:
                    attributes[name] = merge.metadata(before, now, incoming_metadata)
                elif name not in request:
                    attributes[name] = now
                else:
                    incoming = _authored_relations(request[name]) if name == "relations" else request[name]
                    attributes[name] = merge.value(before, now, incoming)
        except merge.MergeConflict as error:
            raise self._conflict(str(error), request, base, current, working) from error
        return {"object_id": base_ref["object_id"], "expected_version": current["object"]["ref"]["version_id"],
                "kind": request["kind"], "title": title, "text": body, **attributes, "working_text": working,
                "retained_citations": {"bindings": current["citations"]["bindings"], "relations": _relations(current)}}

    def _linked_plan(self, request, scope, *, path=None):
        plan = _source_links(self._plan(request, scope, path=path))
        retained_citations = plan.pop("retained_citations", None)
        profile = document_profile.read(plan["metadata"])
        plan["relations"] = _authored_relations(plan["relations"])
        if path is None and request.get("base_ref"):
            binding = self._binding(request["base_ref"])
            path = binding["path"] if binding else None
        plan["relations"] = document_links.relations(self, plan, scope, path, request.get("base_ref"))
        plan["relations"] = document_profile.relations(profile, plan["relations"])
        plan["relations"] = citation_settings.relations(citation_settings.read(plan["metadata"]), plan["relations"],
            universe=self.universe, scope=scope, reference_scope=self.reference_scope, retained=retained_citations)
        return plan

    def save(self, *, scope, command_id, kind, title, text, **options):
        return self._save(scope=scope, command_id=command_id, kind=kind, title=title, text=text, **options)

    def save_from_run(self, research, spec, *, command_id, **options):
        return self._save(_save_location(research, spec), scope=spec["scope"], command_id=command_id, **options)

    def sync_file(self, *, scope, command_id, base_ref, text):
        """Merge an observed file edit, reusing an already-published merged version."""
        scope = normalize_scope(scope)
        with self._lock(_object_key(base_ref)):
            base = self.read(base_ref, scope=scope)
            request = {"scope": scope, "command_id": command_id, "base_ref": base_ref,
                       "kind": base["object"]["kind"], "title": base["object"]["title"],
                       "text": text, "working_text": text}
            plan = self._linked_plan(request, scope)
            current = self._latest(base_ref, scope)
            attributes = all(plan[name] == current["object"][name]
                             for name in ("kind", "title", "metadata", "sources"))
            relations = sorted(encoded(item) for item in plan["relations"]) == sorted(
                encoded(item) for item in _relations(current))
            if attributes and relations and plan["text"] == current["text"]:
                self._materialize(current["object"], current["path"], plan, request,
                                  str(self.knowledge._workspace_root()), scope)
                return self.read(current["object"]["ref"], scope=scope)
        # _save rechecks the working file and the current version under the same
        # owner lock, including another edit made after the comparison above.
        return self._save(**request)

    def adopt_file(self, *, scope, command_id, path, kind="note", title, text, _new_only=False, **options):
        """Register an existing Markdown working file through the same save owner."""
        root = self.knowledge._workspace_root()
        relative = PurePosixPath(path)
        if (root is None or relative.is_absolute() or not relative.parts or ".." in relative.parts
                or "\\" in path or not (Path(root) / path).resolve().is_relative_to(Path(root).resolve())):
            raise ValueError("The Markdown file must belong to the user workspace")
        if relative.suffix.lower() not in {".md", ".markdown"}:
            raise ValueError("An editable vault file must be Markdown")
        path, root = relative.as_posix(), str(root)
        with self._lock("document-file:" + encoded([root, path])):
            command = self.db.execute("SELECT request_json FROM knowledge_document_commands WHERE key=:key",
                                     {"key": encoded([normalize_scope(scope), command_id])}).fetchone()
            if command:
                saved = json.loads(command["request_json"])
                supplied = {"scope": normalize_scope(scope), "command_id": command_id,
                            "kind": saved["kind"], "title": title, "text": text, **options}
                comparable = {key: value for key, value in saved.items() if key not in {"adopt_path", "base_ref"}}
                if supplied != comparable or saved.get("adopt_path", path) != path:
                    raise UniverseConflict("conflict", "This document command already contains a different import")
                return self._save(**saved)
            if _new_only and self._adoption_taken(root, path):
                return None
            binding = self.db.execute("SELECT key FROM knowledge_document_files WHERE root=:root AND path=:path",
                                      {"root": root, "path": path}).fetchone()
            if binding:
                origin, object_id = json.loads(binding["key"])
                record = self.universe.history(object_id, origin=origin, scope=scope, limit=1)["items"][0]
                return self.save(scope=scope, command_id=command_id, kind=record["kind"], title=title,
                                 text=text, base_ref=record["ref"], **options)
            if self._file(path) != text:
                raise UniverseConflict("conflict", "The Markdown file changed before importing; read it again")
            return self._save(scope=scope, command_id=command_id, kind=kind, title=title,
                              text=text, adopt_path=path, _new_only=_new_only, **options)

    def _adoption_taken(self, root, path):
        return (document_path_taken(self.db, root, path) or self.db.execute(
            "SELECT 1 FROM knowledge_files WHERE path_key=:key",
            {"key": identity([root, path.casefold()])}).fetchone() is not None)

    def _save(self, saved_from=None, /, *, scope, command_id, kind, title, text, path=None, adopt_path=None,
              _new_only=False, _link_key=None, **options):
        if kind not in {"note", "topic"} or not isinstance(title, str) or not title.strip():
            raise ValueError("Choose note or topic and a nonempty title")
        if not isinstance(text, str) or not isinstance(command_id, str) or not command_id:
            raise ValueError("Document save requires text and a command_id")
        if options.keys() - {"base_ref", "sources", "relations", "metadata", "profile", "citations", "working_text"}:
            raise ValueError("Unknown document save field")
        if "sources" in options and (not isinstance(options["sources"], list) or any(
                not isinstance(ref, dict) or not all(isinstance(ref.get(name), str) and ref[name]
                    for name in ("origin", "object_id", "version_id")) for ref in options["sources"])):
            raise ValueError("Document sources must be exact origin/object_id/version_id references")
        scope = normalize_scope(scope)
        root = self.knowledge._workspace_root()
        if root is None or self.gateway is None:
            raise ValueError("Document saving requires the user workspace file service")
        root = str(root)
        requested_path = self._requested_path(path, kind, root) if path is not None else None
        if requested_path and adopt_path is not None:
            raise ValueError("Choose a new document path or adopt an existing file")
        request = {"scope": scope, "command_id": command_id, "kind": kind, "title": title, "text": text, **options}
        if requested_path is not None:
            request["path"] = requested_path
        if adopt_path is not None:
            request["adopt_path"] = adopt_path
        accepted = encoded({**request, "saved_from": saved_from} if saved_from else request)
        key = encoded([scope, command_id])
        owner = _object_key(options["base_ref"]) if options.get("base_ref") else key
        with self._lock(owner) as check:
            row = self.db.execute("SELECT * FROM knowledge_document_commands WHERE key=:key", {"key": key}).fetchone()
            if row and row["request_json"] != accepted:
                previous = json.loads(row["request_json"])
                previous.pop("saved_from", None)
                if encoded(previous) != encoded(request):
                    raise UniverseConflict("conflict", "This document command already contains a different edit")
            if row and row["root"] != root:
                raise UniverseConflict("conflict", "This document command belongs to another workspace location")
            if row and row["complete"]:
                return self.read(json.loads(row["result_ref_json"]), scope=scope)
            if row is None and _link_key is not None:
                from .document_link_index import source
                indexed = source(self.db, _link_key)
                binding = self._binding(options["base_ref"])
                reference = encoded(options["base_ref"])
                if (indexed is None or indexed["command_key"] is not None or binding is None
                        or indexed["indexed_ref_json"] != reference or binding["file_ref_json"] != reference):
                    return None
                latest = self.universe.history(options["base_ref"]["object_id"],
                    origin=options["base_ref"]["origin"], scope=scope, limit=1)["items"][0]
                if latest["ref"] != options["base_ref"]:
                    return None
            publication_id = "knowledge-document:" + identity([scope, command_id])
            if row:
                plan = json.loads(row["plan_json"])
                path = row["path"]
            else:
                binding = self._binding(options["base_ref"]) if options.get("base_ref") else None
                if binding and requested_path is not None and binding["path"] != requested_path:
                    raise UniverseConflict("conflict", "A document revision retains its existing file path; omit path or use the saved path")
                plan = self._linked_plan(request, scope, path=adopt_path or requested_path)
                if adopt_path is not None:
                    plan["working_text"] = text
                with self._lock("document-paths:" + root) as check_path:
                    path = binding["path"] if binding else adopt_path or requested_path or self._path(title, kind, root)
                    if requested_path is not None and binding is None and not self._path_available(root, path):
                        raise UniverseConflict("conflict", "This path already contains a file or document; read and revise the existing document through base_ref")
                    if adopt_path is not None and binding is None:
                        if _new_only and self._adoption_taken(root, path):
                            return None
                        if document_path_taken(self.db, root, path):
                            raise UniverseConflict("conflict", "The Markdown file already has a document publication")
                    check()
                    check_path()
                    with self.db.transaction(write=True, owner=("knowledge-document", key)):
                        self.db.execute("""INSERT INTO knowledge_document_commands
                            (key,request_json,root,path,plan_json) VALUES(:key,:request,:root,:path,:plan)""",
                            {"key": key, "request": accepted, "root": root, "path": path, "plan": encoded(plan)})
                        if _link_key is not None:
                            self.db.execute("UPDATE knowledge_document_link_sources SET command_key=:command WHERE key=:key",
                                            {"key": _link_key, "command": key})
            record = self.universe.publication_receipt(publication_id, scope=scope)
            if record is None:
                if row and options.get("base_ref"):
                    plan = self._linked_plan(request, scope, path=path)
                    with self.db.transaction(write=True, owner=("knowledge-document", key)):
                        self.db.execute("UPDATE knowledge_document_commands SET plan_json=:plan WHERE key=:key",
                                        {"key": key, "plan": encoded(plan)})
                check()
                record = self.universe.publish(command_id=publication_id, scope=scope,
                    media_type="text/markdown; charset=utf-8", **{k: v for k, v in plan.items() if k != "working_text"})
            check()
            self._materialize(record, path, plan, request, root, scope)
            with self.db.transaction(write=True, owner=("knowledge-document", key)):
                self.db.execute("""UPDATE knowledge_document_commands SET complete=1,plan_json=NULL,result_ref_json=:ref
                    WHERE key=:key""", {"key": key, "ref": encoded(record["ref"])})
                self.db.execute("""UPDATE knowledge_document_link_sources SET command_key=NULL
                    WHERE key=:source AND command_key=:command""",
                    {"source": _object_key(record["ref"]), "command": key})
            return self.read(record["ref"], scope=scope)

    def _materialize(self, record, path, plan, request, root, scope):
        ref = record["ref"]
        with self.db.transaction(write=True, owner=("knowledge-document", _object_key(ref))):
            self.db.execute("""INSERT INTO knowledge_document_files(key,root,path,scope_json) VALUES(:key,:root,:path,:scope)
                ON CONFLICT(key) DO NOTHING""", {"key": _object_key(ref), "root": root, "path": path,
                                                "scope": encoded(scope)})
        if self._latest_ref(ref, scope) != ref:
            return
        working = self._file(path)
        if working != plan["text"]:
            if working != plan["working_text"]:
                base = self.read(request["base_ref"], scope=scope) if request.get("base_ref") else None
                raise self._conflict("The working file changed during saving; review both versions",
                                     request, base, self.read(ref, scope=scope), working)
            self.gateway.ensure_directory(str(PurePosixPath(path).parent))
            digest = hashlib.sha256(working.encode("utf-8")).hexdigest() if working is not None else ""
            try:
                self.gateway.write_text(path, plan["text"], expected_sha256=digest)
            except HarnessError as error:
                if error.status != 409:
                    raise
                base = self.read(request["base_ref"], scope=scope) if request.get("base_ref") else None
                raise self._conflict("The working file changed during saving; review both versions",
                                     request, base, self.read(ref, scope=scope), self._file(path)) from error
        from . import document_link_index
        prepared = document_link_index.prepare(record, path, plan["text"], plan["relations"])
        with self._lock("document-paths:" + root) as check_path:
            check_path()
            with self.db.transaction(write=True, owner=("knowledge-document", _object_key(ref))):
                self.db.execute("""UPDATE knowledge_document_files SET file_ref_json=:ref,scope_json=:scope,
                    observation_json=NULL WHERE key=:key""",
                    {"key": _object_key(ref), "ref": encoded(ref), "scope": encoded(scope)})
                document_link_index.register(self.db, _object_key(ref), root, scope, prepared)
