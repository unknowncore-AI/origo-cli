"""Bring registered working-file edits back through KnowledgeDocuments.

Filesystem observations choose work; the existing file reference, document save
command and Universe version retain content and decide concurrent edits.
"""
from datetime import datetime, timezone
import hashlib
import json
import time

from ..client import HarnessError
from ..storage.sql import json_text
from ._storage import encoded, identity
from .client import UniverseConflict


def view(binding):
    saved = json.loads(binding["observation_json"]) if binding and binding["observation_json"] else None
    if saved is None:
        return None
    result = {name: saved[name] for name in ("state", "observed_at", "message") if name in saved}
    if saved.get("file_ref") != binding["file_ref_json"]:
        result = {"state": "pending", "observed_at": saved["observed_at"]}
    return result


class KnowledgeDocumentFiles:
    def __init__(self, knowledge):
        self.knowledge = knowledge
        self.db = knowledge.db
        self.documents = knowledge.documents()
        self.gateway = knowledge.gateway

    def _remember(self, row, observation):
        reference = "file_ref_json IS NULL" if row["file_ref_json"] is None else "file_ref_json=:ref"
        with self.db.transaction(write=True, owner=("knowledge-document", row["key"])):
            self.db.execute(f"""UPDATE knowledge_document_files SET observation_json=:observation
                WHERE key=:key AND {reference}""",
                {"key": row["key"], "ref": row["file_ref_json"], "observation": encoded(observation)})

    def _observation(self, row, stamp, *, now, state, **extra):
        return {"signature": stamp.get("signature"), "file_state": stamp["state"],
                "file_ref": row["file_ref_json"], "state": state, "seen_at": now,
                "observed_at": datetime.fromtimestamp(now, timezone.utc).isoformat(), **extra}

    def _observe(self, row, stamp, *, now, writes):
        old = json.loads(row["observation_json"]) if row["observation_json"] else None
        same = old is not None and (old.get("signature"), old.get("file_state"), old.get("file_ref")) == (
            stamp.get("signature"), stamp["state"], row["file_ref_json"])
        if stamp["state"] != "present":
            if not same:
                extra = {"message": stamp["message"]} if stamp.get("message") else {}
                self._remember(row, self._observation(row, stamp, now=now, state=stamp["state"], **extra))
            return 0
        if not same:
            self._remember(row, self._observation(row, stamp, now=now, state="pending"))
            return 0
        if old["state"] != "pending" or now - old["seen_at"] < 0.5 or not writes:
            return 0
        try:
            self._sync(row, stamp, old, now=now)
        except UniverseConflict as error:
            self._remember(row, {**old, "state": "conflict", "message": str(error)})
        except UnicodeError:
            self._remember(row, {**old, "state": "error", "message": "The Markdown working file is not valid UTF-8"})
        except FileNotFoundError:
            self._remember(row, {**old, "state": "missing", "file_state": "missing", "signature": None})
        except HarnessError as error:
            if error.status != 404:
                raise
            self._remember(row, {**old, "state": "missing", "file_state": "missing", "signature": None})
        return 1

    def _sync(self, row, stamp, old, *, now):
        scope = json.loads(row["scope_json"])
        if old.get("command_id"):
            command = self.db.execute("SELECT request_json FROM knowledge_document_commands WHERE key=:key",
                {"key": encoded([scope, old["command_id"]])}).fetchone()
            if command:
                result = self.documents._save(**json.loads(command["request_json"]))
                self._saved(row, stamp, result, now=now)
                return
        body = self.gateway.read_text(row["path"])
        after = self.gateway.observe_files([row["path"]])["items"][0]
        if after != stamp:
            self._remember(row, self._observation(row, after, now=now, state="pending"))
            return
        base = self.documents.read(json.loads(row["file_ref_json"]), scope=scope)
        if body == base["text"]:
            self._remember(row, self._observation(row, stamp, now=now, state="synced"))
            return
        command_id = "knowledge-file:" + identity([row["key"], row["file_ref_json"], stamp["signature"],
                                                   hashlib.sha256(body.encode("utf-8")).hexdigest()])
        self._remember(row, {**old, "command_id": command_id})
        result = self.documents.sync_file(scope=scope, command_id=command_id,
                                         base_ref=base["object"]["ref"], text=body)
        self._saved(row, stamp, result, now=now)

    def _saved(self, row, stamp, result, *, now):
        binding = self.documents._binding(result["object"]["ref"])
        after = self.gateway.observe_files([row["path"]])["items"][0]
        # A merge can write the file, and an editor can save again immediately.
        # Re-observe changed bytes rather than treating the returned version as
        # evidence that a later working file already matches it.
        state = "synced" if after == stamp and encoded(result["object"]["ref"]) == binding["file_ref_json"] else "pending"
        self._remember(binding, self._observation(binding, after, now=now, state=state))

    def advance(self, *, after="", through=None, limit=128, write_limit=8, now=None, new_files=None):
        capabilities = None
        if callable(getattr(self.gateway, "file_page", None)):
            capabilities = self.gateway.capabilities()
            if self.knowledge.workspace_root is None:
                self.knowledge.workspace_root = capabilities["workspace_root"]
        root = str(self.knowledge._workspace_root())
        now = time.time() if now is None else now
        present = "root=:root AND scope_json IS NOT NULL AND file_ref_json IS NOT NULL"
        if through is None:
            last = self.db.execute(f"SELECT key FROM knowledge_document_files WHERE {present} ORDER BY key DESC LIMIT 1",
                                   {"root": root}).fetchone()
            through = last["key"] if last else ""
        phase = json_text(self.db.dialect, "observation_json", "state")
        pending = self.db.execute(f"""SELECT * FROM knowledge_document_files
            WHERE {present} AND {phase}='pending' ORDER BY key LIMIT :limit""",
            {"root": root, "limit": write_limit}).fetchall()
        from .document_link_work import DocumentLinkWork
        links = DocumentLinkWork(self)
        link_rows = links.pending(root, max(0, write_limit - len(pending)))
        rows = self.db.execute(f"""SELECT * FROM knowledge_document_files WHERE {present}
            AND key>:after AND key<=:through ORDER BY key LIMIT :limit""",
            {"root": root, "after": after, "through": through, "limit": limit}).fetchall()
        selected = {row["key"]: row for row in [*pending, *link_rows, *rows]}
        link_work = links.candidates(selected.values())
        pending_work = bool(pending or link_rows or link_work)
        writes = 0
        new_files = {} if new_files is None else new_files
        if capabilities and capabilities.get("default_scope") and capabilities["workspace_root"] == root:
            from .document_discovery import DocumentDiscovery
            scope = {key: capabilities["default_scope"][key] for key in ("user_id", "workspace_id")}
            writes = DocumentDiscovery(self, root, scope).advance(new_files, limit=min(limit, 128),
                write_limit=max(1, write_limit // 2) if pending_work and write_limit else write_limit, now=now)
        if selected:
            page = self.gateway.observe_files([row["path"] for row in selected.values()])
            observations = {item["path"]: item for item in page["items"]}
            for row in selected.values():
                writes += self._observe(row, observations[row["path"]], now=now, writes=writes < write_limit)
            # A later file edit or target arrival remains pending for the next
            # page; candidates still re-read their owner before doing work.
            for row in link_work:
                writes += links.advance(row, now=now, writes=writes < write_limit)
        if not rows or rows[-1]["key"] == through:
            return {"after": "", "through": None, "new_files": new_files}
        return {"after": rows[-1]["key"], "through": through, "new_files": new_files}
