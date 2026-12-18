"""Recoverable research removal using the existing Session pause/outbox owner."""
import json

from .core.store import identity, now
from .storage.sql import json_text
from .ttcs import Conflict


def listing_condition(kind, life="active", *, identifier="s.id"):
    if kind not in {"session", "project"} or life not in {"active", "deleted", "all"}:
        raise ValueError("life must be active, deleted or all for a Session or project")
    exists = ("EXISTS(SELECT 1 FROM research_deleted_objects ld "
              f"WHERE ld.kind='{kind}' AND ld.id={identifier} AND ld.deleted_at IS NOT NULL)")
    return "1=1" if life == "all" else exists if life == "deleted" else "NOT " + exists


class ResearchLifecycle:
    def __init__(self, service):
        self.service, self.store, self.db = service, service.store, service.db

    def _object(self, kind, ident):
        if kind not in {"session", "project"}:
            raise ValueError("Select a Session or project")
        return self.store.require("research_sessions" if kind == "session" else "research_projects", ident)

    def _record(self, kind, ident):
        return self.store.one("""SELECT kind,id,revision,deleted_at,batch_id
            FROM research_deleted_objects WHERE kind=:kind AND id=:id""", {"kind": kind, "id": ident}) or {
            "kind": kind, "id": ident, "revision": 0, "deleted_at": None, "batch_id": None}

    def get(self, kind, ident):
        self._object(kind, ident)
        result = self._record(kind, ident)
        result["affected_session_ids"] = self._affected(kind, ident, result)
        return result

    def ensure_active(self, kind, ident):
        if self._record(kind, ident)["deleted_at"]:
            raise Conflict(f"Restore the deleted {kind} before continuing its research")
        if kind == "session":
            session = self._object(kind, ident)
            project = json.loads(session["scope"]).get("project_id")
            if project and self._record("project", project)["deleted_at"]:
                raise Conflict("Restore the deleted project before continuing this Session")

    def _members(self, project_id):
        project = self._object("project", project_id)
        fields = {key: json_text(self.db.dialect, "scope", key)
                  for key in ("user_id", "workspace_id", "project_id")}
        return [row["id"] for row in self.store.all(f"""SELECT id FROM research_sessions
            WHERE {fields['user_id']}=:user AND {fields['workspace_id']}=:workspace
             AND {fields['project_id']}=:project ORDER BY id""",
            {"user": project["user_id"], "workspace": project["workspace_id"], "project": project_id})]

    def _affected(self, kind, ident, record):
        if kind == "session":
            return [ident] if record["deleted_at"] else []
        if not record["deleted_at"]:
            return []
        return [row["id"] for row in self.store.all("""SELECT id FROM research_deleted_objects
            WHERE kind='session' AND batch_id=:batch AND deleted_at IS NOT NULL ORDER BY id""",
            {"batch": record["batch_id"]})]

    def _write(self, kind, ident, previous, stamp, batch):
        record = {"kind": kind, "id": ident, "revision": previous["revision"] + 1,
                  "deleted_at": stamp, "batch_id": batch}
        self.db.execute("""INSERT INTO research_deleted_objects(kind,id,revision,deleted_at,batch_id)
            VALUES(:kind,:id,:revision,:deleted_at,:batch_id)
            ON CONFLICT(kind,id) DO UPDATE SET revision=excluded.revision,
             deleted_at=excluded.deleted_at,batch_id=excluded.batch_id""", record)
        if kind == "session":
            if stamp:
                session = self._object(kind, ident)
                if not session["paused"] and not session["cancelled"]:
                    self.db.execute("UPDATE research_sessions SET paused=1 WHERE id=:id", {"id": ident})
                    self.service._queue_domain_control(session, "pause", f"lifecycle-pause:{batch}:{ident}")
            self.store.event(ident, "session_deleted" if stamp else "session_restored", record)
        return record

    def change(self, kind, ident, *, action, expected_revision, command_id):
        if action not in {"delete", "restore"}:
            raise ValueError("Lifecycle action must be delete or restore")
        if type(expected_revision) is not int or expected_revision < 0:
            raise ValueError("expected_revision must be a nonnegative lifecycle revision")
        if not isinstance(command_id, str) or not command_id:
            raise ValueError("Lifecycle changes need a command_id")
        obj = self._object(kind, ident)
        members = self._members(ident) if kind == "project" else [ident]
        project = ident if kind == "project" else json.loads(obj["scope"]).get("project_id")
        owners = [("command", command_id), *(("session", sid) for sid in members)]
        if project:
            owners.append(("project", project))
        request = dict(kind=kind, id=ident, action=action, expected_revision=expected_revision)
        with self.db.transaction(write=True, owners=owners):
            saved = self.store.replay(command_id, "research_lifecycle", request)
            if saved is not None:
                return saved
            from .purge import ensure_not_purging
            ensure_not_purging(self.service, kind, ident)
            for sid in members:
                ensure_not_purging(self.service, "session", sid)
            if kind == "project" and self._members(ident) != members:
                raise Conflict("Project membership changed; repeat the lifecycle operation")
            before = self._record(kind, ident)
            if before["revision"] != expected_revision:
                raise Conflict("Research lifecycle changed; read its current revision")
            if bool(before["deleted_at"]) == (action == "delete"):
                result = self.get(kind, ident)
            else:
                if kind == "session" and project and action == "restore":
                    self.ensure_active("project", project)
                stamp, batch = (now(), identity("deletion")) if action == "delete" else (None, None)
                affected = []
                if kind == "project":
                    for sid in members:
                        previous = self._record("session", sid)
                        selected = (not previous["deleted_at"] if action == "delete" else
                                    previous["deleted_at"] and previous["batch_id"] == before["batch_id"])
                        if selected:
                            self._write("session", sid, previous, stamp, batch)
                            affected.append(sid)
                else:
                    affected = [ident]
                result = self._write(kind, ident, before, stamp, batch)
                result["affected_session_ids"] = affected
            self.store.remember(command_id, "research_lifecycle", request, result)
            return result


def lifecycle_request(service, kind, ident, method, payload, command_id):
    lifecycle = getattr(service, "lifecycle", None) or ResearchLifecycle(service)
    if method == "GET":
        return lifecycle.get(kind, ident)
    if method == "POST":
        return lifecycle.change(kind, ident, command_id=command_id, **payload)
    from .api import ApiError
    raise ApiError(405, "method_not_allowed", "Research lifecycle supports GET and POST")
