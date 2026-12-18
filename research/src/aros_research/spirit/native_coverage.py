"""Exact observations supplied to a published Spirit memory and its lineage."""
from collections import defaultdict
from hashlib import sha256
import json

from aros_research.core.store import encode
from aros_research.storage.sql import json_int


def message_digest(message):
    # Snapshot revisions and capture locations can differ for the same message.
    # Text, error state, tool identity/arguments and media references must not.
    value = {"role": message["role"], "content": message.get("content", []),
             "tool_calls": message.get("tool_calls", []), "tool_call_id": message.get("tool_call_id"),
             "is_error": message.get("is_error")}
    return sha256(encode(value).encode("utf-8")).hexdigest()


class NativeCoverage:
    def __init__(self, service, session_id, memory):
        self.service, self.session_id = service, session_id
        self.refs, self.loaded = defaultdict(list), {}
        from .memory import published_context
        published = published_context(memory)
        if not published or published["session_id"] != session_id:
            return
        db = service.db
        previous = json_int(db.dialect, "c.source_cut", "previous_revision")
        rows = service.store.all(f"""WITH RECURSIVE chain AS (
            SELECT session_id,revision,job_id,source_cut FROM research_spirit_memory
                WHERE session_id=:session AND revision=:revision AND through_event IS NOT NULL
            UNION ALL
            SELECT p.session_id,p.revision,p.job_id,p.source_cut FROM research_spirit_memory p
                JOIN chain c ON p.session_id=c.session_id AND p.revision={previous}
                WHERE p.revision<c.revision AND p.through_event IS NOT NULL)
            SELECT c.revision,c.job_id,c.source_cut,j.base_revision
            FROM chain c JOIN research_spirit_memory_jobs j
                ON j.id=c.job_id AND j.session_id=c.session_id AND j.published_revision=c.revision
            WHERE j.state='published' ORDER BY c.revision DESC""",
            {"session": session_id, "revision": published["revision"]})
        expected = published["revision"]
        for row in rows:
            cut = json.loads(row["source_cut"])
            request = json.loads(service.store.one("SELECT request FROM research_spirit_memory_jobs WHERE id=:job",
                                                  {"job": row["job_id"]})["request"])
            if (row["revision"] != expected or cut != request["source_cut"]
                    or cut.get("previous_revision") != row["base_revision"]
                    or (expected == published["revision"] and cut != published["source_cut"])):
                break
            supplied = defaultdict(dict)
            for record in request["records"]:
                if record["kind"] != "run_consumed":
                    continue
                native = record["record"]["native_source"]
                key = (native["run_id"], native.get("snapshot_id"), native["revision"])
                for message in record["record"]["new_native_messages"]:
                    supplied[key][(message["message_id"], message_digest(message))] = {
                        "kind": "session_spirit_memory", "session_id": session_id,
                        "job_id": row["job_id"], "revision": row["revision"], "view": "memory"}
            for ref in cut.get("native_refs", []):
                if (ref.get("session_id") == session_id and ref.get("job_id") == row["job_id"]
                        and ref.get("snapshot_id") and ref.get("run_id")):
                    self.refs[ref["run_id"]].append((ref, supplied[(ref["run_id"], ref["snapshot_id"], ref["revision"])]))
            expected = row["base_revision"]

    def _messages(self, run):
        result = {}
        for ref, supplied in self.refs.get(run["id"], []):
            if not supplied:
                continue
            saved = self.service.store.one("""SELECT snapshot
                FROM research_native_snapshots WHERE id=:snapshot AND run_id=:run
                    AND session_id=:session AND revision=:revision""",
                {"snapshot": ref["snapshot_id"], "run": run["id"], "session": self.session_id,
                 "revision": ref["revision"]})
            if not saved:
                continue
            spec = json.loads(saved["snapshot"])["spec"]
            if spec["domain"].get("session_id") != self.session_id or spec["scope"] != run["spec"]["scope"]:
                continue
            for key, view in supplied.items():
                result.setdefault(key, view)
        return result

    def match(self, run, message):
        if run["id"] not in self.refs or run["spec"].get("domain", {}).get("session_id") != self.session_id:
            return None
        key = (run["id"], encode(run["spec"]["scope"]))
        if key not in self.loaded:
            self.loaded[key] = self._messages(run)
        return self.loaded[key].get((message["message_id"], message_digest(message)))
