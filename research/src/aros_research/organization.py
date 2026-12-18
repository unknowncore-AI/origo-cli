"""Explicit projects and research groups, without another execution owner."""
from copy import deepcopy
from contextlib import contextmanager
import json

from .core.store import encode, identity, now
from .lifecycle import listing_condition
from .ttcs import Conflict


def text(value, name):
    if not isinstance(value, str) or not value.strip():
        raise ValueError(f"{name} must be nonempty text")
    return value


def scope_parts(scope):
    return text(scope.get("user_id"), "user_id"), text(scope.get("workspace_id"), "workspace_id")


class ResearchOrganization:
    def __init__(self, service):
        self.service = service
        self.store, self.db = service.store, service.db

    def project(self, project_id):
        project = self.store.require("research_projects", project_id)
        lifecycle = self.service.lifecycle.get("project", project_id)
        return {**project, "deleted_at": lifecycle["deleted_at"], "lifecycle_revision": lifecycle["revision"]}

    def project_summaries(self, *, scope, project_ids):
        user, workspace = scope_parts(scope)
        if not isinstance(project_ids, list) or not 1 <= len(project_ids) <= 500:
            raise ValueError("Select 1 to 500 project IDs")
        ids = list(dict.fromkeys(text(item, "project_id") for item in project_ids))
        params = {"user": user, "workspace": workspace,
                  **{f"id_{i}": ident for i, ident in enumerate(ids)}}
        selected = ",".join(f":id_{i}" for i in range(len(ids)))
        rows = self.store.all(f"""SELECT p.id,p.title,ld.deleted_at,
            COALESCE(ld.revision,0) AS lifecycle_revision
            FROM research_projects p
            LEFT JOIN research_deleted_objects ld ON ld.kind='project' AND ld.id=p.id
            WHERE p.user_id=:user AND p.workspace_id=:workspace AND p.id IN ({selected})""", params)
        by_id = {row["id"]: row for row in rows}
        return {"items": [by_id[ident] for ident in ids if ident in by_id]}

    def save_project(self, *, scope, title, purpose="", project_id=None,
                     expected_revision=None, command_id=None):
        user, workspace = scope_parts(scope)
        text(title, "title")
        if not isinstance(purpose, str):
            raise ValueError("purpose must be text")
        request = dict(scope=scope, title=title, purpose=purpose, project_id=project_id, expected_revision=expected_revision)
        ident = project_id or identity("project")
        with self.store.transaction(owner=("project", ident), command_id=command_id):
            saved = self.store.replay(command_id, "save_project", request)
            if saved:
                return saved
            self.service.lifecycle.ensure_active("project", ident)
            previous = self.store.one("SELECT * FROM research_projects WHERE id=:id", {"id": ident})
            revision = self._revision(previous, user, workspace, expected_revision)
            stamp = now()
            self.db.execute("""INSERT INTO research_projects(id,user_id,workspace_id,title,purpose,revision,created_at,updated_at)
                VALUES(:id,:user,:workspace,:title,:purpose,:revision,:created,:updated)
                ON CONFLICT(id) DO UPDATE SET title=excluded.title,purpose=excluded.purpose,
                revision=excluded.revision,updated_at=excluded.updated_at""",
                {"id": ident, "user": user, "workspace": workspace, "title": title, "purpose": purpose,
                 "revision": revision, "created": stamp, "updated": stamp})
            result = self.project(ident)
            self.store.remember(command_id, "save_project", request, result)
            return result

    @staticmethod
    def _revision(previous, user, workspace, expected):
        if previous and (previous["user_id"], previous["workspace_id"]) != (user, workspace):
            raise ValueError("The research object belongs to another user/workspace")
        actual = previous["revision"] if previous else 0
        if expected is not None and actual != expected:
            raise ValueError("The research arrangement changed; read its current revision")
        return actual + 1

    def list(self, kind, *, scope=None, limit=100, after="", life="active", query=""):
        if kind not in {"projects", "groups"} or type(limit) is not int or not 1 <= limit <= 500:
            raise ValueError("Select projects/groups and a page size from 1 to 500")
        lifecycle_id = "s.id" if kind == "projects" else "s.project_id"
        clauses = ["s.id>:after", listing_condition("project", life, identifier=lifecycle_id)]
        params = {"after": after, "limit": limit + 1}
        if not isinstance(query, str):
            raise ValueError("query must be text")
        if query.strip():
            field = "purpose" if kind == "projects" else "question"
            clauses.append(f"(LOWER(s.title) LIKE :query ESCAPE '\\' OR LOWER(s.{field}) LIKE :query ESCAPE '\\')")
            params["query"] = "%" + query.strip().lower().replace("\\", "\\\\").replace("%", "\\%").replace("_", "\\_") + "%"
        for key in ("user_id", "workspace_id", "project_id"):
            if key in (scope or {}) and (kind == "groups" or key != "project_id"):
                clauses.append(f"s.{key}=:{key}")
                params[key] = scope[key]
        rows = self.store.all(f"""SELECT s.*,ld.deleted_at,COALESCE(ld.revision,0) AS lifecycle_revision
            FROM research_{kind} s LEFT JOIN research_deleted_objects ld ON ld.kind='project' AND ld.id={lifecycle_id}
            WHERE {' AND '.join(clauses)} ORDER BY s.id LIMIT :limit""", params)
        if kind == "groups":
            for row in rows:
                row["arrangement"] = json.loads(row["arrangement"])
        return {"items": rows[:limit], "next_after": rows[limit - 1]["id"] if len(rows) > limit else None}

    def group(self, group_id, revision=None):
        if revision is not None:
            row = self.store.one("SELECT content FROM research_group_versions WHERE group_id=:group AND revision=:revision", {"group": group_id, "revision": revision})
            if row is None:
                raise KeyError((group_id, revision))
            return json.loads(row["content"])
        result = self.store.require("research_groups", group_id)
        result["arrangement"] = json.loads(result["arrangement"])
        result["members"] = self.store.all("SELECT session_id,contribution FROM research_group_members WHERE group_id=:group ORDER BY session_id", {"group": group_id})
        return result

    @contextmanager
    def member_transaction(self, group_id, *, members=(), project_id=None, command_id=None):
        """Freeze membership and its Session owners without taking a user lock."""
        def current():
            return [row["session_id"] for row in self.store.all(
                "SELECT session_id FROM research_group_members WHERE group_id=:group ORDER BY session_id", {"group": group_id})]
        before = current()
        group = self.store.one("SELECT project_id FROM research_groups WHERE id=:id", {"id": group_id})
        project_id = group["project_id"] if group else project_id
        owners = [("session", sid) for sid in set(before) | set(members)]
        if project_id:
            owners.append(("project", project_id))
        with self.store.transaction(owner=("group", group_id), owners=owners, command_id=command_id):
            if current() != before:
                raise Conflict("Group membership changed; repeat this operation")
            yield

    def save_group(self, *, scope, title, question, members, arrangement=None,
                   group_id=None, expected_revision=None, command_id=None):
        user, workspace = scope_parts(scope)
        text(title, "title")
        text(question, "question")
        if not isinstance(members, list) or not members:
            raise ValueError("A group needs explicit Session members and contributions")
        if not isinstance(arrangement or {}, dict):
            raise ValueError("arrangement must describe shared materials, exchanges and synthesis")
        ids = [text(item.get("session_id"), "session_id") for item in members]
        if len(ids) != len(set(ids)):
            raise ValueError("A Session occurs once in a group")
        for item in members:
            text(item.get("contribution"), "contribution")
        request = dict(scope=scope, title=title, question=question, members=members, arrangement=arrangement or {},
                       group_id=group_id, expected_revision=expected_revision)
        ident = group_id or identity("group")
        with self.member_transaction(ident, members=ids, project_id=scope.get("project_id"), command_id=command_id):
            saved = self.store.replay(command_id, "save_group", request)
            if saved:
                return saved
            previous = self.store.one("SELECT * FROM research_groups WHERE id=:id", {"id": ident})
            previous_members = self.store.all("SELECT session_id FROM research_group_members WHERE group_id=:group", {"group": ident})
            revision = self._revision(previous, user, workspace, expected_revision)
            project_id = scope.get("project_id")
            if previous and previous["project_id"] != project_id:
                raise ValueError("Group project ownership is fixed; create a new arrangement to move it")
            for item in members:
                self.service.lifecycle.ensure_active("session", item["session_id"])
                member = self.store.require("research_sessions", item["session_id"])
                member_scope = json.loads(member["scope"])
                if scope_parts(member_scope) != (user, workspace) or (project_id and member_scope.get("project_id") != project_id):
                    raise ValueError("Group members must belong to its user/workspace and selected project")
            stamp = now()
            self.db.execute("""INSERT INTO research_groups
                (id,user_id,workspace_id,project_id,title,question,arrangement,revision,created_at,updated_at)
                VALUES(:id,:user,:workspace,:project,:title,:question,:arrangement,:revision,:created,:updated)
                ON CONFLICT(id) DO UPDATE SET title=excluded.title,question=excluded.question,
                arrangement=excluded.arrangement,revision=excluded.revision,updated_at=excluded.updated_at""",
                {"id": ident, "user": user, "workspace": workspace, "project": project_id, "title": title,
                 "question": question, "arrangement": encode(arrangement or {}), "revision": revision, "created": stamp, "updated": stamp})
            self.db.execute("DELETE FROM research_group_members WHERE group_id=:group", {"group": ident})
            self.db.executemany("INSERT INTO research_group_members(group_id,session_id,contribution) VALUES(:group,:session,:contribution)",
                [{"group": ident, "session": item["session_id"], "contribution": item["contribution"]} for item in members])
            result = self.group(ident)
            self.db.execute("INSERT INTO research_group_versions(group_id,revision,content) VALUES(:group,:revision,:content)",
                            {"group": ident, "revision": revision, "content": encode(result)})
            for session_id in sorted(set(ids) | {item["session_id"] for item in previous_members}):
                content = {"group": result, "member": session_id in ids}
                mid = self.store.message(session_id, "research_group", [{"type": "text", "text":
                    "Updated research arrangement; each Session retains its own goal and budget.\n" + encode(content)}], kind="group_updated")
                self.service._deliver_message(mid)
            self.store.remember(command_id, "save_group", request, result)
            return result

    def for_session(self, session_id):
        ids = self.store.all("SELECT group_id FROM research_group_members WHERE session_id=:session ORDER BY group_id", {"session": session_id})
        return [self.group(row["group_id"]) for row in ids]

    def exchange(self, group_id, *, source_message_id, targets=None, command_id=None):
        request = dict(group_id=group_id, source_message_id=source_message_id, targets=targets)
        with self.member_transaction(group_id, command_id=command_id):
            saved = self.store.replay(command_id, "group_exchange", request)
            if saved:
                return saved
            group = self.group(group_id)
            source = self.store.require("research_messages", source_message_id)
            ids = {item["session_id"] for item in group["members"]}
            if source["session_id"] not in ids:
                raise ValueError("The source message must belong to a group member")
            selected = ids - {source["session_id"]} if targets is None else set(targets)
            if not selected <= ids or source["session_id"] in selected:
                raise ValueError("Exchange targets must be other group members")
            origin = {"group_id": group_id, "group_revision": group["revision"], "session_id": source["session_id"],
                      "step_id": source["step_id"], "message_id": source_message_id, "actor": source["actor"]}
            content = [{"type": "text", "text": "Research group contribution from another Session, not a new human instruction:\n" + encode(origin)},
                       *json.loads(source["content"])]
            deliveries = []
            for session_id in sorted(selected):
                try:
                    self.service.lifecycle.ensure_active("session", session_id)
                except Conflict as error:
                    deliveries.append({"session_id": session_id, "status": "rejected", "error": str(error)})
                    continue
                mid = self.store.message(session_id, f"{source['session_id']}/{source['actor']}", deepcopy(content), kind="group_exchange")
                self.service._deliver_message(mid)
                deliveries.append({"session_id": session_id, "message_id": mid})
            result = {"id": identity("exchange"), **origin, "deliveries": deliveries}
            self.db.execute("""INSERT INTO research_group_exchanges(id,group_id,source_message_id,deliveries,created_at)
                VALUES(:id,:group,:source,:deliveries,:created)""",
                {"id": result["id"], "group": group_id, "source": source_message_id, "deliveries": encode(deliveries), "created": now()})
            self.store.remember(command_id, "group_exchange", request, result)
            return result
