"""Project-scoped adapter over ordinary research operations and their owners.

The authenticated Server resolves membership; its Host supplies this internal
context. The loopback research service does not implement another login system.
"""
from copy import deepcopy
from dataclasses import dataclass
import json
from urllib.parse import quote, urlencode

from .human_identity import human_request


@dataclass(frozen=True)
class ProjectAccess:
    actor: str
    owner: str
    workspace: str
    project: str
    role: str

    @classmethod
    def from_headers(cls, headers):
        names = {
            "actor": "x-aros-actor-user-id", "owner": "x-aros-owner-user-id",
            "workspace": "x-aros-workspace-id", "project": "x-aros-project-id",
            "role": "x-aros-project-role",
        }
        fields = {key: headers.get(header) for key, header in names.items()}
        return cls(**fields) if all(fields.values()) else None


SESSION_GET = {"metadata", "instructions", "mode", "models", "messages", "events", "usage",
               "origin", "memory", "memory-sources", "spirit-memory", "context", "context-policy", "lifecycle", "access",
               "work", "support-results", "purge", "extensions", "trajectory", "progress", "copilot", "tool-history", "runs"}
SESSION_POST = {"metadata", "instructions", "mode", "models", "messages", "control", "goals", "copilot", "progress",
                "loops", "budget", "spirit", "context", "context-policy", "memory", "spirit-memory", "lifecycle", "forks", "purge"}
SUPPORT_POST_READ = {("universe", name) for name in ("find", "read", "history", "related")} | {
    ("knowledge", "query"), ("knowledge", "collections", "entries"),
    ("knowledge", "documents", "read"), ("knowledge", "bibliography", "read"),
    ("knowledge", "library", "list"), ("knowledge", "library", "read"),
    ("knowledge", "library", "collections", "list"), ("knowledge", "library", "collections", "read"),
    ("knowledge", "annotations", "list"), ("knowledge", "annotations", "read"),
    ("knowledge", "bibliography", "export"), ("knowledge", "bibliography", "render"), ("dreaming", "context")}
KNOWLEDGE_LIST = {"map", "maps", "tasks", "syntheses", "acquisitions", "changes", "searches", "providers", "coverage", "vaults"}
KNOWLEDGE_DETAIL = {"overviews", "maps", "tasks", "syntheses", "acquisitions", "searches", "coverage"}


def _error(status, code, message):
    from .api import ApiError
    return ApiError(status, code, message)


def _session(service, ident, scope):
    row = service.store.require("research_sessions", ident)
    actual = json.loads(row["scope"])
    if any(actual.get(key) != value for key, value in scope.items()):
        raise _error(404, "not_found", "No such Session in this shared project")
    return row


def _group(service, ident, scope):
    row = service.organization.group(ident)
    if any(row.get(key) != value for key, value in scope.items()):
        raise _error(404, "not_found", "No such Group in this shared project")
    return row


