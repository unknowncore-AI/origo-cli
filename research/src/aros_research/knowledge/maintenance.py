"""Incremental source revisions feeding the existing finite organization tasks."""
from copy import deepcopy
import json

from ..database import local_path
from ..storage.sql import json_text
from ._storage import encoded, identity, normalize_scope, operation_lock
from .organization_dependencies import advance as dependency_page, original, prepare as dependency_input
from .user_tasks import TERMINAL


TOPIC_KEY = "scope_key=:key AND origin=:origin AND object_id=:object"
SOURCE_KEY = TOPIC_KEY + " AND source_origin=:source_origin AND source_object_id=:source_object"


def _source(record):
    return {name: deepcopy(record[name]) for name in
            ("ref", "scope", "title", "kind", "neutral_overview_ref") if record.get(name) is not None}


class KnowledgeMaintenance:
    def __init__(self, knowledge):
        self.knowledge, self.db = knowledge, knowledge.db
        self.root = local_path(knowledge.state_path).parent / "knowledge-maintenance"

    def register(self, scope):
        """The two Knowledge entrances register only the scopes they actually use."""
        scope = normalize_scope(scope)
        if self.db.execute("SELECT 1 FROM knowledge_maintenance_scopes WHERE key=:key", {"key": identity(scope)}).fetchone():
            return
        with self.db.transaction(write=True, owner=("knowledge-maintenance", identity(scope))):
            self.db.execute("""INSERT INTO knowledge_maintenance_scopes(key,scope_json)
                VALUES(:key,:scope) ON CONFLICT(key) DO NOTHING""", {"key": identity(scope), "scope": encoded(scope)})

    def pending(self, *, rows):
        """Observe existing cursors without admitting caught-up scopes or moving them."""
        from .maintenance_contributions import pending as contribution_pending
        for row in rows:
            scope = json.loads(row["scope_json"])
            scan = json.loads(row["scan_json"]) if row["scan_json"] else {}
            if (any(name in scan for name in ("through", "source", "result_through", "result_event", "contribution"))
                    or self.db.execute("SELECT 1 FROM knowledge_maintenance_topics WHERE scope_key=:key LIMIT 1",
                                       {"key": identity(scope)}).fetchone() is not None
                    or contribution_pending(self, scope, scan.get("result_cursor", 0))
                    or self.knowledge.universe.changes(scope=scope, after=row["source_cursor"], limit=1,
                                                      searchable_only=True, include_count=False)["items"]):
                yield {"scope": scope}

    def _save(self, key, cursor, scan, check):
        check()
        with self.db.transaction(write=True, owner=("knowledge-maintenance", key)):
            self.db.execute("""UPDATE knowledge_maintenance_scopes SET source_cursor=:cursor,scan_json=:scan
                WHERE key=:key""", {"key": key, "cursor": cursor, "scan": encoded(scan)})

    def _changed(self, record):
        return record["revision"] > 1 and original(record)

    def _enqueue(self, key, item, cursor, check):
        source = _source(item["material"])
        check()
        with self.db.transaction(write=True, owner=("knowledge-maintenance", key)):
            for document in item.get("affected_documents", []):
                values = {"key": key, "origin": document["ref"]["origin"], "object": document["ref"]["object_id"],
                    "source_origin": source["ref"]["origin"], "source_object": source["ref"]["object_id"]}
                previous = self.db.execute("SELECT pending_json,task_key FROM knowledge_maintenance_topics WHERE "
                                           + SOURCE_KEY, values).fetchone()
                if previous:
                    before = json.loads(previous["pending_json"])
                    if (before.get("source_revision", 0) > item["material"]["revision"]
                            or "source_revision" not in before and before["cursor"] > cursor):
                        continue
                pending = {"cursor": cursor, "source_revision": item["material"]["revision"],
                    "topic_ref": document["ref"], "source": {
                    **source, "previous_refs": document["source_refs"]}}
                if document.get("current_source"):
                    if previous is None:
                        continue
                    if previous["task_key"] is None:
                        self.db.execute("DELETE FROM knowledge_maintenance_topics WHERE " + SOURCE_KEY, values)
                        continue
                    pending["covered"] = True
                self.db.execute("""INSERT INTO knowledge_maintenance_topics
                    (scope_key,origin,object_id,source_origin,source_object_id,pending_json)
                    VALUES(:key,:origin,:object,:source_origin,:source_object,:pending)
                    ON CONFLICT(scope_key,origin,object_id,source_origin,source_object_id)
                    DO UPDATE SET pending_json=excluded.pending_json""", {**values, "pending": encoded(pending)})

    def _changes(self, key, scope, cursor, scan, check, limit):
        """Complete at most limit source/relation pages at a frozen round cut."""
        for _ in range(limit):
            item = scan.get("source")
            if item is not None:
                item = dependency_page(self.knowledge, item, scope)
                if "_dependency_scan" in item:
                    scan["source"] = item
                else:
                    self._enqueue(key, item, scan["event_cursor"], check)
                    cursor = scan.pop("event_cursor")
                    scan.pop("source")
                self._save(key, cursor, scan, check)
                continue
            page = self.knowledge.universe.changes(scope=scope, after=cursor, limit=20,
                                                   searchable_only=True, include_count=False)
            through = scan.setdefault("through", page["through"])
            entries = [entry for entry in page["items"] if entry["cursor"] <= through]
            candidates = [entry for entry in entries if self._changed(entry["object"])]
            current = self.knowledge.universe.select([entry["object"]["ref"] for entry in candidates],
                scope=scope, through=through, library_filter={"state": "active"})["items"] if candidates else []
            refs = {encoded(record["ref"]) for record in current}
            selected = next((entry for entry in candidates if encoded(entry["object"]["ref"]) in refs), None)
            if selected is not None:
                source = _source(selected["object"])
                source["revision"] = selected["object"]["revision"]
                item = dependency_input({"material": source}, track_current=True)
                item["_dependency_scan"]["through"] = through
                scan.update(source=item, event_cursor=selected["cursor"])
            else:
                cursor = min(page["next_after"], through)
            if cursor >= through and "source" not in scan:
                scan.pop("through", None)
                self._save(key, cursor, scan, check)
                return cursor, True
            self._save(key, cursor, scan, check)
        return cursor, False

    def _topic(self, key, scan):
        values = {"key": key}
        after = scan.get("topic_after")
        through = scan.get("topic_through")
        if through is None:
            last = self.db.execute("""SELECT origin,object_id FROM knowledge_maintenance_topics
                WHERE scope_key=:key ORDER BY origin DESC,object_id DESC LIMIT 1""", values).fetchone()
            if last is None:
                scan.pop("topic_after", None)
                return None
            through = scan["topic_through"] = [last["origin"], last["object_id"]]
        values.update(through_origin=through[0], through_object=through[1])
        bound = " AND (origin<:through_origin OR origin=:through_origin AND object_id<=:through_object)"
        where = ""
        if after:
            where = " AND (origin>:after_origin OR origin=:after_origin AND object_id>:after_object)"
            values.update(after_origin=after[0], after_object=after[1])
        row = self.db.execute("""SELECT origin,object_id FROM knowledge_maintenance_topics
            WHERE scope_key=:key""" + where + bound + " ORDER BY origin,object_id LIMIT 1", values).fetchone()
        if row is None and after:
            scan.pop("topic_after")
            scan.pop("topic_through")
            return self._topic(key, scan)
        if row:
            scan["topic_after"] = [row["origin"], row["object_id"]]
            return {"key": key, "origin": row["origin"], "object": row["object_id"]}
        return None

    def _settle(self, values, scope, check):
        """Consume only the exact versions frozen into a completed real task."""
        linked = self.db.execute("SELECT task_key FROM knowledge_maintenance_topics WHERE " + TOPIC_KEY
            + " AND task_key IS NOT NULL LIMIT 1", values).fetchone()
        if linked is None:
            return True
        saved = self.db.execute("SELECT operation_id,request_json FROM knowledge_user_tasks WHERE key=:task",
                                {"task": linked[0]}).fetchone()
        task = self.knowledge.user_tasks().get(saved["operation_id"], scope=scope)
        if task["status"] not in TERMINAL:
            return False
        request = json.loads(saved["request_json"])
        check()
        with self.db.transaction(write=True, owner=("knowledge-maintenance", values["key"])):
            for source in request["source_updates"]:
                selected = {**values, "source_origin": source["ref"]["origin"], "source_object": source["ref"]["object_id"]}
                row = self.db.execute("SELECT pending_json FROM knowledge_maintenance_topics WHERE " + SOURCE_KEY, selected).fetchone()
                if row is None:
                    continue
                pending = json.loads(row[0])
                if pending["source"]["ref"] == source["ref"] or pending.get("covered"):
                    self.db.execute("DELETE FROM knowledge_maintenance_topics WHERE " + SOURCE_KEY, selected)
                else:
                    self.db.execute("UPDATE knowledge_maintenance_topics SET task_key=NULL WHERE " + SOURCE_KEY, selected)
        return True

    def _importing(self, scope, source):
        dialect = self.db.dialect
        acquisition = json_text(dialect, "u.request_json", "acquisition_id")
        source_scope = f"COALESCE({json_text(dialect, 'u.request_json', 'acquisition_scope')},u.scope_json)"
        scope_match = (f"CAST(a.scope_json AS jsonb)=CAST({source_scope} AS jsonb)" if dialect == "postgresql"
                       else f"a.scope_json={source_scope}")
        fields = " AND ".join(f"{json_text(dialect, 'i.result_json', 'material', 'ref', name)}=:{name}"
                              for name in ("origin", "object_id", "version_id"))
        return self.db.execute(f"""SELECT 1 FROM knowledge_user_tasks u
            JOIN knowledge_acquisitions a ON a.operation_id={acquisition} AND {scope_match}
            JOIN knowledge_acquisition_items i ON i.task_key=a.key
            WHERE u.scope_json=:scope AND u.kind='organize'
              AND u.status IN ('pending','running','waiting','awaiting_model') AND {fields} LIMIT 1""",
            {"scope": encoded(scope), **source["ref"]}).fetchone() is not None

    def _reconcile(self, values, scope, rows, current, check, limit):
        """A completed import or human edit may already have updated the topic."""
        ready = []
        for row in rows:
            pending = json.loads(row["pending_json"])
            selected = {**values, "source_origin": row["source_origin"], "source_object": row["source_object_id"]}
            if self._importing(scope, pending["source"]):
                continue
            if pending.get("covered"):
                with self.db.transaction(write=True, owner=("knowledge-maintenance", values["key"])):
                    self.db.execute("DELETE FROM knowledge_maintenance_topics WHERE " + SOURCE_KEY, selected)
                continue
            if pending["topic_ref"] != current["ref"]:
                if limit == 0:
                    break
                item = pending.get("checking") or dependency_input({"material": pending["source"]}, track_current=True)
                checked_ref = pending.setdefault("checking_topic_ref", current["ref"])
                for _ in range(limit):
                    item = dependency_page(self.knowledge, item, scope)
                    limit -= 1
                    if "_dependency_scan" not in item:
                        break
                check()
                if "_dependency_scan" in item:
                    pending["checking"] = item
                else:
                    found = next((document for document in item.get("affected_documents", [])
                                  if document["ref"] == checked_ref), None)
                    if checked_ref != current["ref"]:
                        pending.pop("checking", None)
                        pending.pop("checking_topic_ref")
                        with self.db.transaction(write=True, owner=("knowledge-maintenance", values["key"])):
                            self.db.execute("UPDATE knowledge_maintenance_topics SET pending_json=:pending WHERE " + SOURCE_KEY,
                                            {**selected, "pending": encoded(pending)})
                        break
                    if found is None or found.get("current_source"):
                        with self.db.transaction(write=True, owner=("knowledge-maintenance", values["key"])):
                            self.db.execute("DELETE FROM knowledge_maintenance_topics WHERE " + SOURCE_KEY, selected)
                        continue
                    pending["topic_ref"] = current["ref"]
                    pending.pop("checking", None)
                    pending.pop("checking_topic_ref")
                with self.db.transaction(write=True, owner=("knowledge-maintenance", values["key"])):
                    self.db.execute("UPDATE knowledge_maintenance_topics SET pending_json=:pending WHERE " + SOURCE_KEY,
                                    {**selected, "pending": encoded(pending)})
                if "checking" in pending:
                    break
            ready.append(pending["source"])
        return ready

    def _admit(self, values, scope, check, limit):
        if not self._settle(values, scope, check):
            return None
        target = {name: json_text(self.db.dialect, "request_json", "topic_ref", name)
                  for name in ("origin", "object_id")}
        # An explicitly continued older task still owns its document, even
        # after its earlier source contribution left the pending set.
        if self.db.execute(f"""SELECT 1 FROM knowledge_user_tasks WHERE scope_json=:scope AND kind='organize'
            AND status IN ('pending','running','waiting','awaiting_model','paused')
            AND {target['origin']}=:origin AND {target['object_id']}=:object LIMIT 1""",
            {**values, "scope": encoded(scope)}).fetchone():
            return None
        rows = self.db.execute("SELECT source_origin,source_object_id,pending_json FROM knowledge_maintenance_topics WHERE "
            + TOPIC_KEY + " AND task_key IS NULL ORDER BY source_origin,source_object_id LIMIT 50", values).fetchall()
        if not rows:
            return None
        current = self.knowledge.universe.history(values["object"], origin=values["origin"], scope=scope, limit=1)["items"][0]
        if current.get("library", {}).get("state") != "active":
            return None
        sources = self._reconcile(values, scope, rows, current, check, limit)
        if not sources or not self.knowledge.user_configuration().get(scope, include_usage=False)["configured"]:
            return None
        operation = "knowledge-update:" + identity([scope, current["ref"], sources])
        tasks = self.knowledge.user_tasks()
        check()
        with self.db.transaction(write=True, owner=("knowledge-maintenance", values["key"]),
                                 owners=(("knowledge-user-task", identity([scope, operation])),)):
            task = tasks._prepare(scope=scope, operation_id=operation, kind="organize", configured=True,
                request={"topic_ref": current["ref"], "source_updates": sources, "title": current["title"]})
            for source in sources:
                self.db.execute("UPDATE knowledge_maintenance_topics SET task_key=:task WHERE " + SOURCE_KEY,
                    {**values, "source_origin": source["ref"]["origin"], "source_object": source["ref"]["object_id"],
                     "task": identity([scope, operation])})
        return task

    def advance(self, scope, *, page_limit=16):
        """Observe a bounded change page and admit at most one finite topic task."""
        scope = normalize_scope(scope)
        key = identity(scope)
        if type(page_limit) is not int or not 1 <= page_limit <= 100:
            raise ValueError("page_limit must be 1..100")
        with operation_lock(self.knowledge.state_path, self.root / (key + ".lock"), "knowledge-maintenance", key) as check:
            row = self.db.execute("SELECT source_cursor,scan_json FROM knowledge_maintenance_scopes WHERE key=:key",
                                  {"key": key}).fetchone()
            if row is None:
                raise KeyError(scope)
            scan = json.loads(row["scan_json"]) if row["scan_json"] else {}
            cursor, caught_up = self._changes(key, scope, row["source_cursor"], scan, check, page_limit)
            from .maintenance_contributions import advance as contributions
            contributions_ready = contributions(self, key, scope, cursor, scan, check, page_limit)
            selected = self._topic(key, scan) if caught_up and contributions_ready else None
            task = self._admit(selected, scope, check, page_limit) if selected else None
            self._save(key, cursor, scan, check)
            return {"scope": scope, "source_cursor": cursor, "caught_up": caught_up and contributions_ready,
                    "task": task, "pending": self.db.execute(
                        "SELECT 1 FROM knowledge_maintenance_topics WHERE scope_key=:key LIMIT 1", {"key": key}).fetchone() is not None}
