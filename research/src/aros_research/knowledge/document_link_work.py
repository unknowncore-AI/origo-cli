"""Continue indexed links using the document save and working-file owners."""
import json

from ..client import HarnessError
from ._storage import encoded, identity
from .client import UniverseConflict
from .documents import DocumentConflict, _relations
from . import document_link_index as index, document_links


class DocumentLinkWork:
    def __init__(self, files):
        self.files, self.db, self.documents, self.gateway = files, files.db, files.documents, files.gateway

    def pending(self, root, limit):
        return index.pending(self.db, root, limit)

    @staticmethod
    def needs_index(row, head):
        return head is None or head["indexed_ref_json"] != row["file_ref_json"]

    def candidates(self, rows):
        rows = list(rows)
        heads = index.sources(self.db, (row["key"] for row in rows))
        return [row for row in rows if self.needs_index(row, heads.get(row["key"])) or
                heads[row["key"]]["command_key"] is not None or
                heads[row["key"]]["generation"] > heads[row["key"]]["checked_generation"]]

    def _index(self, row):
        with self.documents._lock(row["key"]) as check:
            row = self.db.execute("SELECT * FROM knowledge_document_files WHERE key=:key",
                                  {"key": row["key"]}).fetchone()
            if not self.needs_index(row, index.source(self.db, row["key"])):
                return 0
            scope = json.loads(row["scope_json"])
            document = self.documents.read(json.loads(row["file_ref_json"]), scope=scope)
            prepared = index.prepare(document["object"], row["path"], document["text"], _relations(document))
            with self.documents._lock("document-paths:" + row["root"]) as check_path:
                check()
                check_path()
                with self.db.transaction(write=True, owner=("knowledge-document", row["key"])):
                    index.register(self.db, row["key"], row["root"], scope, prepared)
        return 1

    def advance(self, row, *, now, writes):
        if not writes:
            return 0
        row = self.db.execute("SELECT * FROM knowledge_document_files WHERE key=:key",
                              {"key": row["key"]}).fetchone()
        head = index.source(self.db, row["key"])
        if self.needs_index(row, head):
            return self._index(row)
        if head["command_key"] is None and head["generation"] <= head["checked_generation"]:
            return 0
        observation = json.loads(row["observation_json"]) if row["observation_json"] else None
        if observation and observation["state"] != "synced":
            return 0
        try:
            self._advance(row, head, now=now)
        except DocumentConflict:
            stamp = self.gateway.observe_files([row["path"]])["items"][0]
            self.files._observe(row, stamp, now=now, writes=False)
        except UniverseConflict as error:
            stamp = self.gateway.observe_files([row["path"]])["items"][0]
            self.files._remember(row, self.files._observation(row, stamp, now=now, state="conflict", message=str(error)))
        except UnicodeError:
            stamp = self.gateway.observe_files([row["path"]])["items"][0]
            self.files._remember(row, self.files._observation(row, stamp, now=now, state="error",
                message="The Markdown working file is not valid UTF-8"))
        except (FileNotFoundError, HarnessError) as error:
            if isinstance(error, HarnessError) and error.status != 404:
                raise
            stamp = self.gateway.observe_files([row["path"]])["items"][0]
            self.files._observe(row, stamp, now=now, writes=False)
        return 1

    def _advance(self, row, head, *, now):
        scope = json.loads(row["scope_json"])
        stamp = self.gateway.observe_files([row["path"]])["items"][0]
        if head["command_key"] is not None:
            command = self.db.execute("SELECT request_json FROM knowledge_document_commands WHERE key=:key",
                                      {"key": head["command_key"]}).fetchone()
            result = self.documents._save(**json.loads(command["request_json"]))
            self.files._saved(row, stamp, result, now=now)
            return
        ref = json.loads(head["indexed_ref_json"])
        latest = self.documents.universe.history(ref["object_id"], origin=ref["origin"], scope=scope, limit=1)["items"][0]
        if latest["ref"] != ref:
            index.acknowledge(self.db, head)
            return
        document = self.documents.read(ref, scope=scope)
        if stamp["state"] != "present" or self.gateway.read_text(row["path"]) != document["text"]:
            self.files._observe(row, stamp, now=now, writes=False)
            return
        original = _relations(document)
        plan = {"kind": document["object"]["kind"], "text": document["text"], "relations": original}
        relations = document_links.relations(self.documents, plan, scope, row["path"], ref)
        if sorted(map(encoded, relations)) == sorted(map(encoded, original)):
            index.acknowledge(self.db, head)
            return
        command_id = "knowledge-links:" + identity([scope, ref, head["generation"], relations])
        result = self.documents._save(scope=scope, command_id=command_id, kind=document["object"]["kind"],
            title=document["object"]["title"], text=document["text"], working_text=document["text"], base_ref=ref,
            relations=relations, _link_key=row["key"])
        if result is not None:
            self.files._saved(row, stamp, result, now=now)