def _allowed(method, tail):
    if tail == ["messages", "search"]:
        return method == "GET"
    if method == "POST" and tuple(tail) in SUPPORT_POST_READ:
        return True
    if tail[0] == "ttcs":
        return (method == "GET" and (len(tail) in {1, 2} or len(tail) == 4 and tail[2] == "sources"
                                     or len(tail) == 5 and tail[2] == "runs" and tail[4] == "read")
                or method == "POST" and len(tail) == 3 and tail[2] in {"input", "control", "collect", "continue"})
    if tail[0] == "knowledge":
        if tail == ["knowledge", "tasks"] and method == "POST":
            return True
        if tail in (["knowledge", "bibliography", "zotero"], ["knowledge", "bibliography", "styles"], ["knowledge", "embeddings"]) and method == "GET":
            return True
        if len(tail) == 4 and tail[:3] == ["knowledge", "library", "collections"] and tail[3] in {"save", "member"}:
            return method == "POST"
        if len(tail) == 5 and tail[:3] == ["knowledge", "vault", "transfers"] and tail[4] == "results":
            return method == "GET"
        if len(tail) == 3 and ((tail[1] == "bibliography" and tail[2] in {"save", "import", "zotero"})
                              or tail[1] == "vault" and tail[2] in {"import", "export"}):
            return method == "POST"
        if tail == ["knowledge", "documents", "save"]:
            return method == "POST"
        if tail in (["knowledge", "library", "update"], ["knowledge", "annotations", "save"]):
            return method == "POST"
        return (method == "GET" and (len(tail) == 2 and tail[1] in KNOWLEDGE_LIST
                                     or len(tail) == 3 and tail[1] in KNOWLEDGE_DETAIL
                                     or len(tail) == 4 and tail[1] == "tasks" and tail[3] in {"events", "batches", "result"}
                                     or len(tail) == 4 and tail[1] == "acquisitions" and tail[3] == "items")
                or method == "POST" and len(tail) == 4 and tail[1] == "tasks"
                and tail[3] in {"input", "control", "continue", "pause", "cancel", "resume"}
                or method == "POST" and len(tail) == 4 and tail[1] == "acquisitions"
                and tail[3] in {"pause", "cancel", "resume"})
    if tail[0] == "projects":
        return len(tail) == 2 and method in {"GET", "POST"} or (
            len(tail) == 3 and tail[2] in {"lifecycle", "purge"} and method in {"GET", "POST"})
    if tail[0] == "sessions":
        if len(tail) <= 2:
            return method == "GET" or (len(tail) == 1 and method == "POST")
        rest = tail[2:]
        if rest == ["execution-target"]:
            return method in {"GET", "PUT"}
        if len(rest) == 3 and rest[0] == "messages" and rest[2] == "retry":
            return method == "POST"
        if len(rest) == 1:
            return rest[0] in (SESSION_GET if method == "GET" else SESSION_POST if method == "POST" else set())
        if method == "GET" and len(rest) == 2 and rest[0] in {"steps", "context"}:
            return True
        if rest == ["progress", "source"]:
            return method == "POST"
        if len(rest) == 3 and rest[0] == "tool-history":
            return method == "GET"
        if rest == ["tool-history", "stats"]:
            return method == "GET"
        if rest == ["explanations", "config"]:
            return method in {"GET", "PUT"}
        if rest == ["explanations", "export"]:
            return method == "GET"
        if len(rest) == 3 and rest[0] == "copilot" and rest[2] == "stop":
            return method == "POST"
        if len(rest) == 3 and rest[0] == "steps" and rest[2] == "explanations":
            return method in {"GET", "POST"}
        if len(rest) == 4 and rest[0] == "steps" and rest[2:] == ["explanations", "source"]:
            return method == "GET"
        if rest in (["spirit-memory", "config"], ["spirit-memory", "source"]):
            return method == "POST"
        if rest == ["spirit-memory", "revisions"]:
            return method == "POST"
        if len(rest) == 4 and rest[:2] == ["spirit-memory", "jobs"] and rest[3] in {"input", "retry"}:
            return method == "POST"
        if rest == ["instructions", "files"]:
            return method == "POST"
        if len(rest) == 3 and rest[:2] == ["spirit-memory", "jobs"]:
            return method == "GET"
        if rest == ["memory", "history"]:
            return method == "GET"
        if rest == ["memory", "revisions"]:
            return method == "POST"
        if len(rest) == 4 and rest[:2] == ["memory", "jobs"] and rest[3] == "input":
            return method == "POST"
        if rest in (["memory", "search"], ["memory", "source"]):
            return method == "POST"
        return len(rest) == 3 and rest[:2] == ["memory", "jobs"] and method in {"GET", "POST"}
    if tail[0] == "groups":
        return (len(tail) <= 2 and method in {"GET", "POST"}) or (len(tail) == 3 and (
            tail[2] == "messages" and method in {"GET", "POST"} or
            tail[2] in {"control", "exchange"} and method == "POST" or
            tail[2] == "controls" and method == "GET"))
    return method == "POST" and len(tail) == 3 and (
        tail[0] == "decisions" and tail[2] in {"resolve", "withdraw"} or tail[0] == "branches" and tail[2] == "merge")


