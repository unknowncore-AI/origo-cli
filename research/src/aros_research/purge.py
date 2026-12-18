"""Permanent research deletion, continued by the existing control worker."""
from contextlib import ExitStack
import json
from pathlib import Path
from urllib.parse import quote

from .core.store import encode, now
from .loop_work import coordinate
from .storage.locks import operation_lock
from .ttcs import Conflict

RETAINED_SHARED = ["Knowledge", "Universe", "System"]


def session_selected(service, session_id):
    return service.store.one("SELECT command_id FROM research_purge_sessions WHERE session_id=:id",
                             {"id": session_id}) is not None


def ensure_not_purging(service, kind, ident):
    if kind == "session":
        selected = session_selected(service, ident)
    else:
        selected = service.store.one("SELECT command_id FROM research_purges WHERE kind=:kind AND id=:id",
                                     {"kind": kind, "id": ident}) is not None
    if selected:
        raise Conflict("Permanent deletion has been accepted for this " + kind)


class ResearchPurge:
    def __init__(self, application, service):
        self.app, self.service, self.store, self.db = application, service, service.store, service.db

    def receipt(self, kind, ident):
        return self.store.one("SELECT * FROM research_purges WHERE kind=:kind AND id=:id",
                              {"kind": kind, "id": ident})

    def _target(self, kind, ident):
        obj = self.service.lifecycle._object(kind, ident)
        sessions = self.service.lifecycle._members(ident) if kind == "project" else [ident]
        scope = (json.loads(obj["scope"]) if kind == "session" else
                 {"user_id": obj["user_id"], "workspace_id": obj["workspace_id"], "project_id": ident})
        if kind == "project":
            from .purge_plan import reserved_forks
            sessions = sorted(set(sessions) | {item["id"] for item in reserved_forks(self.service, project_scope=scope)})
        return sessions, scope

    def _view(self, row, plan, progress):
        return {key: row.get(key) for key in ("command_id", "kind", "id", "revision", "status", "error")} | {
            "session_ids": plan["session_ids"], "paths": plan["paths"],
            "snapshot_ids": plan["snapshot_ids"], "retained_snapshot_ids": plan["retained_snapshot_ids"],
            "retained_shared": list(RETAINED_SHARED),
            "run_ids": sorted({run for batch in plan["batches"] for run in batch["run_ids"]}
                              | {run for result in progress.get("native", []) for run in result["run_ids"]}),
            "pending_runs": [run for result in progress.get("native", []) for run in result["pending_runs"]],
            "pending_executions": [execution for result in progress.get("native", [])
                                   for execution in result["pending_executions"]]}

    def _saved(self, row):
        return self._view(row, json.loads(row["plan"]), json.loads(row["progress"]))

    def get(self, kind, ident):
        saved = self.receipt(kind, ident)
        if saved:
            return self._saved(saved)
        from .purge_plan import build
        sessions, _ = self._target(kind, ident)
        plan = build(self.app, self.service, sessions, ident if kind == "project" else None)
        native = [self.app.gateway.preview_purge_runs(**batch) for batch in plan["batches"]]
        return self._view({"command_id": None, "kind": kind, "id": ident, "status": "ready",
                           "revision": self.service.lifecycle._record(kind, ident)["revision"]}, plan, {"native": native})

    def request(self, kind, ident, *, command_id, expected_revision):
        if not isinstance(command_id, str) or not command_id:
            raise ValueError("Permanent deletion needs a command_id")
        if type(expected_revision) is not int or expected_revision < 0:
            raise ValueError("expected_revision must be a nonnegative lifecycle revision")
        previous = self.store.one("SELECT * FROM research_purges WHERE command_id=:id", {"id": command_id})
        if previous:
            if (previous["kind"], previous["id"], previous["revision"]) != (kind, ident, expected_revision):
                raise Conflict("This command identifies another permanent deletion")
            return self._saved(previous)
        from .purge_plan import build
        session_ids, scope = self._target(kind, ident)
        owners = [("command", command_id), (kind, ident), *(("session", sid) for sid in session_ids)]
        plan = build(self.app, self.service, session_ids, ident if kind == "project" else None)
        with self.store.transaction(owners=owners):
            saved = self.receipt(kind, ident)
            if saved:
                if saved["command_id"] != command_id or saved["revision"] != expected_revision:
                    raise Conflict("Permanent deletion is already in progress")
                return self._saved(saved)
            current = self.service.lifecycle._record(kind, ident)
            if current["revision"] != expected_revision:
                raise Conflict("Research lifecycle changed; read its current revision")
            if not current["deleted_at"]:
                raise Conflict("Move this research to trash before permanent deletion")
            if self._target(kind, ident)[0] != session_ids:
                raise Conflict("Project membership changed; read the deletion preview again")
            for sid in session_ids:
                ensure_not_purging(self.service, "session", sid)
            self.db.execute("""INSERT INTO research_purges(command_id,kind,id,revision,scope,plan,created_at)
                VALUES(:command,:kind,:id,:revision,:scope,:plan,:created)""",
                {"command": command_id, "kind": kind, "id": ident, "revision": expected_revision,
                 "scope": encode(scope), "plan": encode(plan), "created": now()})
            for sid in session_ids:
                self.db.execute("INSERT INTO research_purge_sessions(session_id,command_id) VALUES(:session,:command)",
                                {"session": sid, "command": command_id})
        self.app.wake(None)
        return self._saved(self.receipt(kind, ident))

    def _save(self, command_id, *, plan=None, progress=None, error=None):
        fields, params = ["error=:error"], {"command": command_id, "error": error}
        for key, value in (("plan", plan), ("progress", progress)):
            if value is not None:
                fields.append(key + "=:" + key)
                params[key] = encode(value)
        with self.store.transaction(owner=("purge", command_id)):
            self.db.execute("UPDATE research_purges SET " + ",".join(fields) + " WHERE command_id=:command", params)

    def _finish_inherited_exports(self, plan):
        from .storage.sql import json_text
        from .trace_files import advance
        steps = plan["records"]["step_ids"]
        for start in range(0, len(steps), 400):
            params = {f"step{i}": value for i, value in enumerate(steps[start:start + 400])}
            names = ",".join(":" + key for key in params)
            field = json_text(self.db.dialect, "payload", "step_id")
            for item in self.store.all(f"""SELECT command_id,session_id FROM research_outbox
                    WHERE operation='trace_export' AND state='pending' AND {field} IN ({names})""", params):
                if item["session_id"] not in plan["session_ids"]:
                    advance(self.service, item["command_id"])

    def advance(self, command_id):
        target = self.db.target
        lock = Path(target.local_path).with_suffix(".purges") / ("command-" + quote(command_id, safe=""))
        with operation_lock(target, lock, "research-purge", command_id) as check:
            row = self.store.one("SELECT * FROM research_purges WHERE command_id=:id", {"id": command_id})
            if row is None:
                raise KeyError(command_id)
            if row["status"] == "completed":
                return self._saved(row)
            try:
                result = self._advance(row, check)
                return result
            except Exception as error:
                self._save(command_id, error=str(error))
                raise

    def _advance(self, row, check):
        from . import purge_records, purge_support
        from .core.dispatch import dispatch_domain_controls
        from .purge_plan import build
        command = row["command_id"]
        plan, progress = json.loads(row["plan"]), json.loads(row["progress"])
        with ExitStack() as stack:
            from .spirit.memory_access import file_lock as spirit_files
            from .long_memory.files import file_lock as memory_files
            from .trace_files import file_lock as trace_files
            # File edits may publish through Loop coordination; preserve that
            # same lock order when waiting for their last in-flight write.
            for sid in sorted(plan["session_ids"]):
                stack.enter_context(trace_files(self.service, sid))
                stack.enter_context(spirit_files(self.service, sid))
                if self.app.has_domain("long_memory"):
                    stack.enter_context(memory_files(self.app.db_target("long_memory"), sid))
            for sid in sorted(plan["session_ids"]):
                stack.enter_context(coordinate(self.service, sid))
            if not progress.get("prepared"):
                plan = build(self.app, self.service, plan["session_ids"],
                             row["id"] if row["kind"] == "project" else None)
                if plan["records"]["pending_forks"]:
                    from .history import fork
                    for pending in plan["records"]["pending_forks"]:
                        saved = self.store.one("SELECT request FROM research_forks WHERE command_id=:id",
                                               {"id": pending["command_id"]})
                        request = {key: value for key, value in json.loads(saved["request"]).items()
                                   if not key.startswith("_resolved_")}
                        fork(self.service, command_id=pending["command_id"], **request)
                    plan = build(self.app, self.service, plan["session_ids"],
                                 row["id"] if row["kind"] == "project" else None)
                self._finish_inherited_exports(plan)
                for sid in plan["session_ids"]:
                    if self.store.one("SELECT id FROM research_sessions WHERE id=:id", {"id": sid}):
                        self.service.cancel(sid, command_id=command + ":cancel:" + sid)
                        dispatch_domain_controls(self.service, sid)
                plan["support"] = purge_support.cancel(self.app, plan["support"], command)
                # A previously admitted owner may have registered another Run
                # while the HTTP deletion request was being accepted.
                plan = build(self.app, self.service, plan["session_ids"],
                             row["id"] if row["kind"] == "project" else None)
                plan["support"] = purge_support.cancel(self.app, plan["support"], command)
                from .purge_plan import batches, selected_sessions
                sessions = selected_sessions(self.service, plan["session_ids"])
                plan["batches"] = batches(sessions, [*plan["records"]["runs"], *plan["support"]["runs"]])
                progress["prepared"] = True
                check()
                self._save(command, plan=plan, progress=progress)
            native = []
            for index, batch in enumerate(plan["batches"]):
                native.append(self.app.gateway.purge_runs(command_id=f"{command}:runs:{index}", **batch))
            progress["native"] = native
            check()
            self._save(command, progress=progress)
            if any(result["status"] != "completed" for result in native):
                return self._saved(self.receipt(row["kind"], row["id"]))
            purge_support.cleanup(self.app, plan["support"])
            # Execution owns paths and snapshots, including remote storage.
            # Its receipt is persisted before removing the owning SQL records.
            files = progress.setdefault("files", {})
            for sid in plan["session_ids"]:
                if sid in files:
                    continue
                files[sid] = self.app.gateway.purge_session_assets(
                    command_id=command + ":files:" + sid, session_id=sid,
                    roots=[item["path"] for item in plan["paths"]
                           if item["session_id"] == sid and item["disposition"] == "remove"],
                    snapshots=[{key: item[key] for key in ("snapshot_id", "relative_path")}
                               for item in plan["snapshots"] if item["session_id"] == sid])
                check()
                self._save(command, progress=progress)
            check()
            with self.store.transaction(owners=[("purge", command), *(tuple(owner) for owner in plan["records"]["owners"])]):
                purge_records.cleanup(self.service, plan["records"])
                self.db.execute("""UPDATE research_purges SET status='completed',error=NULL,completed_at=:time
                    WHERE command_id=:command""", {"time": now(), "command": command})
            return self._saved(self.receipt(row["kind"], row["id"]))
