"""Readable user-level Knowledge Runs, projected from the existing native ledger."""
from __future__ import annotations

import json

from ..database import local_path
from ..storage.locks import operation_lock
from ..trace_native import project
from ._storage import encoded


def payload(row, *, through_event=None):
    return {"knowledge_task_id": row["task_id"], "native_run_id": row["run_id"],
            "directory": f"Knowledge/trace/Run-{row['position']:06d}",
            "actor": row["actor"], "through_event": through_event}


class KnowledgeTrace:
    """File delivery shares Knowledge's outbox; it never starts or repeats research."""

    def __init__(self, knowledge):
        self.knowledge, self.db = knowledge, knowledge.db

    def observe(self, task_id, snapshot):
        spec = snapshot["spec"]
        if spec["domain"].get("session_id"):
            return  # The Session's Research owner already exports this Run.
        with self.db.transaction(write=True, owner=("knowledge-trace", task_id)):
            row = self.db.execute("""SELECT rowid AS position,task_id,run_id,actor,spec_json
                FROM knowledge_tasks WHERE task_id=:task""", {"task": task_id}).fetchone()
            if row is None or row["run_id"] != spec["run_id"]:
                raise ValueError("Knowledge trace must belong to its saved task")
            saved_spec = json.loads(row["spec_json"])
            if any(saved_spec[key] != spec[key] for key in ("scope", "domain")):
                raise ValueError("Knowledge trace must retain its task scope")
            value = payload(row, through_event=snapshot.get("last_event_seq"))
            command_id = f"knowledge-trace:{row['position']}"
            self._queue(command_id, value)

    def observe_cursor(self, task_id, run_id, through_event):
        with self.db.transaction(write=True, owner=("knowledge-trace", task_id)):
            row = self.db.execute("""SELECT rowid AS position,task_id,run_id,actor
                FROM knowledge_tasks WHERE task_id=:task""", {"task": task_id}).fetchone()
            if row is None or row["run_id"] != run_id:
                raise ValueError("Knowledge trace must belong to its saved task")
            self._queue(f"knowledge-trace:{row['position']}", payload(row, through_event=through_event))

    def observe_recovery(self, task_id, snapshot, recovery):
        if snapshot["spec"]["domain"].get("session_id"):
            return
        organizer = (recovery or {}).get("organizer") or {}
        if not organizer.get("run_id"):
            return
        if organizer.get("status") == "pending" and not self._admitted(organizer["run_id"]):
            return
        with self.db.transaction(write=True, owner=("knowledge-trace", task_id)):
            row = self.db.execute("""SELECT rowid AS position,task_id,run_id,actor
                FROM knowledge_tasks WHERE task_id=:task""", {"task": task_id}).fetchone()
            if row is None or row["run_id"] != recovery["run_id"]:
                raise ValueError("Context Organizer must belong to its saved Knowledge task")
            command_id = f"knowledge-trace:{row['position']}:context:{organizer['run_id']}"
            previous = self.db.execute("SELECT payload FROM auxiliary_commands WHERE command_id=:id",
                                       {"id": command_id}).fetchone()
            if previous:
                directory = json.loads(previous[0])["directory"]
            else:
                number = self.db.execute("""SELECT COUNT(*) FROM auxiliary_commands
                    WHERE branch_id=:task AND operation='trace_export' AND command_id!=:main""",
                    {"task": task_id, "main": f"knowledge-trace:{row['position']}"}).fetchone()[0] + 1
                directory = f"Knowledge/trace/Run-{row['position']:06d}/Context-{number:03d}"
            value = {**payload(row), "native_run_id": organizer["run_id"], "directory": directory,
                     "actor": "ContextOrganizer", "parent_event": snapshot.get("last_event_seq"),
                     "organizer_event": organizer.get("event_cursor"),
                     "recovery_status": recovery.get("recovery_status", recovery["status"])}
            # Parent stop controls can advance the Organizer after the saved
            # recovery observation. Project its current finite tail as well.
            self._queue(command_id, value)

    def _queue(self, command_id, value):
        saved = self.db.execute("SELECT payload FROM auxiliary_commands WHERE command_id=:id",
                                {"id": command_id}).fetchone()
        if saved:
            previous = json.loads(saved["payload"])
            value.update({key: previous[key] for key in ("projection", "contexts_pending") if key in previous})
            if previous.get("through_event") is not None and value["through_event"] is not None:
                value["through_event"] = max(previous["through_event"], value["through_event"])
            if value != previous:
                self.db.execute("""UPDATE auxiliary_commands SET payload=:payload,delivered=0
                    WHERE command_id=:id""", {"id": command_id, "payload": encoded(value)})
        else:
            from .tasks import KnowledgeTasks
            task_id = value["knowledge_task_id"]
            self.db.execute("""INSERT INTO auxiliary_commands(command_id,owner,branch_id,operation,payload)
                VALUES(:id,:owner,:branch,'trace_export',:payload)""",
                {"id": command_id, "owner": KnowledgeTasks._owner(task_id),
                 "branch": task_id, "payload": encoded(value)})

    def pending(self):
        return [row[0] for row in self.db.execute("""SELECT command_id FROM auxiliary_commands
            WHERE operation='trace_export' AND delivered=0 ORDER BY ordinal""")]

    def _admitted(self, run_id):
        try:
            self.knowledge.gateway.state(run_id)
        except Exception as error:
            if isinstance(error, KeyError) or getattr(error, "status", None) == 404:
                return False
            raise
        return True

    def _restore_contexts(self, admitted, continuation):
        task_id = admitted["knowledge_task_id"]
        row = self.db.execute("SELECT spec_json FROM knowledge_tasks WHERE task_id=:task",
                              {"task": task_id}).fetchone()
        spec = json.loads(row[0])
        for organizer in continuation.organizer_runs(admitted["native_run_id"]):
            if organizer["session_id"] or organizer["scope"] != spec["scope"]:
                raise ValueError("Historical Organizer must retain its Knowledge task scope")
            if not organizer["observed"]:
                # A lost create reply may leave a real Run without a saved
                # observation. Reading it does not replay an admission.
                if not self._admitted(organizer["run_id"]):
                    continue
            self.observe_recovery(task_id, {"spec": spec, "last_event_seq": admitted["through_event"]},
                {"run_id": admitted["native_run_id"], "status": "retained",
                 "organizer": {"run_id": organizer["run_id"], "event_cursor": organizer["cursor"]}})

    def advance(self, command_id, *, continuation=None):
        path = local_path(self.knowledge.state_path)
        with operation_lock(self.knowledge.state_path,
                path.with_name(path.name + ".files") / (command_id.replace(":", "-") + ".lock"),
                "knowledge-trace", command_id) as check:
            command = self.db.execute("""SELECT payload FROM auxiliary_commands
                WHERE command_id=:id AND operation='trace_export' AND delivered=0""",
                {"id": command_id}).fetchone()
            if command is None:
                return
            admitted = json.loads(command["payload"])
            if admitted.get("contexts_pending"):
                if continuation is None:
                    raise ValueError("Knowledge history export requires its continuation owner lookup")
                history = continuation()
                if history is not None:
                    self._restore_contexts(admitted, history)
                with self.db.transaction(write=True, owner=("knowledge-trace", admitted["knowledge_task_id"])):
                    check()
                    current = self.db.execute("SELECT payload FROM auxiliary_commands WHERE command_id=:id",
                                              {"id": command_id}).fetchone()
                    admitted = json.loads(current[0])
                    admitted["contexts_pending"] = False
                    self.db.execute("UPDATE auxiliary_commands SET payload=:payload WHERE command_id=:id",
                                    {"id": command_id, "payload": encoded(admitted)})
            result = project(self.knowledge.gateway, admitted["directory"], admitted["native_run_id"],
                admitted["through_event"], actor=admitted["actor"], check=check,
                previous=admitted.get("projection"))
            with self.db.transaction(write=True, owner=("knowledge-trace", admitted["knowledge_task_id"])):
                check()
                current = self.db.execute("SELECT payload FROM auxiliary_commands WHERE command_id=:id",
                                          {"id": command_id}).fetchone()
                value = json.loads(current["payload"])
                value["projection"] = result["index"]
                through = value.get("through_event")
                done = ((through is None and {k: v for k, v in value.items() if k != "projection"}
                         == {k: v for k, v in admitted.items() if k != "projection"})
                        or through is not None and result["through_event"] >= through)
                self.db.execute("""UPDATE auxiliary_commands SET payload=:payload,delivered=:done
                    WHERE command_id=:id""", {"id": command_id, "payload": encoded(value), "done": int(done)})
