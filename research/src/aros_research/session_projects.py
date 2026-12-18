"""Move a Session's current project without moving its research or frozen Runs."""
import json

from .core.store import encode
from .organization import scope_parts, text
from .ttcs import Conflict


class ProjectMoveConflict(Conflict):
    def __init__(self, code, message):
        self.code = code
        super().__init__(message)


def move(service, session_id, *, expected_project_id, target_project_id, command_id):
    text(command_id, "command_id")
    for name, value in (("expected_project_id", expected_project_id), ("target_project_id", target_project_id)):
        if value is not None:
            text(value, name)
    request = dict(session_id=session_id, expected_project_id=expected_project_id,
                   target_project_id=target_project_id)
    projects = {project for project in (expected_project_id, target_project_id) if project is not None}
    with service.store.transaction(session_id, owners=[("project", project) for project in projects],
                                   command_id=command_id):
        saved = service.store.replay(command_id, "move_session_project", request)
        if saved is not None:
            return saved
        session = service.store.require("research_sessions", session_id)
        scope = json.loads(session["scope"])
        previous = scope.get("project_id")
        if previous != expected_project_id:
            raise ProjectMoveConflict("project_changed", "Session project changed; read its current project before moving")
        service.lifecycle.ensure_active("session", session_id)
        if target_project_id is not None:
            target = service.organization.project(target_project_id)
            if scope_parts(target) != scope_parts(scope):
                raise ValueError("The target project must belong to the same owner and workspace")
            service.lifecycle.ensure_active("project", target_project_id)
        changed = previous != target_project_id
        if changed:
            groups = service.store.all("""SELECT g.id FROM research_groups g
                JOIN research_group_members m ON m.group_id=g.id
                WHERE m.session_id=:session AND g.project_id IS NOT NULL ORDER BY g.id""",
                {"session": session_id})
            if groups:
                raise ProjectMoveConflict("project_group_membership",
                    "Remove the Session from its project groups before moving: " + ", ".join(row["id"] for row in groups))
            # Register before changing scope, including Sessions with no admitted Run.
            from .core.allowance import register
            register(service, session_id)
            if target_project_id is None:
                scope.pop("project_id", None)
            else:
                scope["project_id"] = target_project_id
            service.db.execute("UPDATE research_sessions SET scope=:scope WHERE id=:session",
                               {"scope": encode(scope), "session": session_id})
        result = {"session_id": session_id, "previous_project_id": previous,
                  "project_id": target_project_id, "scope": scope}
        if changed:
            service.store.event(session_id, "session_project_changed", result)
        service.store.remember(command_id, "move_session_project", request, result)
        return result


def project_request(service, session_id, method, payload, command_id, *, user_id=None):
    from .api import ApiError
    if method != "POST":
        raise ApiError(405, "method_not_allowed", "Session project supports POST")
    if set(payload) != {"expected_project_id", "target_project_id"}:
        raise ApiError(400, "invalid_request", "Provide expected_project_id and target_project_id; use null for no project")
    session = service.store.require("research_sessions", session_id)
    if user_id is not None and json.loads(session["scope"])["user_id"] != user_id:
        raise ApiError(403, "wrong_owner", "Only the Session owner can move it to another project")
    try:
        return move(service, session_id, command_id=command_id, **payload)
    except ProjectMoveConflict as error:
        raise ApiError(409, error.code, str(error)) from error