def dispatch(app, method, project_id, tail, query, body, access, *, read_only=False):
    if not isinstance(access, ProjectAccess) or not all((access.actor, access.owner, access.workspace, access.project)):
        raise _error(403, "project_access_required", "Shared research requires authenticated project membership")
    if access.role not in {"owner", "editor", "viewer"} or project_id != access.project:
        raise _error(403, "wrong_project", "This access context does not authorize the requested project")
    if app.user_id and app.user_id != access.owner:
        raise _error(403, "wrong_owner", "This research service belongs to another account")
    if not tail or not _allowed(method, tail):
        raise _error(404, "not_found", "No such shared project operation")
    read_query = tuple(tail) in SUPPORT_POST_READ or (len(tail) == 4 and tail[0] == "sessions" and tail[2:] in (
        ["memory", "search"], ["memory", "source"], ["spirit-memory", "source"], ["progress", "source"]))
    side_conversation = (tail[0] == "sessions" and (len(tail) == 3 and tail[2] == "copilot"
                         or len(tail) == 5 and tail[2] == "copilot" and tail[4] == "stop"))
    if access.role == "viewer" and method != "GET" and not (read_query or side_conversation):
        raise _error(403, "read_only", "This project membership is read-only")
    scope = {"user_id": access.owner, "workspace_id": access.workspace, "project_id": project_id}
    payload = deepcopy(body or {})
    creates_session = method == "POST" and tail == ["sessions"]
    forks_session = method == "POST" and len(tail) == 3 and tail[0] == "sessions" and tail[2] == "forks"
    if creates_session or forks_session:
        for key in ("working_directory", "target_directory", "session_directory"):
            if payload.get(key) is not None:
                raise _error(403, "shared_workspace", "Shared research creates a new Session workspace")
            payload.pop(key, None)
    with app.service() as service:
        if len(tail) == 3 and tail[0] in {"projects", "sessions"} and tail[2] == "purge":
            from .purge import ResearchPurge
            owner = ResearchPurge(app, service)
            kind = "project" if tail[0] == "projects" else "session"
            receipt = owner.receipt(kind, tail[1])
            if receipt is not None:
                actual = json.loads(receipt["scope"])
                if any(actual.get(key) != value for key, value in scope.items()):
                    raise _error(404, "not_found", "No such deletion in this shared project")
                if method == "GET":
                    return owner.get(kind, tail[1])
                return owner.request(kind, tail[1], **payload)
        project = service.organization.project(project_id)
        if project["user_id"] != access.owner or project["workspace_id"] != access.workspace:
            raise _error(404, "not_found", "No such project in this workspace")
        if tail[0] == "projects" and tail[1] != project_id:
            raise _error(404, "not_found", "No such project in this shared scope")
        if tail[0] == "sessions" and len(tail) > 1:
            _session(service, tail[1], scope)
            if tail[2:] == ["extensions"]:
                action = query.get("action")
                installed_skills = action == ["catalog"] and query.get("kind") == ["skill"]
                source_read = action in (["source_search"], ["source_inspect"], ["source_list"])
                if not (installed_skills or source_read):
                    raise _error(404, "not_found", "Shared Sessions expose extension discovery")
        if tail[0] == "groups":
            if len(tail) > 1:
                _group(service, tail[1], scope)
            for member in payload.get("members", []):
                _session(service, member["session_id"], scope)
        if tail[0] in {"decisions", "branches"}:
            record = service.store.require("research_" + tail[0], tail[1])
            _session(service, record["session_id"], scope)
        if tail[0] == "knowledge" and "session_id" in query:
            if len(query["session_id"]) != 1:
                raise _error(400, "invalid_query", "Select one Session")
            _session(service, query["session_id"][0], scope)
        if tail[0] == "ttcs":
            if "session_id" in query:
                if len(query["session_id"]) != 1:
                    raise _error(400, "invalid_query", "Select one Session")
                _session(service, query["session_id"][0], scope)
            if len(tail) > 1:
                from .support_api import SupportAPI
                identity = SupportAPI(app).ttcs().identity(tail[1])
                if identity["scope"] != scope:
                    raise _error(404, "not_found", "No such supporting research in this shared project")
                if identity["parent"].get("session_id"):
                    _session(service, identity["parent"]["session_id"], scope)
            else:
                from .storage.sql import json_text
                fields = " AND ".join(f"{json_text(service.db.dialect, 'scope', key)}=:{key}" for key in scope)
                parent_sessions = [row["id"] for row in service.store.all(
                    "SELECT id FROM research_sessions WHERE " + fields, scope)]
    if "scope" in payload:
        if not isinstance(payload["scope"], dict) or any(
                key not in scope or value != scope[key] for key, value in payload["scope"].items()):
            raise _error(403, "wrong_scope", "Shared research retains its project's ownership")
    for key, value in scope.items():
        if key in query and query[key] != [value]:
            raise _error(403, "wrong_scope", "The query selects another research scope")
    if method == "GET" and (tail in (["sessions"], ["groups"], ["ttcs"], ["messages", "search"]) or tail[0] == "knowledge"):
        query = {**query, **{key: [value] for key, value in scope.items()}}
    if method == "GET" and tail == ["ttcs"]:
        from .support_api import SupportAPI
        return SupportAPI(app).ttcs().list(scope=scope, parent_sessions=parent_sessions,
            session_id=query.get("session_id", [None])[0],
            before=int(query["before"][0]) if "before" in query else None,
            limit=int(query.get("limit", ["50"])[0]))
    if tail[0] in {"knowledge", "universe", "dreaming"}:
        from .support_api import SupportAPI
        if method == "POST" and tail == ["knowledge", "bibliography", "zotero"] and access.actor != access.owner:
            from contextlib import closing
            from .knowledge.bibliography import KnowledgeBibliography
            with closing(SupportAPI(app, exact_scope=True).knowledge(scope)) as knowledge:
                saved = KnowledgeBibliography(knowledge).zotero_connection(scope=scope,
                    library_type=payload.get("library_type"), library_id=payload.get("library_id"),
                    collection_key=payload.get("collection_key"))
            if payload.get("credential_ref") or (saved or {}).get("credential_ref"):
                raise _error(403, "credential_owner_required", "Only the account owner can synchronize a library using their private credentials")
        if method == "POST":
            payload["scope"] = scope
        command_id = payload.pop("command_id", None)
        with human_request(access.actor):
            return SupportAPI(app, exact_scope=True).dispatch(method, tail, query, payload, command_id)
    if method == "POST" and (tail in (["sessions"], ["groups"]) or tail[0] in {"projects", "groups"} and len(tail) == 2):
        payload["scope"] = scope
        if creates_session:
            payload["workspace_root"] = app.gateway.capabilities()["workspace_root"]
    target = "/v1/research/" + "/".join(quote(part, safe="") for part in tail)
    if query:
        target += "?" + urlencode(query, doseq=True)
    with human_request(access.actor):
        return app.dispatch(method, target, payload, project_access=access, read_only=read_only)
