"""Find ordinary Markdown in the two managed writing areas, in bounded pages."""
import json
import logging
from pathlib import PurePosixPath

from ..client import HarnessError
from ._storage import encoded, identity
from .client import UniverseConflict
from .documents import DocumentConflict
from .markdown_links import title

LOG = logging.getLogger(__name__)
ADOPTION = "knowledge-file-adopt:"
WRITING_AREAS = (("Knowledge/notes", "note"), ("Universe/topics", "topic"))


class DocumentDiscovery:
    def __init__(self, files, root, scope):
        self.files, self.root, self.scope = files, root, scope
        self.db, self.documents, self.gateway = files.db, files.documents, files.gateway

    def _command(self, path):
        return self.db.execute("""SELECT request_json,complete FROM knowledge_document_commands
            WHERE root=:root AND path=:path AND complete=0 LIMIT 1""",
            {"root": self.root, "path": path}).fetchone()

    def _saved_request(self, command):
        if command is not None and not command["complete"]:
            request = json.loads(command["request_json"])
            if request["command_id"].startswith(ADOPTION) and request["scope"] == self.scope:
                return request
        return None

    def _held_conflict(self, path, request, stamp):
        rows = self.db.execute("""SELECT file_ref_json,observation_json FROM knowledge_document_files
            WHERE root=:root AND path=:path AND scope_json=:scope""",
            {"root": self.root, "path": path, "scope": encoded(self.scope)}).fetchall()
        for row in rows:
            old = json.loads(row["observation_json"]) if row["observation_json"] else None
            if old and old["state"] == "conflict" and old.get("command_id") == request["command_id"] and (
                    old.get("signature"), old.get("file_state"), old.get("file_ref")) == (
                    stamp.get("signature"), stamp["state"], row["file_ref_json"]):
                return True
        return False

    def _page(self, state, limit):
        if not state.get("current"):
            if not state.get("directories"):
                state["directories"] = [{"path": path, "kind": kind} for path, kind in reversed(WRITING_AREAS)]
            state["current"] = state["directories"].pop()
        current = state["current"]
        try:
            page = self.gateway.file_page(current["path"], cursor=current.get("cursor"), max_entries=limit)
        except HarnessError as error:
            if error.status != 404:
                raise
            if current.get("cursor"):
                current.pop("cursor")  # A restarted Host loses only enumeration, not saved documents.
            else:
                state["current"] = None
            return []
        candidates, children = [], []
        for entry in page["entries"]:
            path = PurePosixPath(entry["path"])
            if path.name.startswith("."):
                continue
            if entry["kind"] == "directory":
                children.append({"path": path.as_posix(), "kind": current["kind"]})
            elif entry["kind"] == "file" and path.suffix.lower() in {".md", ".markdown"}:
                command = self._command(entry["path"])
                if self._saved_request(command) or not self.documents._adoption_taken(self.root, entry["path"]):
                    candidates.append({"path": entry["path"], "kind": current["kind"]})
        if page.get("next_cursor"):
            state["directories"].append({**current, "cursor": page["next_cursor"]})
        state["directories"].extend(reversed(children))
        state["current"] = None
        return candidates

    def advance(self, state, *, limit, write_limit, now):
        if not state.get("pending"):
            state["pending"] = self._page(state, limit)
        candidates = state["pending"]
        if not candidates:
            return 0
        paths = [path for item in candidates for path in (item["path"], item["path"] + ".source.json")]
        observations = {item["path"]: item for item in self.gateway.observe_files(paths)["items"]}
        remaining, writes = [], 0
        for candidate in candidates:
            if writes >= write_limit:
                remaining.append(candidate)
                continue
            path = candidate["path"]
            stamp = observations[path]
            command = self._command(path)
            request = self._saved_request(command)
            command_id = request["command_id"] if request is not None else None
            try:
                if request is not None:
                    if self._held_conflict(path, request, stamp):
                        continue
                    writes += 1
                    with self.documents._lock("document-file:" + encoded([self.root, path])):
                        result = self.documents._save(**request)
                    self.files._saved({"path": path}, stamp, result, now=now)
                    continue
                if self.documents._adoption_taken(self.root, path):
                    continue
                if stamp["state"] != "present" or observations[path + ".source.json"]["state"] != "missing":
                    continue
                if "stamp" not in candidate:
                    remaining.append({**candidate, "stamp": stamp, "seen_at": now})
                    continue
                if stamp != candidate["stamp"]:
                    continue  # Revisit an actively edited file next pass without holding up other directories.
                if now - candidate["seen_at"] < 0.5:
                    remaining.append(candidate)
                    continue
                writes += 1
                body = self.gateway.read_text(path)
                if not body.strip() or self.gateway.observe_files([path])["items"][0] != stamp:
                    continue
                command_id = ADOPTION + identity([self.scope, self.root, path, stamp["signature"]])
                result = self.documents.adopt_file(scope=self.scope, path=path, kind=candidate["kind"],
                    command_id=command_id,
                    title=title(body, path), text=body, _new_only=True)
                if result is not None:
                    self.files._saved({"path": path}, stamp, result, now=now)
            except DocumentConflict as error:
                current = error.details["document_conflict"]["current"]
                binding = self.documents._binding(current["object"]["ref"])
                after = self.gateway.observe_files([path])["items"][0]
                self.files._remember(binding, self.files._observation(binding, after, now=now,
                    state="conflict", command_id=command_id, message=str(error)))
                LOG.warning("Could not adopt Markdown %s: %s", path, error)
            except (UniverseConflict, UnicodeError) as error:
                LOG.warning("Could not adopt Markdown %s: %s", path, error)
            except FileNotFoundError:
                pass
            except HarnessError as error:
                if error.status != 404:
                    raise
        state["pending"] = remaining
        return writes
